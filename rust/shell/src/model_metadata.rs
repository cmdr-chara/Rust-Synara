//! Provider model metadata mirrored from the upstream contracts. The Rust
//! normalization/control flow here is original; the slug and alias data are
//! product metadata needed for behavior parity.
#![allow(dead_code)]

pub(crate) fn built_in_model_options(provider: &str) -> &'static [(&'static str, &'static str)] {
    match provider {
        "codex" => &[("gpt-6-astra", "GPT-6 Astra"), ("gpt-6-sol", "GPT-6 Sol"), ("gpt-6-luna", "GPT-6 Luna"), ("gpt-5.5", "GPT-5.5"), ("gpt-5.4", "GPT-5.4"), ("gpt-5.4-mini", "GPT-5.4 Mini"), ("gpt-5.3-codex", "GPT-5.3 Codex"), ("gpt-5.3-codex-spark", "GPT-5.3 Codex Spark"), ("gpt-5.2-codex", "GPT-5.2 Codex"), ("gpt-5.2", "GPT-5.2")],
        "claudeAgent" => &[("claude-fable-5-2", "Claude Fable 5.2"), ("claude-fable-5-1", "Claude Fable 5.1"), ("claude-fable-5", "Claude Fable 5"), ("claude-opus-5-5", "Claude Opus 5.5"), ("claude-opus-5", "Claude Opus 5"), ("claude-opus-4-8", "Claude Opus 4.8"), ("claude-opus-4-7", "Claude Opus 4.7"), ("claude-opus-4-6", "Claude Opus 4.6"), ("claude-opus-4-5", "Claude Opus 4.5"), ("claude-sonnet-5-5", "Claude Sonnet 5.5"), ("claude-sonnet-5", "Claude Sonnet 5"), ("claude-sonnet-4-6", "Claude Sonnet 4.6"), ("claude-haiku-5-5", "Claude Haiku 5.5"), ("claude-haiku-4-5", "Claude Haiku 4.5")],
        "cursor" => &[("auto", "Auto"), ("composer-2.5", "Composer 2.5"), ("claude-opus-5", "Claude Opus 5"), ("claude-opus-4-8", "Claude Opus 4.8"), ("claude-opus-4-7", "Claude Opus 4.7"), ("claude-opus-4-6", "Claude Opus 4.6"), ("claude-opus-4-5", "Claude Opus 4.5"), ("claude-fable-5", "Claude Fable 5"), ("claude-sonnet-5", "Claude Sonnet 5"), ("claude-sonnet-4-6", "Claude Sonnet 4.6"), ("claude-sonnet-4-5", "Claude Sonnet 4.5"), ("claude-sonnet-4", "Claude Sonnet 4"), ("claude-haiku-4-5", "Claude Haiku 4.5"), ("gpt-5.6-sol", "GPT-5.6 Sol"), ("gpt-5.6-terra", "GPT-5.6 Terra"), ("gpt-5.6-luna", "GPT-5.6 Luna"), ("gpt-5.5", "GPT-5.5"), ("gpt-5.4", "GPT-5.4"), ("gpt-5.4-mini", "GPT-5.4 Mini"), ("gpt-5.4-nano", "GPT-5.4 Nano"), ("gpt-5.3-codex", "GPT-5.3 Codex"), ("gpt-5.2", "GPT-5.2"), ("gpt-5.1", "GPT-5.1"), ("gpt-5-mini", "GPT-5 Mini"), ("grok-4.5", "Grok 4.5"), ("grok-4.6", "Grok 4.6"), ("gemini-3.1-pro", "Gemini 3.1 Pro"), ("gemini-3.6-flash", "Gemini 3.6 Flash"), ("gemini-3.5-flash", "Gemini 3.5 Flash"), ("gemini-3-flash", "Gemini 3 Flash"), ("gemini-2.5-flash", "Gemini 2.5 Flash"), ("kimi-k2.7-code", "Kimi K2.7 Code"), ("glm-5.2", "GLM 5.2")],
        "antigravity" => &[],
        "grok" => &[("grok-4.6", "Grok 4.6")],
        "droid" => &[("auto", "Auto Model"), ("claude-fable-5", "Claude Fable 5"), ("claude-opus-4-8", "Claude Opus 4.8"), ("claude-opus-4-8-fast", "Claude Opus 4.8 Fast"), ("claude-opus-4-7", "Claude Opus 4.7"), ("claude-opus-4-7-fast", "Claude Opus 4.7 Fast"), ("claude-opus-4-6", "Claude Opus 4.6"), ("claude-sonnet-5", "Claude Sonnet 5"), ("claude-sonnet-4-6", "Claude Sonnet 4.6"), ("claude-opus-4-5-20251101", "Claude Opus 4.5"), ("claude-sonnet-4-5-20250929", "Claude Sonnet 4.5"), ("claude-haiku-4-5-20251001", "Claude Haiku 4.5"), ("gpt-5.6-sol", "GPT-5.6 Sol"), ("gpt-5.6-terra", "GPT-5.6 Terra"), ("gpt-5.6-luna", "GPT-5.6 Luna"), ("gpt-5.5", "GPT-5.5"), ("gpt-5.5-fast", "GPT-5.5 Fast"), ("gpt-5.5-pro", "GPT-5.5 Pro"), ("gpt-5.4", "GPT-5.4"), ("gpt-5.4-fast", "GPT-5.4 Fast"), ("gpt-5.4-mini", "GPT-5.4 Mini"), ("gpt-5.3-codex", "GPT-5.3 Codex"), ("gpt-5.3-codex-fast", "GPT-5.3 Codex Fast"), ("gpt-5.2", "GPT-5.2"), ("gemini-3.1-pro-preview", "Gemini 3.1 Pro"), ("gemini-3.5-flash", "Gemini 3.5 Flash"), ("gemini-3-flash-preview", "Gemini 3 Flash"), ("glm-5.2", "GLM 5.2"), ("glm-5.2-fast", "GLM 5.2 Fast"), ("glm-5.1", "GLM 5.1"), ("nemotron-3-ultra", "Nemotron 3 Ultra"), ("kimi-k2.7-code", "Kimi K2.7 Code"), ("kimi-k2.6", "Kimi K2.6"), ("deepseek-v4-pro", "DeepSeek V4 Pro"), ("deepseek-v4-flash-0731", "DeepSeek V4 Flash 0731"), ("minimax-m3", "MiniMax M3"), ("minimax-m2.7", "MiniMax M2.7")],
        "opencode" => &[("openai/gpt-5", "OpenAI GPT-5")],
        "pi" => &[],
        "devin" => &[("adaptive", "Adaptive"), ("swe-1-6", "SWE 1.6"), ("swe-1-7", "SWE 1.7")],
        "omp" => &[],
        _ => &[],
    }
}

fn aliased_model_slug(provider: &str, key: &str) -> Option<&'static str> {
    match provider {
        "codex" => match key {
            "sol" => Some("gpt-6-sol"),
            "luna" => Some("gpt-6-luna"),
            "astra" => Some("gpt-6-astra"),
            "6" => Some("gpt-6-astra"),
            "gpt-6" => Some("gpt-6-astra"),
            "5.5" => Some("gpt-5.5"),
            "5.4" => Some("gpt-5.4"),
            "5.3" => Some("gpt-5.3-codex"),
            "gpt-5.3" => Some("gpt-5.3-codex"),
            "5.3-spark" => Some("gpt-5.3-codex-spark"),
            "gpt-5.3-spark" => Some("gpt-5.3-codex-spark"),
            _ => None,
        },
        "claudeAgent" => match key {
            "fable" => Some("claude-fable-5-2"),
            "fable-5.2" => Some("claude-fable-5-2"),
            "claude-fable-5.2" => Some("claude-fable-5-2"),
            "claude-fable-5-2" => Some("claude-fable-5-2"),
            "fable-5.1" => Some("claude-fable-5-1"),
            "claude-fable-5.1" => Some("claude-fable-5-1"),
            "claude-fable-5-1" => Some("claude-fable-5-1"),
            "fable-5" => Some("claude-fable-5"),
            "claude-fable-5" => Some("claude-fable-5"),
            "opus" => Some("claude-opus-5-5"),
            "opus-5.5" => Some("claude-opus-5-5"),
            "claude-opus-5.5" => Some("claude-opus-5-5"),
            "claude-opus-5-5" => Some("claude-opus-5-5"),
            "opus-5" => Some("claude-opus-5"),
            "claude-opus-5" => Some("claude-opus-5"),
            "opus-4.8" => Some("claude-opus-4-8"),
            "claude-opus-4.8" => Some("claude-opus-4-8"),
            "claude-opus-4-8-20260528" => Some("claude-opus-4-8"),
            "opus-4.7" => Some("claude-opus-4-7"),
            "claude-opus-4.7" => Some("claude-opus-4-7"),
            "claude-opus-4-7-20260416" => Some("claude-opus-4-7"),
            "opus-4.6" => Some("claude-opus-4-6"),
            "claude-opus-4.6" => Some("claude-opus-4-6"),
            "claude-opus-4-6-20251117" => Some("claude-opus-4-6"),
            "opus-4.5" => Some("claude-opus-4-5"),
            "claude-opus-4.5" => Some("claude-opus-4-5"),
            "claude-opus-4-5-20250120" => Some("claude-opus-4-5"),
            "sonnet" => Some("claude-sonnet-5-5"),
            "sonnet-5.5" => Some("claude-sonnet-5-5"),
            "claude-sonnet-5.5" => Some("claude-sonnet-5-5"),
            "claude-sonnet-5-5" => Some("claude-sonnet-5-5"),
            "sonnet-5" => Some("claude-sonnet-5"),
            "claude-sonnet-5" => Some("claude-sonnet-5"),
            "sonnet-4.6" => Some("claude-sonnet-4-6"),
            "claude-sonnet-4.6" => Some("claude-sonnet-4-6"),
            "claude-sonnet-4-6-20251117" => Some("claude-sonnet-4-6"),
            "haiku" => Some("claude-haiku-5-5"),
            "haiku-5.5" => Some("claude-haiku-5-5"),
            "claude-haiku-5.5" => Some("claude-haiku-5-5"),
            "claude-haiku-5-5" => Some("claude-haiku-5-5"),
            "haiku-4.5" => Some("claude-haiku-4-5"),
            "claude-haiku-4.5" => Some("claude-haiku-4-5"),
            "claude-haiku-4-5-20251001" => Some("claude-haiku-4-5"),
            _ => None,
        },
        "cursor" => match key {
            "auto" => Some("auto"),
            "default" => Some("auto"),
            "composer" => Some("composer-2.5"),
            "composer-2.5" => Some("composer-2.5"),
            "composer-2" => Some("composer-2.5"),
            "opus" => Some("claude-opus-5"),
            "opus-5" => Some("claude-opus-5"),
            "opus-4.8" => Some("claude-opus-4-8"),
            "opus-4.7" => Some("claude-opus-4-7"),
            "opus-4.6" => Some("claude-opus-4-6"),
            "opus-4.6-thinking" => Some("claude-opus-4-6"),
            "sonnet" => Some("claude-sonnet-5"),
            "sonnet-5" => Some("claude-sonnet-5"),
            "sonnet-4.6" => Some("claude-sonnet-4-6"),
            "fable" => Some("claude-fable-5"),
            "fable-5" => Some("claude-fable-5"),
            "sol" => Some("gpt-5.6-sol"),
            "5.6" => Some("gpt-5.6-sol"),
            "gpt-5.3" => Some("gpt-5.3-codex"),
            "codex-5.3" => Some("gpt-5.3-codex"),
            "grok" => Some("grok-4.6"),
            "grok-4.5" => Some("grok-4.5"),
            "grok-4.6" => Some("grok-4.6"),
            "cursor-grok-4.5" => Some("grok-4.5"),
            "cursor-grok-4.6" => Some("grok-4.6"),
            "gemini" => Some("gemini-3.1-pro"),
            "gemini-3" => Some("gemini-3.1-pro"),
            "gemini-3-pro" => Some("gemini-3.1-pro"),
            "gemini-3.1-pro-preview" => Some("gemini-3.1-pro"),
            "glm" => Some("glm-5.2"),
            "kimi" => Some("kimi-k2.7-code"),
            _ => None,
        },
        "grok" => match key {
            "grok" => Some("grok-build-0.1"),
            "build" => Some("grok-build-0.1"),
            "grok-build-0.1" => Some("grok-build-0.1"),
            "grok-build" => Some("grok-build"),
            "4.3" => Some("grok-build"),
            "grok-4" => Some("grok-build"),
            "grok-4.3" => Some("grok-build"),
            "grok-latest" => Some("grok-build"),
            "grok-code-fast" => Some("grok-build-0.1"),
            "grok-code-fast-1" => Some("grok-build-0.1"),
            "grok-code-fast-1-0825" => Some("grok-build-0.1"),
            "code-fast" => Some("grok-build-0.1"),
            "4.5" => Some("grok-4.5"),
            "grok-4.5" => Some("grok-4.5"),
            "4.6" => Some("grok-4.6"),
            "grok-4.6" => Some("grok-4.6"),
            _ => None,
        },
        "droid" => match key {
            "droid" => Some("claude-opus-4-8"),
            "factory" => Some("claude-opus-4-8"),
            "opus" => Some("claude-opus-4-8"),
            "opus-4.8" => Some("claude-opus-4-8"),
            "opus-fast" => Some("claude-opus-4-8-fast"),
            "opus-4.8-fast" => Some("claude-opus-4-8-fast"),
            "opus-4.7" => Some("claude-opus-4-7"),
            "opus-4.7-fast" => Some("claude-opus-4-7-fast"),
            "opus-4.6" => Some("claude-opus-4-6"),
            "sonnet" => Some("claude-sonnet-5"),
            "sonnet-5" => Some("claude-sonnet-5"),
            "sonnet-4.6" => Some("claude-sonnet-4-6"),
            "sonnet-4.5" => Some("claude-sonnet-4-5-20250929"),
            "fable" => Some("claude-fable-5"),
            "haiku" => Some("claude-haiku-4-5-20251001"),
            "5.5" => Some("gpt-5.5"),
            "5.5-fast" => Some("gpt-5.5-fast"),
            "5.5-pro" => Some("gpt-5.5-pro"),
            "5.4" => Some("gpt-5.4"),
            "5.4-fast" => Some("gpt-5.4-fast"),
            "5.4-mini" => Some("gpt-5.4-mini"),
            "5.3" => Some("gpt-5.3-codex"),
            "5.3-fast" => Some("gpt-5.3-codex-fast"),
            "gpt-5.3" => Some("gpt-5.3-codex"),
            "gemini-3-pro" => Some("gemini-3.1-pro-preview"),
            "gemini-3.1-pro" => Some("gemini-3.1-pro-preview"),
            "gemini-3.5-flash" => Some("gemini-3.5-flash"),
            "gemini-3-flash" => Some("gemini-3-flash-preview"),
            "glm" => Some("glm-5.2"),
            "glm-5.2" => Some("glm-5.2"),
            "glm-5.1" => Some("glm-5.1"),
            "nemotron" => Some("nemotron-3-ultra"),
            "kimi" => Some("kimi-k2.7-code"),
            "kimi-code" => Some("kimi-k2.7-code"),
            "deepseek" => Some("deepseek-v4-pro"),
            "minimax" => Some("minimax-m3"),
            _ => None,
        },
        "devin" => match key {
            "adaptive" => Some("adaptive"),
            "auto" => Some("adaptive"),
            "fast" => Some("swe-1-6"),
            "swe-1.6-fast" => Some("swe-1-6"),
            "swe-1.6" => Some("swe-1-6"),
            "swe-1.7" => Some("swe-1-7"),
            "swe" => Some("swe-1-6"),
            "swe-1-6" => Some("swe-1-6"),
            "swe-1-7" => Some("swe-1-7"),
            "opus" => Some("claude-opus-4-8"),
            "sonnet" => Some("claude-sonnet-5"),
            "fable" => Some("claude-fable-5"),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn strip_claude_context_window_suffix(value: &str) -> (&str, Option<String>) {
    if !value.ends_with(']') {
        return (value, None);
    }
    let Some(open) = value.rfind('[') else {
        return (value, None);
    };
    if open == 0 || value[open + 1..value.len() - 1].is_empty() {
        return (value, None);
    }
    (
        &value[..open],
        Some(value[open + 1..value.len() - 1].to_lowercase()),
    )
}

fn strip_cursor_parameterized_suffix(value: &str) -> String {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"\[[^\]]*\]$").unwrap())
        .replace(value, "")
        .into_owned()
}

fn strip_cursor_effort_suffix(value: String) -> String {
    for suffix in ["-extra-high", "-none", "-low", "-medium", "-high", "-xhigh"] {
        if let Some(stripped) = value.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    value
}

fn strip_cursor_suffix(value: String, suffix: &str) -> String {
    value
        .strip_suffix(suffix)
        .map(str::to_string)
        .unwrap_or(value)
}

/// Rust port of upstream `normalizeCursorModelVariantBaseId`. Cursor reports
/// effort/fast/thinking/context variants as separate rows; this canonicalizes
/// them to the base model id before catalog dedupe.
pub(crate) fn normalize_cursor_model_variant_base_id(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut base = strip_cursor_parameterized_suffix(trimmed);
    base = strip_cursor_suffix(base, "-fast");
    base = strip_cursor_effort_suffix(base);
    base = strip_cursor_suffix(base, "-thinking");
    base = strip_cursor_suffix(base, "-fast");
    base = strip_cursor_effort_suffix(base);

    if base.ends_with("-max") && !base.contains("codex-max") {
        base.truncate(base.len() - "-max".len());
    }

    static CLAUDE_MAX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    base = CLAUDE_MAX
        .get_or_init(|| regex::Regex::new(r"^claude-(\d+(?:\.\d+)?)-([a-z]+)-max$").unwrap())
        .replace_all(&base, "claude-$1-$2")
        .into_owned();
    base = strip_cursor_suffix(base, "-preview");

    static CLAUDE_REORDERED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    if let Some(captures) = CLAUDE_REORDERED
        .get_or_init(|| regex::Regex::new(r"^claude-(\d+(?:\.\d+)?)-([a-z]+)$").unwrap())
        .captures(&base)
    {
        let version = captures.get(1)?.as_str().replacen('.', "-", 1);
        let family = captures.get(2)?.as_str();
        return Some(format!("claude-{family}-{version}"));
    }
    Some(base)
}

/// Rust port of upstream `parseCursorCliReasoningEffort`.
pub(crate) fn parse_cursor_cli_reasoning_effort(model: &str) -> Option<String> {
    let tokens = model
        .trim()
        .to_lowercase()
        .split('-')
        .map(str::to_string)
        .collect::<Vec<_>>();
    for index in (0..tokens.len()).rev() {
        let token = tokens[index].as_str();
        if token.is_empty() {
            continue;
        }
        if token == "xhigh" {
            return Some("xhigh".to_string());
        }
        if token == "high" && index > 0 && tokens[index - 1] == "extra" {
            return Some("xhigh".to_string());
        }
        if matches!(token, "max" | "none" | "low" | "medium" | "high") {
            return Some(token.to_string());
        }
    }
    None
}

pub(crate) fn cursor_reasoning_label(value: &str) -> String {
    match value {
        "xhigh" => "Extra High".to_string(),
        "max" => "Max".to_string(),
        _ => {
            let mut chars = value.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

fn strip_cursor_name_pattern(value: &str, pattern: &str) -> String {
    regex::Regex::new(pattern)
        .unwrap()
        .replace(value, "")
        .into_owned()
}

/// Rust port of upstream `removeVariantNameSuffix`.
pub(crate) fn remove_cursor_variant_name_suffix(name: &str) -> String {
    let out = strip_cursor_name_pattern(name, r"(?i)\s+Fast$");
    let out = strip_cursor_name_pattern(&out, r"(?i)\s+Thinking$");
    let out = strip_cursor_name_pattern(&out, r"(?i)\s+Fast$");
    let out = strip_cursor_name_pattern(&out, r"(?i)\s+(?:None|Low|Medium|High|Extra High)$");
    strip_cursor_name_pattern(&out, r"\s+1M$").trim().to_string()
}

/// Rust port of upstream `normalizeModelSlug`: trim, Claude context suffix,
/// Devin `-medium` compatibility suffix, then case-insensitive provider aliases.
pub(crate) fn normalize_model_slug(value: &str, provider: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (provider_scoped, claude_suffix) = if provider == "claudeAgent" {
        strip_claude_context_window_suffix(trimmed)
    } else if provider == "devin"
        && trimmed == trimmed.to_lowercase()
        && trimmed.ends_with("-medium")
    {
        (&trimmed[..trimmed.len() - "-medium".len()], None)
    } else {
        (trimmed, None)
    };
    let alias_key = provider_scoped.to_lowercase();
    let normalized = aliased_model_slug(provider, &alias_key)
        .map(str::to_string)
        .unwrap_or_else(|| provider_scoped.to_string());
    if provider == "claudeAgent" && claude_suffix.as_deref() == Some("1m") {
        format!("{normalized}[1m]")
    } else {
        normalized
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ClaudeFamilyModelVersion {
    family: &'static str,
    major: u32,
    minor: u32,
}

fn parse_claude_family_model_version(slug: &str) -> Option<ClaudeFamilyModelVersion> {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let normalized_slug = slug.trim().to_lowercase();
    let captures = PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r"^claude-(fable|opus|sonnet|haiku)-(\d{1,2})(?:-(\d{1,2}))?(?:-\d{8})?$",
            )
            .unwrap()
        })
        .captures(normalized_slug.as_str())?;
    let family = match captures.get(1)?.as_str() {
        "fable" => "fable",
        "opus" => "opus",
        "sonnet" => "sonnet",
        "haiku" => "haiku",
        _ => return None,
    };
    Some(ClaudeFamilyModelVersion {
        family,
        major: captures.get(2)?.as_str().parse().ok()?,
        minor: captures
            .get(3)
            .and_then(|value| value.as_str().parse().ok())
            .unwrap_or(0),
    })
}

fn newest_claude_catalog_model_by_family(
) -> std::collections::BTreeMap<&'static str, (&'static str, ClaudeFamilyModelVersion)> {
    let mut newest = std::collections::BTreeMap::new();
    for (slug, _) in built_in_model_options("claudeAgent") {
        let Some(version) = parse_claude_family_model_version(slug) else {
            continue;
        };
        let replace = newest
            .get(version.family)
            .is_none_or(|(_, current): &(&'static str, ClaudeFamilyModelVersion)| {
                (version.major, version.minor) > (current.major, current.minor)
            });
        if replace {
            newest.insert(version.family, (*slug, version));
        }
    }
    newest
}

/// Rust port of upstream `resolveNewestKnownClaudeFamilyModel`. Catalog and
/// older ids return `None`; only a newer versioned id in a known Claude family
/// borrows that family's newest catalog model.
pub(crate) fn resolve_newest_known_claude_family_model(model: &str) -> Option<&'static str> {
    let normalized = normalize_model_slug(model, "claudeAgent");
    if normalized.is_empty() {
        return None;
    }
    let (base, _) = strip_claude_context_window_suffix(&normalized);
    if is_built_in_model_slug("claudeAgent", base) {
        return None;
    }
    let version = parse_claude_family_model_version(base)?;
    let newest_by_family = newest_claude_catalog_model_by_family();
    let (slug, newest) = newest_by_family.get(version.family)?;
    ((version.major, version.minor) > (newest.major, newest.minor)).then_some(*slug)
}

pub(crate) fn is_built_in_model_slug(provider: &str, slug: &str) -> bool {
    built_in_model_options(provider).iter().any(|(built_in, _)| *built_in == slug)
}

/// JavaScript string length is measured in UTF-16 code units; upstream uses
/// `slug.length` for the custom-model limit.
pub(crate) fn model_slug_length(value: &str) -> usize {
    value.encode_utf16().count()
}

// ── Static model capabilities ─────────────────────────────────────────
// Product metadata mirrored from upstream contracts; runtime discovery can
// override these startup fallbacks.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StaticEffortControl {
    ApiEffort,
    ProviderSetting,
    PromptPrefix,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StaticEffortSpec {
    pub(crate) value: &'static str,
    pub(crate) label: &'static str,
    pub(crate) is_default: bool,
    pub(crate) control: StaticEffortControl,
    pub(crate) api_effort_value: Option<&'static str>,
    pub(crate) description: Option<&'static str>,
}

const fn effort(value: &'static str, label: &'static str, is_default: bool) -> StaticEffortSpec {
    StaticEffortSpec { value, label, is_default, control: StaticEffortControl::ApiEffort, api_effort_value: None, description: None }
}
const fn prompt_effort(value: &'static str, label: &'static str) -> StaticEffortSpec {
    StaticEffortSpec { value, label, is_default: false, control: StaticEffortControl::PromptPrefix, api_effort_value: None, description: None }
}
const fn setting_effort(value: &'static str, label: &'static str, api_effort_value: &'static str) -> StaticEffortSpec {
    StaticEffortSpec { value, label, is_default: false, control: StaticEffortControl::ProviderSetting, api_effort_value: Some(api_effort_value), description: Some("xhigh + workflows") }
}
const fn described_effort(value: &'static str, label: &'static str, is_default: bool, description: &'static str) -> StaticEffortSpec {
    StaticEffortSpec { value, label, is_default, control: StaticEffortControl::ApiEffort, api_effort_value: None, description: Some(description) }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StaticContextOption {
    pub(crate) value: &'static str,
    pub(crate) label: &'static str,
    pub(crate) is_default: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StaticModelCapabilities {
    pub(crate) efforts: &'static [StaticEffortSpec],
    pub(crate) supports_fast_mode: bool,
    pub(crate) supports_thinking_toggle: bool,
    pub(crate) prompt_injected_efforts: &'static [&'static str],
    pub(crate) context_window_options: &'static [StaticContextOption],
    pub(crate) auto_compact_window_options: &'static [StaticContextOption],
    pub(crate) context_window_tokens: Option<u32>,
}

const EMPTY_STATIC_CAPS: StaticModelCapabilities = StaticModelCapabilities {
    efforts: &[], supports_fast_mode: false, supports_thinking_toggle: false,
    prompt_injected_efforts: &[], context_window_options: &[], auto_compact_window_options: &[], context_window_tokens: None,
};
const CLAUDE_AUTO_COMPACT_WINDOWS: [StaticContextOption; 4] = [
    StaticContextOption { value: "auto", label: "Auto (Claude Code)", is_default: true },
    StaticContextOption { value: "200k", label: "200k", is_default: false },
    StaticContextOption { value: "400k", label: "400k", is_default: false },
    StaticContextOption { value: "1m", label: "1M", is_default: false },
];

const fn caps(efforts: &'static [StaticEffortSpec], fast: bool, thinking: bool) -> StaticModelCapabilities {
    StaticModelCapabilities { efforts, supports_fast_mode: fast, supports_thinking_toggle: thinking, prompt_injected_efforts: &[], context_window_options: &[], auto_compact_window_options: &[], context_window_tokens: None }
}
const fn claude_caps(efforts: &'static [StaticEffortSpec], fast: bool, thinking: bool, injected: &'static [&'static str]) -> StaticModelCapabilities {
    StaticModelCapabilities { efforts, supports_fast_mode: fast, supports_thinking_toggle: thinking, prompt_injected_efforts: injected, context_window_options: &[], auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS, context_window_tokens: Some(1_000_000) }
}

const CODEX_GPT5: [StaticEffortSpec; 4] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false)];
const CODEX_GPT55: [StaticEffortSpec; 4] = [effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false)];
const CODEX_GPT6: [StaticEffortSpec; 6] = [effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false),effort("max","Max",false),effort("ultra","Ultra",false)];
const CODEX_GPT6_LUNA: [StaticEffortSpec; 5] = [effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false),effort("max","Max",false)];

const CLAUDE_NO_FAST_XHIGH: [StaticEffortSpec; 6] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false),effort("max","Max",false),setting_effort("ultracode","Ultracode","xhigh")];
const CLAUDE_FLAGSHIP: [StaticEffortSpec; 7] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false),effort("max","Max",false),prompt_effort("ultrathink","Ultrathink"),setting_effort("ultracode","Ultracode","xhigh")];
const CLAUDE_EXTENDED: [StaticEffortSpec; 5] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("max","Max",false),prompt_effort("ultrathink","Ultrathink")];
const CLAUDE_OPUS45: [StaticEffortSpec; 3] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true)];
const ULTRATHINK: [&str; 1] = ["ultrathink"];
const CLAUDE_NO_FAST_XHIGH_CAPS: StaticModelCapabilities = claude_caps(&CLAUDE_NO_FAST_XHIGH,false,false,&[]);
const CLAUDE_FABLE52_CAPS: StaticModelCapabilities = claude_caps(&CLAUDE_NO_FAST_XHIGH,true,false,&[]);
const CLAUDE_OPUS5_CAPS: StaticModelCapabilities = claude_caps(&CLAUDE_NO_FAST_XHIGH,true,false,&[]);
const CLAUDE_FLAGSHIP_CAPS: StaticModelCapabilities = claude_caps(&CLAUDE_FLAGSHIP,true,false,&ULTRATHINK);
const CLAUDE_EXTENDED_CAPS: StaticModelCapabilities = claude_caps(&CLAUDE_EXTENDED,true,false,&ULTRATHINK);
const CLAUDE_EXTENDED_NOFAST_CAPS: StaticModelCapabilities = claude_caps(&CLAUDE_EXTENDED,false,false,&ULTRATHINK);
const CLAUDE_OPUS45_CAPS: StaticModelCapabilities = StaticModelCapabilities { auto_compact_window_options: &[], context_window_tokens: Some(200_000), ..claude_caps(&CLAUDE_OPUS45,false,false,&[]) };
const CLAUDE_HAIKU45_CAPS: StaticModelCapabilities = StaticModelCapabilities { auto_compact_window_options: &[], context_window_tokens: Some(200_000), ..claude_caps(&[],false,true,&[]) };

const GROK_LOW: StaticEffortSpec = described_effort("low","Low",false,"Quick, fast implementations");
const GROK_MEDIUM: StaticEffortSpec = described_effort("medium","Medium",false,"Balanced effort with standard implementation and testing");
const GROK_HIGH: StaticEffortSpec = described_effort("high","High",false,"Higher implementation quality with extensive reasoning");
const GROK_XHIGH: StaticEffortSpec = described_effort("xhigh","Extra High",false,"Highest effort and reasoning level");
const GROK_BUILD: [StaticEffortSpec; 4] = [effort("none","None",false),StaticEffortSpec{is_default:true,..GROK_LOW},GROK_MEDIUM,GROK_HIGH];
const GROK45: [StaticEffortSpec; 3] = [GROK_LOW,GROK_MEDIUM,StaticEffortSpec{is_default:true,..GROK_HIGH}];
const GROK46: [StaticEffortSpec; 4] = [GROK_LOW,GROK_MEDIUM,StaticEffortSpec{is_default:true,..GROK_HIGH},GROK_XHIGH];

const CURSOR_CLAUDE: [StaticEffortSpec; 5] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false),effort("max","Max",false)];
const CURSOR_GPT56: [StaticEffortSpec; 6] = [effort("none","None",false),effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false),effort("max","Max",false)];
const CURSOR_GPT5X: [StaticEffortSpec; 5] = [effort("none","None",false),effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false)];
const CURSOR_CODEX: [StaticEffortSpec; 4] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false)];
const CURSOR_LMH: [StaticEffortSpec; 3] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true)];
const CURSOR_HIGH_MAX: [StaticEffortSpec; 2] = [effort("high","High",true),effort("max","Max",false)];
const CURSOR_HIGH_ONLY: [StaticEffortSpec; 1] = [effort("high","High",true)];
const CURSOR_MEDIUM_ONLY: [StaticEffortSpec; 1] = [effort("medium","Medium",true)];
const CURSOR_GEMINI36: [StaticEffortSpec; 4] = [effort("minimal","Minimal",false),effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true)];
const CURSOR_GLM: [StaticEffortSpec; 2] = [effort("high","High",true),effort("max","Max",false)];

const DROID_CLAUDE_XHIGH: [StaticEffortSpec; 6] = [effort("off","Off",false),effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false),effort("max","Max",false)];
const DROID_CLAUDE_MAX: [StaticEffortSpec; 5] = [effort("off","Off",false),effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("max","Max",false)];
const DROID_CLAUDE_BASIC: [StaticEffortSpec; 4] = [effort("off","Off",true),effort("low","Low",false),effort("medium","Medium",false),effort("high","High",false)];
const DROID_GPT_MEDIUM: [StaticEffortSpec; 4] = [effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false)];
const DROID_GPT56: [StaticEffortSpec; 6] = [effort("none","None",false),effort("low","Low",false),effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false),effort("max","Maximum",false)];
const DROID_GPT_PRO: [StaticEffortSpec; 3] = [effort("medium","Medium",true),effort("high","High",false),effort("xhigh","Extra High",false)];
const DROID_GPT_HIGH: [StaticEffortSpec; 5] = [effort("none","None",false),effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true),effort("xhigh","Extra High",false)];
const DROID_GPT52: [StaticEffortSpec; 5] = [effort("off","Off",false),effort("low","Low",true),effort("medium","Medium",false),effort("high","High",false),effort("xhigh","Extra High",false)];
const DROID_GEMINI_HIGH: [StaticEffortSpec; 3] = [effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true)];
const DROID_GEMINI_MINIMAL: [StaticEffortSpec; 4] = [effort("minimal","Minimal",false),effort("low","Low",false),effort("medium","Medium",false),effort("high","High",true)];
const DROID_CORE_HIGH: [StaticEffortSpec; 2] = [effort("off","Off",false),effort("high","High",true)];
const DROID_CORE_DEEPSEEK: [StaticEffortSpec; 4] = [effort("off","Off",false),effort("low","Low",false),effort("high","High",true),effort("max","Max",false)];
const DROID_HIGH_ONLY: [StaticEffortSpec; 1] = [effort("high","High",true)];

fn exact_static_model_capabilities(provider: &str, slug: &str) -> StaticModelCapabilities {
    match provider {
        "codex" => match slug {
            "gpt-6-astra" | "gpt-6-sol" => caps(&CODEX_GPT6,true,false),
            "gpt-6-luna" => caps(&CODEX_GPT6_LUNA,true,false),
            "gpt-5.5" => caps(&CODEX_GPT55,true,false),
            "gpt-5.4"|"gpt-5.4-mini"|"gpt-5.3-codex"|"gpt-5.3-codex-spark"|"gpt-5.2-codex"|"gpt-5.2" => caps(&CODEX_GPT5,true,false),
            _ => EMPTY_STATIC_CAPS,
        },
        "claudeAgent" => match slug {
            "claude-fable-5-2" => CLAUDE_FABLE52_CAPS,
            "claude-fable-5-1"|"claude-fable-5" => CLAUDE_NO_FAST_XHIGH_CAPS,
            "claude-opus-5-5"|"claude-opus-5" => CLAUDE_OPUS5_CAPS,
            "claude-opus-4-8"|"claude-opus-4-7" => CLAUDE_FLAGSHIP_CAPS,
            "claude-opus-4-6" => CLAUDE_EXTENDED_CAPS,
            "claude-opus-4-5" => CLAUDE_OPUS45_CAPS,
            "claude-sonnet-5-5"|"claude-sonnet-5"|"claude-haiku-5-5" => CLAUDE_NO_FAST_XHIGH_CAPS,
            "claude-sonnet-4-6" => CLAUDE_EXTENDED_NOFAST_CAPS,
            "claude-haiku-4-5" => CLAUDE_HAIKU45_CAPS,
            _ => EMPTY_STATIC_CAPS,
        },
        "grok" => match slug {
            "grok-4.6" => caps(&GROK46,false,false),
            "grok-4.5" => caps(&GROK45,false,false),
            "grok-build"|"grok-build-0.1" => caps(&GROK_BUILD,false,false),
            _ => EMPTY_STATIC_CAPS,
        },
        "cursor" => match slug {
            "composer-2.5" => caps(&[],true,false),
            "claude-opus-5"|"claude-opus-4-8"|"claude-opus-4-7" => caps(&CURSOR_CLAUDE,true,true),
            "claude-opus-4-6" => caps(&CURSOR_HIGH_MAX,false,true),
            "claude-opus-4-5" => caps(&CURSOR_HIGH_ONLY,false,true),
            "claude-fable-5"|"claude-sonnet-5" => caps(&CURSOR_CLAUDE,false,true),
            "claude-sonnet-4-6" => caps(&CURSOR_MEDIUM_ONLY,false,true),
            "claude-sonnet-4-5"|"claude-sonnet-4" => caps(&[],false,true),
            "gpt-5.6-sol"|"gpt-5.6-terra"|"gpt-5.6-luna" => caps(&CURSOR_GPT56,true,false),
            "gpt-5.5"|"gpt-5.4" => caps(&CURSOR_GPT5X,true,false),
            "gpt-5.4-mini"|"gpt-5.4-nano" => caps(&CURSOR_GPT5X,false,false),
            "gpt-5.3-codex"|"gpt-5.2" => caps(&CURSOR_CODEX,true,false),
            "gpt-5.1" => caps(&CURSOR_LMH,false,false),
            "grok-4.5" => caps(&CURSOR_LMH,true,false),
            "grok-4.6" => caps(&CURSOR_CODEX,true,false),
            "gemini-3.6-flash" => caps(&CURSOR_GEMINI36,false,false),
            "glm-5.2" => caps(&CURSOR_GLM,false,false),
            _ => EMPTY_STATIC_CAPS,
        },
        "droid" => match slug {
            "claude-fable-5"|"claude-opus-4-8"|"claude-opus-4-8-fast"|"claude-sonnet-5" => caps(&DROID_CLAUDE_XHIGH,false,false),
            "claude-opus-4-7"|"claude-opus-4-7-fast"|"claude-opus-4-6"|"claude-sonnet-4-6" => caps(&DROID_CLAUDE_MAX,false,false),
            "claude-opus-4-5-20251101"|"claude-sonnet-4-5-20250929"|"claude-haiku-4-5-20251001" => caps(&DROID_CLAUDE_BASIC,false,false),
            "gpt-5.6-sol"|"gpt-5.6-terra"|"gpt-5.6-luna" => caps(&DROID_GPT56,false,false),
            "gpt-5.5"|"gpt-5.5-fast"|"gpt-5.4"|"gpt-5.4-fast"|"gpt-5.3-codex"|"gpt-5.3-codex-fast" => caps(&DROID_GPT_MEDIUM,false,false),
            "gpt-5.5-pro" => caps(&DROID_GPT_PRO,false,false),
            "gpt-5.4-mini" => caps(&DROID_GPT_HIGH,false,false),
            "gpt-5.2" => caps(&DROID_GPT52,false,false),
            "gemini-3.1-pro-preview" => caps(&DROID_GEMINI_HIGH,false,false),
            "gemini-3.5-flash"|"gemini-3-flash-preview" => caps(&DROID_GEMINI_MINIMAL,false,false),
            "glm-5.2"|"glm-5.2-fast"|"glm-5.1"|"nemotron-3-ultra"|"kimi-k2.7-code"|"kimi-k2.6" => caps(&DROID_CORE_HIGH,false,false),
            "deepseek-v4-pro"|"deepseek-v4-flash-0731" => caps(&DROID_CORE_DEEPSEEK,false,false),
            "minimax-m3"|"minimax-m2.7" => caps(&DROID_HIGH_ONLY,false,false),
            _ => EMPTY_STATIC_CAPS,
        },
        "devin" => match slug {
            "swe-1-6"|"swe-1-7" => caps(&[],true,false),
            _ => EMPTY_STATIC_CAPS,
        },
        _ => EMPTY_STATIC_CAPS,
    }
}

fn resolve_grok_static_efforts(model: &str) -> &'static [StaticEffortSpec] {
    let slug = model.trim().to_lowercase();
    let version = regex::Regex::new(r"grok-(\d+)\.(\d+)").ok()
        .and_then(|pattern| pattern.captures(&slug))
        .and_then(|captures| Some((captures.get(1)?.as_str().parse::<u32>().ok()?, captures.get(2)?.as_str().parse::<u32>().ok()?)));
    if let Some((major, minor)) = version {
        if major > 4 || (major == 4 && minor >= 6) { return &GROK46; }
        if major == 4 && minor == 5 { return &GROK45; }
    }
    &GROK_BUILD
}

/// Static startup capabilities for a normalized provider model. Exact catalog
/// entries win; only newer Claude-family releases and Grok generations inherit
/// their family ladder, matching upstream `getModelCapabilities`.
pub(crate) fn static_model_capabilities(provider: &str, model: &str) -> StaticModelCapabilities {
    let normalized = normalize_model_slug(model, provider);
    if normalized.is_empty() { return EMPTY_STATIC_CAPS; }
    let base = if provider == "claudeAgent" { strip_claude_context_window_suffix(&normalized).0.to_string() } else { normalized };
    let exact = exact_static_model_capabilities(provider, &base);
    if !exact.efforts.is_empty() || exact.supports_fast_mode || exact.supports_thinking_toggle || !exact.auto_compact_window_options.is_empty() {
        return exact;
    }
    if provider == "claudeAgent" {
        if let Some(newest) = resolve_newest_known_claude_family_model(&base) {
            return exact_static_model_capabilities(provider, newest);
        }
    }
    if provider == "grok" {
        return caps(resolve_grok_static_efforts(&base), false, false);
    }
    exact
}
