use super::{
    El, Kit, ShellState, col, el, provider_display_name, row, set_card, set_row_action,
    set_subhead, settings_caption, settings_row, text, type_,
};
use crate::commands::{ShellCommand, send};
use serde_json::Value;

pub(super) fn refresh(s: &mut ShellState) {
    if !s.profile_loading {
        s.profile_loading = true;
        send(ShellCommand::FetchProfile);
    }
}

fn number(value: &Value) -> String {
    value
        .as_f64()
        .map_or_else(|| "—".into(), |n| format!("{n:.0}"))
}

fn days(value: &Value) -> String {
    let unit = if value.as_f64() == Some(1.0) {
        "day"
    } else {
        "days"
    };
    format!("{} {unit}", number(value))
}

fn percent(label: &str, value: &Value, basis: &str) -> String {
    value
        .as_f64()
        .map_or_else(|| label.to_owned(), |p| format!("{label} · {p:.1}%{basis}"))
}

fn top_provider(insights: &Value, tokens: &Value) -> String {
    let (data, basis) = if tokens["available"] == true && tokens["topProvider"].is_string() {
        (tokens, " of tokens")
    } else {
        (insights, " of turns")
    };
    let Some(provider) = data["topProvider"].as_str() else {
        return "—".into();
    };
    percent(
        provider_display_name(provider),
        &data["topProviderPercent"],
        basis,
    )
}

fn heatmap(cells: &Value, unit: &str, k: &Kit) -> El {
    let mut grid = row().key("profile-heatmap").w_full().gap(3.);
    let mut week = col().gap(3.).grow(1.);
    for (index, cell) in cells.as_array().into_iter().flatten().enumerate() {
        let weekday = cell["weekday"].as_u64().unwrap_or(0);
        if index == 0 {
            week = week.pt(weekday as f32 * 12.);
        } else if weekday == 0 {
            grid = grid.child(week);
            week = col().gap(3.).grow(1.);
        }
        let day = cell["day"].as_str().unwrap_or_default();
        let level = cell["intensity"].as_f64().unwrap_or_default() as f32;
        let fill = if level == 0. {
            k.c.border_base
        } else {
            k.c.text_base.alpha(0.15 + level * 0.2)
        };
        week = week.child(
            el().key(format!("activity-{day}"))
                .w_full()
                .h(9.)
                .radius(2.)
                .fill(fill)
                .role("img")
                .label(format!("{day} · {} {unit}", number(&cell["count"]))),
        );
    }
    grid.child(week)
}

pub(super) fn body(s: &ShellState, k: &Kit, scale: f32) -> El {
    let stats = &s.profile_stats;
    let tokens = &s.profile_tokens;
    let activity = &stats["activity"];
    let insights = &stats["insights"];
    let mut body = col().key("sb-profile").gap(4.);
    let account = if s.account_state == "signed-in" {
        settings_row("Account", "Signed in", k)
    } else if s.sso_busy {
        settings_row("Account", "Signing in…", k)
    } else {
        set_row_action(
            "Synara account",
            "Sign in to sync your profile.",
            "Sign in",
            k,
            |s| {
                if !s.sso_busy {
                    s.sso_busy = true;
                    send(ShellCommand::SignInSso("google".into()));
                }
            },
        )
    };
    body = body.child(set_card("sb-profile-account", k, scale, vec![account]));
    if !s.sso_error.is_empty() {
        body = body.child(settings_caption(&s.sso_error, k));
    }
    if stats.is_null() {
        return body.child(if s.profile_loading {
            settings_caption("Loading activity…", k)
        } else {
            set_row_action(
                "Activity unavailable",
                "Could not load this device’s activity.",
                "Retry",
                k,
                refresh,
            )
        });
    }

    let token_count = |field: &str| match tokens[field].as_f64() {
        Some(count) => crate::context_window::format_tokens(Some(count)),
        None if s.profile_loading => "…".into(),
        None => "—".into(),
    };
    let has_tokens = tokens["available"] == true;
    let (cells, unit) = if has_tokens {
        (&tokens["heatmap"], "tokens")
    } else {
        (&activity["heatmap"], "prompts")
    };
    let mut tiles = row().w_full().gap(8.);
    for (label, value) in [
        ("Lifetime tokens", token_count("lifetimeTotalTokens")),
        ("Peak day", token_count("peakDayTokens")),
        ("Total prompts", number(&activity["totalPromptsSent"])),
        ("Current streak", days(&activity["currentStreakDays"])),
        ("Longest streak", days(&activity["longestStreakDays"])),
    ] {
        tiles = tiles.child(
            col()
                .key(format!("stat-{label}"))
                .grow(1.)
                .min_w(0.)
                .gap(5.)
                .child(text(label).font(type_::ui_xs()).color(k.c.text_muted))
                .child(text(value).font(type_::body()).color(k.c.text_base)),
        );
    }
    let mut rows = vec![tiles, heatmap(cells, unit, k)];
    let claude = stats["providerModels"]
        .as_array()
        .is_some_and(|entries| entries.iter().any(|m| m["provider"] == "claudeAgent"))
        || tokens["providers"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|p| p == "claudeAgent"));
    if claude {
        rows.push(settings_caption("Claude token totals use verifiable records. Older history and other providers are estimates.", k));
    }
    let missing: Vec<_> = tokens["unavailableProviders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(provider_display_name)
        .collect();
    if !missing.is_empty() {
        rows.push(settings_caption(
            &format!("Token totals unavailable for {}.", missing.join(", ")),
            k,
        ));
    }
    let reasoning = percent(
        insights["topReasoning"].as_str().unwrap_or("—"),
        &insights["topReasoningPercent"],
        "",
    );
    body = body
        .child(set_subhead(&format!("Activity · {unit}"), k))
        .child(set_card("sb-profile-stats", k, scale, rows))
        .child(set_subhead("Activity insights", k))
        .child(set_card(
            "sb-profile-insights",
            k,
            scale,
            vec![
                settings_row("Most used provider", &top_provider(insights, tokens), k),
                settings_row("Most used reasoning", &reasoning, k),
                settings_row(
                    "Most active hour",
                    stats["activeHours"]["label"].as_str().unwrap_or("—"),
                    k,
                ),
                settings_row(
                    "Most worked project",
                    stats["mostWorkedProject"]["title"].as_str().unwrap_or("—"),
                    k,
                ),
                settings_row("Skills explored", &number(&insights["skillsExplored"]), k),
                settings_row(
                    "Total skills used",
                    &number(&insights["totalSkillsUsed"]),
                    k,
                ),
                settings_row("Total threads", &number(&activity["totalThreads"]), k),
            ],
        ));
    let skills: Vec<_> = stats["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|skill| {
            settings_row(
                skill["displayName"].as_str().unwrap_or("—"),
                &number(&skill["runCount"]),
                k,
            )
        })
        .collect();
    if !skills.is_empty() {
        body = body.child(set_subhead("Skills", k)).child(set_card(
            "sb-profile-skills",
            k,
            scale,
            skills,
        ));
    }
    let (entries, basis) =
        if has_tokens && tokens["models"].as_array().is_some_and(|m| !m.is_empty()) {
            (&tokens["models"], "tokens")
        } else {
            (&stats["providerModels"], "turns")
        };
    let models: Vec<_> = entries
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let provider = provider_display_name(m["provider"].as_str().unwrap_or_default());
            settings_row(
                m["model"].as_str().unwrap_or("—"),
                &percent(provider, &m["percent"], ""),
                k,
            )
        })
        .collect();
    if !models.is_empty() {
        body = body
            .child(set_subhead(&format!("Model usage · {basis}"), k))
            .child(set_card("sb-profile-models", k, scale, models));
    }
    body
}

pub(super) fn accounts(s: &ShellState, k: &Kit, scale: f32) -> El {
    if let Some(editor) = super::account_editor::panel(s, k, scale) {
        return editor;
    }
    let mut rows = Vec::new();
    for account in &s.provider_account_options {
        let live = s
            .provider_rows
            .iter()
            .find(|r| r.instance_id == account.instance_id);
        let status = match live {
            _ if !account.enabled => "Disabled",
            Some(r) if !r.installed => "Not installed",
            Some(r) if r.auth_status == "authenticated" && !r.auth_label.is_empty() => {
                &r.auth_label
            }
            Some(r) if r.auth_status == "authenticated" => "Connected",
            Some(r) if r.auth_status == "unauthenticated" => "Not signed in",
            _ => "Authentication unknown",
        };
        let provider = provider_display_name(&account.provider);
        let label = if account.is_default && account.label == provider {
            format!("{provider} · Default")
        } else {
            format!("{provider} · {}", account.label)
        };
        let entry = account.clone();
        rows.push(
            row()
                .w_full()
                .items_center()
                .gap(12.)
                .child(col().grow(1.).child(settings_row(&label, status, k)))
                .child(
                    crate::motion::text_button(
                        format!("edit-account-{}", account.instance_id),
                        &format!("Edit {label}"),
                        "Edit",
                        k,
                    )
                    .on_press(move |s: &mut ShellState| s.account_editor.open(&entry)),
                ),
        );
    }
    for row in &s.provider_rows {
        if !s
            .provider_account_options
            .iter()
            .any(|a| a.instance_id == row.instance_id)
        {
            rows.push(settings_row(&row.display, &row.auth_label, k));
        }
    }
    rows.push(set_row_action(
        "Manage agents",
        "Enable providers and manage sign-ins.",
        "Providers",
        k,
        |s| super::select_settings_section(s, "providers"),
    ));
    col().key("sb-accounts").gap(4.)
        .child(set_card("sb-accounts-main", k, scale, rows))
        .child(settings_caption("A chat stays on the account it started with. Pick the account for a new chat in the model picker.", k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_token_provider_falls_back_to_turns() {
        let turns = json!({"topProvider":"claudeAgent", "topProviderPercent":80});
        let mut tokens = json!({"available":true,"topProviderPercent":60.1});
        assert_eq!(top_provider(&turns, &tokens), "Claude · 80.0% of turns");
        tokens["topProvider"] = json!("codex");
        assert_eq!(top_provider(&turns, &tokens), "Codex · 60.1% of tokens");
        assert_eq!(days(&json!(1.0)), "1 day");
    }
}
