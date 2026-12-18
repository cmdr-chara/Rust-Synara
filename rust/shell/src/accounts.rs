use crate::{ShellState, state};
use crate::preferences::{
    save_new_chat_default, save_starred_models, save_sticky_model_selections,
};

pub(crate) fn disabled_providers_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("disabled-providers.json")
}

pub(crate) fn load_disabled_providers() -> Vec<String> {
    std::fs::read_to_string(disabled_providers_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
        .unwrap_or_default()
}

pub(crate) fn save_disabled_providers(list: &[String]) {
    if let Ok(t) = serde_json::to_string(list) {
        let _ = std::fs::write(disabled_providers_path(), t);
    }
}

pub(crate) const USER_PROVIDER_KINDS: [&str; 11] = [
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "commandcode",
    "devin",
    "omp",
];

pub(crate) const DEFAULT_NEW_CHAT_PROVIDER: &str = "codex";

pub(crate) fn provider_display_name(provider: &str) -> &'static str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "droid" => "Droid",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "commandcode" => "Command Code",
        "devin" => "Devin",
        "omp" => "Oh My Pi",
        _ => "Provider",
    }
}

fn upsert_provider_account_option(
    options: &mut Vec<state::ProviderAccountOption>,
    option: state::ProviderAccountOption,
) {
    if let Some(existing) = options
        .iter_mut()
        .find(|existing| existing.instance_id == option.instance_id)
    {
        *existing = option;
    } else {
        options.push(option);
    }
}

fn fallback_provider_instance_label(instance_id: &str) -> String {
    let mut label = String::new();
    let mut word_start = true;
    let mut previous_lower = false;
    for ch in instance_id.chars() {
        if ch == '_' || ch == '-' {
            if !label.is_empty() && !label.ends_with(' ') {
                label.push(' ');
            }
            word_start = true;
            previous_lower = false;
            continue;
        }
        if ch.is_uppercase() && previous_lower && !label.ends_with(' ') {
            label.push(' ');
            word_start = true;
        }
        if word_start {
            label.extend(ch.to_uppercase());
            word_start = false;
        } else {
            label.push(ch);
        }
        previous_lower = ch.is_lowercase();
    }
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() {
        instance_id.to_string()
    } else {
        label
    }
}

fn stable_slug_hash(value: &str) -> String {
    let mut hash = 0x811c9dc5u32;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x01000193);
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut encoded = Vec::new();
    let mut value = hash;
    while value > 0 {
        encoded.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    if encoded.is_empty() {
        encoded.push(b'0');
    }
    encoded.reverse();
    let encoded = String::from_utf8(encoded).unwrap_or_else(|_| "0".to_string());
    format!("{:0>7}", encoded)
}

fn slug_codex_account_id(account_id: &str) -> String {
    let mut slug = String::new();
    let mut last_separator = false;
    for ch in account_id.trim().chars() {
        let valid = ch.is_ascii_alphanumeric() || ch == '_' || ch == '-';
        if valid {
            slug.push(ch);
            last_separator = false;
        } else if !last_separator {
            slug.push('_');
            last_separator = true;
        }
    }
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "account".to_string()
    } else {
        slug.to_string()
    }
}

pub(crate) fn codex_account_instance_id(account_id: &str) -> String {
    const MAX_CHARS: usize = 64;
    const PREFIX: &str = "codex_";
    let normalized = account_id.trim();
    let slug = slug_codex_account_id(normalized);
    let raw = format!("{PREFIX}{slug}");
    if raw.len() <= MAX_CHARS && slug == normalized {
        return raw;
    }
    let hash = stable_slug_hash(normalized);
    let available = MAX_CHARS - PREFIX.len() - 1 - hash.len();
    let truncated = slug.chars().take(available).collect::<String>();
    format!("{PREFIX}{truncated}_{hash}")
}

pub(crate) fn resolve_selected_codex_account_id(settings: &serde_json::Value) -> String {
    let selected = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("selectedAccountId"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("default")
        .trim();
    if selected == "default" {
        return "default".to_string();
    }
    let mut seen = std::collections::HashSet::from(["default".to_string()]);
    if let Some(accounts) = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("accounts"))
        .and_then(serde_json::Value::as_array)
    {
        for account in accounts {
            let Some(id) = account.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let id = id.trim();
            if id.is_empty() || id.len() > 64 || !seen.insert(id.to_string()) {
                continue;
            }
            if id == selected {
                return id.to_string();
            }
        }
    }
    "default".to_string()
}

/// Upstream `getProviderInstanceOptions`, limited to the user-facing providers
/// Rune exposes. Default instances are implicit; server `providerInstances` and
/// Codex accounts layer on top of them.
pub(crate) fn derive_provider_account_options(
    settings: &serde_json::Value,
    disabled_providers: &[String],
) -> Vec<state::ProviderAccountOption> {
    let mut options = Vec::new();
    for provider in USER_PROVIDER_KINDS {
        let disabled = disabled_providers.iter().any(|entry| entry == provider);
        upsert_provider_account_option(
            &mut options,
            state::ProviderAccountOption {
                instance_id: provider.to_string(),
                provider: provider.to_string(),
                label: provider_display_name(provider).to_string(),
                enabled: !disabled,
                is_default: true,
                accent_color: String::new(),
            },
        );
    }

    if let Some(accounts) = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("accounts"))
        .and_then(serde_json::Value::as_array)
    {
        let mut seen = std::collections::HashSet::from(["default".to_string()]);
        for account in accounts {
            let Some(id) = account.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let id = id.trim();
            if id.is_empty() || id.len() > 64 || !seen.insert(id.to_string()) {
                continue;
            }
            let label = account
                .get("label")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(id)
                .to_string();
            upsert_provider_account_option(
                &mut options,
                state::ProviderAccountOption {
                    instance_id: codex_account_instance_id(id),
                    provider: "codex".to_string(),
                    label,
                    enabled: !disabled_providers.iter().any(|entry| entry == "codex"),
                    is_default: false,
                    accent_color: account
                        .get("accentColor")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
            );
        }
    }

    if let Some(instances) = settings
        .get("providerInstances")
        .and_then(serde_json::Value::as_object)
    {
        for (instance_id, raw) in instances {
            let Some(driver) = raw.get("driver").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !USER_PROVIDER_KINDS.contains(&driver) || instance_id.trim().is_empty() {
                continue;
            }
            let is_default = instance_id == driver;
            let derived = options
                .iter()
                .find(|option| option.instance_id == *instance_id && option.provider == driver);
            let derived_label = derived.map(|option| option.label.clone());
            let accent_color = match raw.get("accentColor") {
                Some(value) => value.as_str().unwrap_or_default().trim().to_string(),
                None => derived.map(|option| option.accent_color.clone()).unwrap_or_default(),
            };
            let label = raw
                .get("displayName")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string)
                .or(derived_label)
                .unwrap_or_else(|| {
                    if is_default {
                        provider_display_name(driver).to_string()
                    } else {
                        fallback_provider_instance_label(instance_id)
                    }
                });
            let config_enabled = raw
                .get("config")
                .and_then(|config| config.get("enabled"))
                .and_then(serde_json::Value::as_bool)
                != Some(false);
            let enabled = raw.get("enabled").and_then(serde_json::Value::as_bool) != Some(false)
                && config_enabled
                && !disabled_providers.iter().any(|entry| entry == driver);
            upsert_provider_account_option(
                &mut options,
                state::ProviderAccountOption {
                    instance_id: instance_id.clone(),
                    provider: driver.to_string(),
                    label,
                    enabled,
                    is_default,
                    accent_color,
                },
            );
        }
    }

    options.sort_by(|left, right| {
        let left_order = USER_PROVIDER_KINDS
            .iter()
            .position(|provider| *provider == left.provider)
            .unwrap_or(USER_PROVIDER_KINDS.len());
        let right_order = USER_PROVIDER_KINDS
            .iter()
            .position(|provider| *provider == right.provider)
            .unwrap_or(USER_PROVIDER_KINDS.len());
        left_order
            .cmp(&right_order)
            .then_with(|| right.is_default.cmp(&left.is_default))
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
            .then_with(|| left.instance_id.cmp(&right.instance_id))
    });
    options
}

pub(crate) fn account_models(s: &ShellState) -> Vec<(String, state::StickyModelSelection)> {
    let mut choices = Vec::new();
    for account in &s.provider_account_options {
        if !account.enabled || !crate::provider_enabled(s, &account.provider) {
            continue;
        }
        for model in s.models.iter().filter(|m| m.provider == account.provider) {
            if !crate::picker::model_available_for_instance(
                s,
                &model.provider,
                &model.slug,
                &account.instance_id,
            ) {
                continue;
            }
            let selection = state::StickyModelSelection {
                provider: model.provider.clone(),
                instance_id: account.instance_id.clone(),
                slug: model.slug.clone(),
                options: None,
            };
            choices.push((format!("{} · {}", account.label, model.name), selection));
        }
    }
    choices
}

pub(crate) fn new_chat_account_options(s: &ShellState) -> Vec<state::ProviderAccountOption> {
    s.provider_account_options
        .iter()
        .filter(|account| account.enabled)
        .cloned()
        .collect()
}

pub(crate) fn resolve_new_chat_default_instance_id(s: &ShellState) -> Option<String> {
    let stored = s.default_provider_instance_id.trim();
    let requested = if !stored.is_empty() {
        Some(stored.to_string())
    } else if s.default_provider == "codex" {
        let selected = s.codex_selected_account_id.trim();
        if selected.is_empty() || selected == "default" {
            None
        } else {
            Some(codex_account_instance_id(selected))
        }
    } else {
        None
    }?;
    s.provider_account_options
        .iter()
        .find(|account| {
            account.instance_id == requested
                && account.provider == s.default_provider
                && account.enabled
        })
        .map(|account| account.instance_id.clone())
}

pub(crate) fn selected_new_chat_account(s: &ShellState) -> Option<state::ProviderAccountOption> {
    let selected_instance_id = resolve_new_chat_default_instance_id(s).or_else(|| {
        if s.default_provider_instance_id.trim().is_empty() {
            Some(s.default_provider.clone())
        } else {
            None
        }
    })?;
    s.provider_account_options
        .iter()
        .find(|account| {
            account.instance_id == selected_instance_id
                && account.provider == s.default_provider
                && account.enabled
        })
        .cloned()
}

pub(crate) fn new_chat_account_label(
    account: &state::ProviderAccountOption,
    options: &[state::ProviderAccountOption],
) -> String {
    let provider_label = provider_display_name(&account.provider);
    let provider_accounts = options
        .iter()
        .filter(|entry| entry.provider == account.provider && entry.enabled)
        .count();
    if account.is_default && provider_accounts == 1 {
        return provider_label.to_string();
    }
    if account
        .label
        .to_lowercase()
        .contains(&provider_label.to_lowercase())
    {
        account.label.clone()
    } else {
        format!("{provider_label} · {}", account.label)
    }
}

pub(crate) fn model_selection_instance_id_for_provider(s: &ShellState, provider: &str) -> String {
    if provider == s.default_provider {
        resolve_new_chat_default_instance_id(s).unwrap_or_else(|| provider.to_string())
    } else {
        provider.to_string()
    }
}

pub(crate) fn sticky_model_selection_for_new_chat(
    s: &ShellState,
) -> Option<state::StickyModelSelection> {
    if s.selected_thread.is_some() {
        return None;
    }
    sticky_model_for_independent_draft(s)
}

pub(crate) fn sticky_model_for_independent_draft(s: &ShellState) -> Option<state::StickyModelSelection> {
    let selection = s
        .sticky_model_selections
        .get(s.sticky_active_instance_id.trim())?
        .clone();
    if !USER_PROVIDER_KINDS.contains(&selection.provider.as_str())
        || !provider_enabled(s, &selection.provider)
    {
        return None;
    }
    if !s.provider_account_options.iter().any(|account| {
        account.instance_id == selection.instance_id
            && account.provider == selection.provider
            && account.enabled
    }) {
        return None;
    }
    Some(selection)
}

pub(super) fn independent_draft_model(s: &ShellState) -> Option<state::StickyModelSelection> {
    sticky_model_for_independent_draft(s)
        .filter(|m| {
            crate::picker::model_available_for_instance(s, &m.provider, &m.slug, &m.instance_id)
        })
        .or_else(|| {
            let preferred = resolve_new_chat_default_instance_id(s);
            account_models(s)
                .into_iter()
                .min_by_key(|(_, m)| {
                    (
                        Some(&m.instance_id) != preferred.as_ref(),
                        m.provider != s.default_provider,
                        m.slug != s.model_slug,
                    )
                })
                .map(|(_, m)| m)
        })
}

pub(crate) fn apply_sticky_model_selection(s: &mut ShellState) -> bool {
    let Some(selection) = sticky_model_selection_for_new_chat(s) else {
        if s.selected_thread.is_none() && !s.sticky_active_instance_id.trim().is_empty() {
            s.model_explicit = false;
        }
        return false;
    };
    let name = s
        .models
        .iter()
        .find(|model| model.provider == selection.provider && model.slug == selection.slug)
        .map(|model| model.name.clone())
        .unwrap_or_else(|| crate::composer::display_name(&selection.slug));
    s.model_slug = selection.slug;
    s.model_name = name;
    s.model_explicit = true;
    true
}

pub(crate) fn apply_default_or_available_model_selection(s: &mut ShellState) {
    let adaptive_default = (!s.model_explicit)
        .then(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .find(|model| model.provider == s.default_provider)
                .map(|model| (model.slug.clone(), model.name.clone()))
        })
        .flatten();
    if let Some((slug, name)) = adaptive_default {
        if s.model_slug != slug {
            s.model_slug = slug;
            s.model_name = name;
        }
        return;
    }
    let current_valid = s
        .models
        .iter()
        .any(|model| model.slug == s.model_slug && provider_enabled(s, &model.provider));
    if current_valid {
        return;
    }
    let selected = s
        .models
        .iter()
        .filter(|model| provider_enabled(s, &model.provider))
        .find(|model| model.slug == "deepseek/deepseek-v4.1-flash")
        .or_else(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .find(|model| model.provider == "commandcode" && model.slug.contains("flash"))
        })
        .or_else(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .find(|model| model.provider == "commandcode")
        })
        .or_else(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .next()
        })
        .map(|first| (first.slug.clone(), first.name.clone()));
    if let Some((slug, name)) = selected {
        s.model_slug = slug;
        s.model_name = name;
    }
}

pub(crate) fn selected_model_runtime_context(
    s: &ShellState,
) -> Option<(String, String, String, Option<&serde_json::Value>)> {
    if let Some(thread_id) = s.selected_thread.as_deref() {
        if let Some(thread) = s.threads.iter().find(|thread| thread.id == thread_id) {
            let model = thread
                .model_selection
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let provider = thread
                .model_selection
                .get("provider")
                .and_then(serde_json::Value::as_str)
                .filter(|provider| !provider.is_empty())
                .unwrap_or(thread.provider.as_str());
            if !provider.is_empty() && !model.is_empty() && model == s.model_slug {
                let instance_id = thread
                    .model_selection
                    .get("instanceId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(provider);
                let descriptor = crate::model_traits::runtime_descriptor_for_model(
                    &s.model_runtime_descriptors,
                    instance_id,
                    provider,
                    model,
                );
                return Some((
                    provider.to_string(),
                    instance_id.to_string(),
                    model.to_string(),
                    descriptor,
                ));
            }
        }
    }
    if let Some(selection) = sticky_model_selection_for_new_chat(s) {
        if selection.slug == s.model_slug {
            let descriptor = crate::model_traits::runtime_descriptor_for_model(
                &s.model_runtime_descriptors,
                &selection.instance_id,
                &selection.provider,
                &selection.slug,
            );
            return Some((
                selection.provider,
                selection.instance_id,
                selection.slug,
                descriptor,
            ));
        }
    }
    let index = crate::commands::choose_enabled_model_index(
        &s.models,
        &s.disabled_providers,
        &s.model_slug,
    )?;
    let model = s.models.get(index)?;
    let instance_id = model_selection_instance_id_for_model(s, &model.provider, &model.slug);
    let descriptor = crate::model_traits::runtime_descriptor_for_model(
        &s.model_runtime_descriptors,
        &instance_id,
        &model.provider,
        &model.slug,
    );
    Some((
        model.provider.clone(),
        instance_id,
        model.slug.clone(),
        descriptor,
    ))
}

pub(crate) fn model_selection_instance_id_for_model(
    s: &ShellState,
    provider: &str,
    slug: &str,
) -> String {
    if let Some(selection) = sticky_model_selection_for_new_chat(s) {
        if selection.provider == provider && selection.slug == slug {
            return selection.instance_id;
        }
    }
    model_selection_instance_id_for_provider(s, provider)
}

pub(crate) fn model_selection_instance_for_new_pick(s: &ShellState, provider: &str) -> String {
    sticky_model_selection_for_new_chat(s)
        .filter(|selection| selection.provider == provider)
        .map(|selection| selection.instance_id)
        .unwrap_or_else(|| model_selection_instance_id_for_provider(s, provider))
}

pub(crate) fn commit_model_options_patch(
    s: &mut ShellState,
    patch: Vec<(String, Option<serde_json::Value>)>,
) -> bool {
    let Some((provider, instance_id, slug, _descriptor)) = selected_model_runtime_context(s)
    else {
        return false;
    };
    let existing = crate::model_options::effective_options_for_instance(s, &instance_id).cloned();
    let next_options = crate::model_options::merge_option_patch(&provider, existing.as_ref(), patch);

    if let Some(thread_id) = s.selected_thread.clone() {
        let by_instance = s.thread_model_options.entry(thread_id).or_default();
        if let Some(options) = next_options.clone() {
            by_instance.insert(instance_id.clone(), options);
        } else {
            by_instance.remove(&instance_id);
        }
    } else if let Some(options) = next_options.clone() {
        s.landing_model_options.insert(instance_id.clone(), options);
    } else {
        s.landing_model_options.remove(&instance_id);
    }

    // upstream persists every trait commit as the sticky choice for the same
    // provider instance, while keeping the sticky model already chosen there.
    let sticky_base = s.sticky_model_selections.get(&instance_id).cloned();
    let sticky_provider = sticky_base
        .as_ref()
        .map(|selection| selection.provider.clone())
        .unwrap_or_else(|| provider.clone());
    let sticky_slug = sticky_base
        .as_ref()
        .map(|selection| selection.slug.clone())
        .unwrap_or(slug);
    let sticky_options = crate::model_options::strip_nonsticky_options(
        &provider,
        next_options.as_ref(),
    );
    s.sticky_model_selections.insert(
        instance_id.clone(),
        state::StickyModelSelection {
            provider: sticky_provider,
            instance_id: instance_id.clone(),
            slug: sticky_slug,
            options: sticky_options,
        },
    );
    s.sticky_active_instance_id = instance_id;
    if !cfg!(test) {
        save_sticky_model_selections(s);
    }
    true
}

pub(crate) fn commit_model_selection_for_instance(
    s: &mut ShellState,
    provider: &str,
    instance_id: &str,
    slug: &str,
    display_name: &str,
) {
    s.model_explicit = true;
    s.model_slug = slug.to_string();
    s.model_name = display_name.to_string();
    if !USER_PROVIDER_KINDS.contains(&provider) || slug.trim().is_empty() {
        return;
    }
    let instance_id = if instance_id.trim().is_empty() {
        model_selection_instance_id_for_provider(s, provider)
    } else {
        instance_id.trim().to_string()
    };
    let key = instance_id.clone();
    s.sticky_model_selections.insert(
        key.clone(),
        state::StickyModelSelection {
            provider: provider.to_string(),
            instance_id,
            slug: slug.to_string(),
            options: s
                .sticky_model_selections
                .get(&key)
                .and_then(|selection| selection.options.clone()),
        },
    );
    s.sticky_active_instance_id = key;
    // Unit/headless tests share the developer home; the object serialization
    // tests cover persistence and the packaged app writes through this path.
    if !cfg!(test) {
        save_sticky_model_selections(s);
    }
}

pub(crate) fn commit_model_selection(
    s: &mut ShellState,
    provider: &str,
    slug: &str,
    display_name: &str,
) {
    let instance_id = model_selection_instance_for_new_pick(s, provider);
    commit_model_selection_for_instance(s, provider, &instance_id, slug, display_name);
}

pub(crate) fn starred_slot_matches(
    preset: &state::StarredModelPreset,
    provider: &str,
    instance_id: &str,
    slug: &str,
) -> bool {
    preset.provider == provider && preset.instance_id == instance_id && preset.slug == slug
}

pub(crate) fn starred_model_is_starred(
    s: &ShellState,
    provider: &str,
    instance_id: &str,
    slug: &str,
) -> bool {
    s.starred
        .iter()
        .any(|preset| starred_slot_matches(preset, provider, instance_id, slug))
}

pub(crate) fn toggle_starred_model_for_instance(
    s: &mut ShellState,
    provider: &str,
    instance_id: &str,
    slug: &str,
) {
    if !USER_PROVIDER_KINDS.contains(&provider) || slug.trim().is_empty() {
        return;
    }
    let instance_id = if instance_id.trim().is_empty() {
        model_selection_instance_for_new_pick(s, provider)
    } else {
        instance_id.trim().to_string()
    };
    if s
        .starred
        .iter()
        .any(|preset| starred_slot_matches(preset, provider, &instance_id, slug))
    {
        s.starred
            .retain(|preset| !starred_slot_matches(preset, provider, &instance_id, slug));
    } else {
        let descriptor = crate::model_traits::runtime_descriptor_for_model(
            &s.model_runtime_descriptors,
            &instance_id,
            provider,
            slug,
        );
        let levels = crate::model_traits::effort_levels_for_model(provider, slug, descriptor);
        let runtime_effort = descriptor.and_then(crate::model_traits::descriptor_current_effort);
        let stored_effort = crate::model_options::current_effort(s);
        let effort = (!levels.is_empty()).then(|| {
            let index = crate::model_traits::selected_effort_index(
                &levels,
                stored_effort.as_deref().or(runtime_effort.as_deref()),
            );
            levels[index].value.clone()
        });
        let fast_mode = (crate::model_traits::supports_fast_control(provider, slug, descriptor)
            || crate::model_traits::supports_ultrafast_mode(provider, descriptor))
        .then_some(crate::model_options::effective_fast_mode_enabled(s));
        let service_tier = crate::model_options::current_ultrafast_enabled(s)
            .then(|| "ultrafast".to_string());
        let thinking = crate::model_options::current_thinking_enabled(s);
        s.starred.push(state::StarredModelPreset {
            provider: provider.to_string(),
            instance_id,
            slug: slug.to_string(),
            effort,
            fast_mode,
            service_tier,
            thinking,
        });
    }
    if !cfg!(test) {
        save_starred_models(s);
    }
}

#[cfg(test)]
pub(crate) fn toggle_starred_model(s: &mut ShellState, provider: &str, slug: &str) {
    let instance_id = model_selection_instance_for_new_pick(s, provider);
    toggle_starred_model_for_instance(s, provider, &instance_id, slug);
}

pub(crate) fn remove_starred_preset(s: &mut ShellState, index: usize) {
    if index < s.starred.len() {
        s.starred.remove(index);
        if !cfg!(test) {
            save_starred_models(s);
        }
    }
}

pub(super) fn set_default_new_chat_account(s: &mut ShellState, provider: &str, instance_id: &str) {
    s.default_provider = provider.to_string();
    s.default_provider_instance_id = instance_id.to_string();
    save_new_chat_default(provider, instance_id);
    if !s.model_explicit {
        if let Some(model) = s
            .models
            .iter()
            .find(|model| model.provider == provider && provider_enabled(s, &model.provider))
        {
            s.model_slug = model.slug.clone();
            s.model_name = model.name.clone();
        }
    }
}

pub(super) fn reset_default_new_chat_account(s: &mut ShellState) {
    set_default_new_chat_account(s, DEFAULT_NEW_CHAT_PROVIDER, "");
}

pub(super) fn provider_enabled(s: &ShellState, provider: &str) -> bool {
    !s.disabled_providers.iter().any(|disabled| disabled == provider)
}

pub(super) fn toggle_provider_in_disabled_list(disabled: &mut Vec<String>, provider: &str) {
    if disabled.iter().any(|entry| entry == provider) {
        disabled.retain(|entry| entry != provider);
    } else {
        disabled.push(provider.to_string());
    }
}

pub(super) fn toggle_provider_enabled(s: &mut ShellState, provider: &str) {
    toggle_provider_in_disabled_list(&mut s.disabled_providers, provider);
    save_disabled_providers(&s.disabled_providers);
    crate::commands::send(crate::commands::ShellCommand::SetProviderEnabled(
        provider.to_string(),
        provider_enabled(s, provider),
    ));
}
