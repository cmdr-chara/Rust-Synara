use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextWindowUsage {
    pub used_tokens: f64,
    pub used_percent: Option<f64>,
    pub max_tokens: Option<f64>,
    pub remaining_tokens: Option<f64>,
    pub used_percentage: Option<f64>,
}

impl ContextWindowUsage {
    pub fn normalized_percentage(&self) -> f64 {
        self.used_percentage.unwrap_or(0.0).clamp(0.0, 100.0)
    }

    pub fn has_reliable_token_ratio(&self) -> bool {
        self.max_tokens.is_some()
            && (self.used_tokens > 0.0 || self.used_percent.is_none() || self.remaining_tokens.is_some())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContextWindowRuntime {
    pub latest_max_tokens: Option<f64>,
    pub latest_cache_model: Option<String>,
    pub usage: Option<ContextWindowUsage>,
    pub observed_model: Option<String>,
    pub observed_max_tokens: Option<f64>,
    pub applied_value: Option<String>,
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn positive_number(value: Option<&Value>) -> Option<f64> {
    finite_number(value).filter(|value| *value > 0.0)
}

fn valid_iso_date_time(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
}

fn valid_nonnegative_int(value: Option<&Value>) -> bool {
    value.is_none_or(|value| {
        value
            .as_f64()
            .is_some_and(|number| number.is_finite() && number >= 0.0 && number.fract() == 0.0)
    })
}

fn valid_positive_int(value: Option<&Value>) -> bool {
    value.is_none_or(|value| {
        value
            .as_f64()
            .is_some_and(|number| number.is_finite() && number > 0.0 && number.fract() == 0.0)
    })
}

fn valid_cache_model(value: Option<&Value>) -> Option<String> {
    let cache = value?.as_object()?;
    if !valid_iso_date_time(cache.get("observedAt")) {
        return None;
    }
    if !matches!(
        cache.get("state").and_then(Value::as_str),
        Some("likely-warm" | "likely-expired" | "unknown")
    ) || !matches!(
        cache.get("source").and_then(Value::as_str),
        Some("session-start" | "request-usage" | "local-estimate")
    ) {
        return None;
    }
    if !valid_nonnegative_int(cache.get("contextTokens"))
        || !valid_positive_int(cache.get("ttlSeconds"))
        || !valid_positive_int(cache.get("partialTtlSeconds"))
    {
        return None;
    }
    if let Some(value) = cache.get("estimatedCacheWriteUsd") {
        let Some(number) = value.as_f64() else {
            return None;
        };
        if !number.is_finite() || number < 0.0 {
            return None;
        }
    }
    for key in ["nativeSessionId", "lifecycleGeneration", "processId"] {
        if let Some(value) = cache.get(key) {
            if value.as_str().is_none_or(|value| value.trim().is_empty()) {
                return None;
            }
        }
    }
    for key in ["lastResponseAt", "cacheReferenceAt"] {
        if cache.get(key).is_some() && !valid_iso_date_time(cache.get(key)) {
            return None;
        }
    }
    if let Some(last_request) = cache.get("lastRequest") {
        let Some(request) = last_request.as_object() else {
            return None;
        };
        match request.get("messageId").and_then(Value::as_str) {
            Some(message_id) if !message_id.trim().is_empty() => {}
            _ => return None,
        }
        for key in [
            "inputTokens",
            "cacheReadInputTokens",
            "cacheCreationInputTokens",
        ] {
            if !valid_nonnegative_int(request.get(key)) {
                return None;
            }
        }
    }
    cache
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn completed_compaction(activity: &Value) -> bool {
    if activity.get("kind").and_then(Value::as_str) != Some("context-compaction") {
        return false;
    }
    let payload = activity.get("payload");
    payload
        .and_then(|value| value.get("state"))
        .and_then(Value::as_str)
        == Some("compacted")
        || payload
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            == Some("completed")
}

fn configured_key(activity: &Value) -> String {
    let payload = activity.get("payload");
    if payload
        .and_then(|value| value.get("cleared"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return "auto".to_string();
    }
    finite_number(payload.and_then(|value| value.get("maxTokens")))
        .map(|value| {
            if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
                format!("{value:.0}")
            } else {
                value.to_string()
            }
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn latest_snapshot(activities: &[Value]) -> (Option<ContextWindowUsage>, Option<String>) {
    for activity in activities.iter().rev() {
        let kind = activity.get("kind").and_then(Value::as_str);
        if kind == Some("context-window.configured") || completed_compaction(activity) {
            return (None, None);
        }
        if kind != Some("context-window.updated") {
            continue;
        }
        let payload = activity.get("payload");
        let raw_used_tokens = finite_number(payload.and_then(|value| value.get("usedTokens")));
        let used_tokens = raw_used_tokens.unwrap_or(0.0);
        let used_percent = finite_number(payload.and_then(|value| value.get("usedPercent")))
            .map(|value| value.clamp(0.0, 100.0));
        let max_tokens = finite_number(payload.and_then(|value| value.get("maxTokens")));
        if used_tokens <= 0.0
            && used_percent.is_none()
            && max_tokens.is_none_or(|value| value <= 0.0)
        {
            continue;
        }
        let positive_max_tokens = max_tokens.filter(|value| value.is_finite() && *value > 0.0);
        let used_percentage = used_percent.or_else(|| {
            positive_max_tokens.map(|max_tokens| ((used_tokens / max_tokens) * 100.0).min(100.0))
        });
        let has_reliable_token_usage = raw_used_tokens.is_some()
            && (used_tokens > 0.0 || used_percent.is_none() || positive_max_tokens.is_some());
        let remaining_tokens = if has_reliable_token_usage {
            positive_max_tokens.map(|max_tokens| (max_tokens - used_tokens).max(0.0).round())
        } else {
            None
        };
        return (
            Some(ContextWindowUsage {
                used_tokens,
                used_percent,
                max_tokens,
                remaining_tokens,
                used_percentage,
            }),
            valid_cache_model(payload.and_then(|value| value.get("claudeCache"))),
        );
    }
    (None, None)
}

fn observed_budget(activities: &[Value]) -> Option<(String, f64)> {
    let mut counted: Vec<(String, f64)> = Vec::new();
    let mut pending: Vec<(String, f64)> = Vec::new();
    let mut newest_configured_key: Option<String> = None;
    for activity in activities.iter().rev() {
        let kind = activity.get("kind").and_then(Value::as_str);
        if kind == Some("provider.handoff") {
            break;
        }
        if kind == Some("context-window.configured") {
            let key = configured_key(activity);
            if newest_configured_key.is_none() {
                newest_configured_key = Some(key.clone());
            }
            if Some(&key) != newest_configured_key.as_ref() {
                break;
            }
            counted.append(&mut pending);
            continue;
        }
        if kind != Some("context-window.updated") {
            continue;
        }
        let payload = activity.get("payload");
        let Some(model) = valid_cache_model(payload.and_then(|value| value.get("claudeCache")))
        else {
            continue;
        };
        let Some(max_tokens) = positive_number(payload.and_then(|value| value.get("maxTokens")))
        else {
            continue;
        };
        pending.push((model, max_tokens));
    }
    if newest_configured_key.is_none() {
        counted.append(&mut pending);
    }
    let newest_model = counted.first()?.0.clone();
    let max_tokens = counted
        .iter()
        .filter(|(model, _)| model == &newest_model)
        .map(|(_, max_tokens)| *max_tokens)
        .fold(0.0, f64::max);
    (max_tokens > 0.0).then_some((newest_model, max_tokens))
}

fn applied_value(activities: &[Value]) -> Option<String> {
    let activity = activities.iter().rev().find(|activity| {
        activity.get("kind").and_then(Value::as_str) == Some("context-window.configured")
    })?;
    let payload = activity.get("payload");
    if payload
        .and_then(|value| value.get("cleared"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some("auto".to_string());
    }
    match positive_number(payload.and_then(|value| value.get("maxTokens")))? {
        value if value == 200_000.0 => Some("200k".to_string()),
        value if value == 400_000.0 => Some("400k".to_string()),
        value if value == 1_000_000.0 => Some("1m".to_string()),
        _ => None,
    }
}

pub(crate) fn runtime_from_activities(activities: &[Value]) -> ContextWindowRuntime {
    let (usage, latest_cache_model) = latest_snapshot(activities);
    let latest_max_tokens = usage.as_ref().and_then(|usage| usage.max_tokens);
    let observed = observed_budget(activities);
    ContextWindowRuntime {
        latest_max_tokens,
        latest_cache_model,
        usage,
        observed_model: observed.as_ref().map(|(model, _)| model.clone()),
        observed_max_tokens: observed.map(|(_, max_tokens)| max_tokens),
        applied_value: applied_value(activities),
    }
}

pub(crate) fn format_tokens(value: Option<f64>) -> String {
    let Some(value) = value.filter(|value| value.is_finite()) else {
        return "0".to_string();
    };
    if value < 1_000.0 {
        return format!("{:.0}", value);
    }
    if value < 10_000.0 {
        return format!("{:.1}k", value / 1_000.0).replace(".0k", "k");
    }
    if value < 1_000_000.0 {
        return format!("{:.0}k", value / 1_000.0);
    }
    format!("{:.1}m", value / 1_000_000.0).replace(".0m", "m")
}

pub(crate) fn format_percentage(value: Option<f64>) -> Option<String> {
    let value = value.filter(|value| value.is_finite())?;
    if value < 10.0 {
        return Some(format!("{value:.1}%").replace(".0%", "%"));
    }
    Some(format!("{:.0}%", value.round()))
}

pub(crate) fn meter_display(usage: &ContextWindowUsage) -> (Option<String>, String, f64, String) {
    let used_percentage_label = format_percentage(usage.used_percentage);
    let token_usage_label = format_tokens(Some(usage.used_tokens));
    let normalized_percentage = usage.normalized_percentage();
    let aria_label = used_percentage_label
        .as_ref()
        .map(|label| format!("Context window {label} used"))
        .unwrap_or_else(|| format!("Context window {token_usage_label} tokens used"));
    (used_percentage_label, token_usage_label, normalized_percentage, aria_label)
}

pub(crate) fn format_selection_label(value: &str) -> Option<String> {
    let normalized = value.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if normalized == "auto" {
        return Some("Auto".to_string());
    }
    if normalized == "1m" {
        return Some("1M".to_string());
    }
    if normalized == "200k" {
        return Some("200k".to_string());
    }
    if let Some(prefix) = normalized.strip_suffix('m') {
        return Some(format!("{prefix}M"));
    }
    Some(normalized)
}

fn infer_selection_value(max_tokens: Option<f64>) -> Option<String> {
    let max_tokens = max_tokens.filter(|value| value.is_finite() && *value > 0.0)?;
    let mut best: Option<(&str, f64)> = None;
    for (value, known) in [
        ("200k", 200_000.0),
        ("400k", 400_000.0),
        ("1m", 1_000_000.0),
    ] {
        let distance = (max_tokens - known).abs() / known;
        if best.is_none_or(|(_, best_distance)| distance < best_distance) {
            best = Some((value, distance));
        }
    }
    let (value, distance) = best?;
    (distance <= 0.2).then_some(value.to_string())
}

fn claude_model_base(value: &str) -> String {
    let normalized = crate::model_metadata::normalize_model_slug(value, "claudeAgent");
    crate::model_metadata::strip_claude_context_window_suffix(&normalized)
        .0
        .to_string()
}

/// Composer context budget label, behaviorally ported from upstream
/// `deriveComposerContextWindowLabel` for the thread activity shape Rune stores.
pub(crate) fn composer_label(
    provider: &str,
    model: &str,
    runtime: Option<&ContextWindowRuntime>,
    selected_value: Option<&str>,
) -> Option<String> {
    if provider != "claudeAgent" {
        return None;
    }
    // ChatView always passes the observed-budget derivation result, even when
    // that result is null; unlike direct helper tests it does not fall back to
    // the latest snapshot's cache model. Keeping that distinction prevents a
    // stale pre-handoff cache observation from sizing a new session.
    let observed_model = runtime.and_then(|runtime| runtime.observed_model.clone());
    let observed_max_tokens = runtime.and_then(|runtime| runtime.observed_max_tokens);
    let same_model = observed_model
        .as_deref()
        .is_some_and(|observed| claude_model_base(observed) == claude_model_base(model));
    let budget = if same_model {
        infer_selection_value(observed_max_tokens).and_then(|value| format_selection_label(&value))
    } else {
        None
    };

    let applied_value = runtime.and_then(|runtime| runtime.applied_value.as_deref());
    let active_label = applied_value.and_then(format_selection_label);
    let selected_label = selected_value.and_then(format_selection_label);
    let pending_selected_label = match (applied_value, selected_value, selected_label.as_ref()) {
        (Some(active), Some(selected), Some(label))
            if !selected.trim().is_empty()
                && selected.trim().to_lowercase() != active.trim().to_lowercase() =>
        {
            Some(label.clone())
        }
        _ => None,
    };
    let has_pending_selected_label = pending_selected_label.is_some();
    let pending = pending_selected_label.or_else(|| {
        if same_model {
            None
        } else {
            selected_label.clone()
        }
    });
    if let Some(budget) = budget {
        return Some(match pending {
            Some(pending) => format!("({budget} · {pending} next)"),
            None => format!("({budget})"),
        });
    }
    let selected_label = selected_label?;
    if selected_label == "Auto" && !has_pending_selected_label {
        return None;
    }
    let mode = if pending.is_some() || active_label.is_none() {
        "next"
    } else {
        "target"
    };
    Some(format!("({selected_label} {mode})"))
}
