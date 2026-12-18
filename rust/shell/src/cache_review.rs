//! Composer hold panel for Claude cold-cache resume review, ported from
//! upstream `ComposerClaudeCacheReviewPanel` behavior without copying its JSX.

use crate::state::ShellState;
use crate::theme::Synara;
use crate::type_scale::type_;
use rune::{Color, El, col, el, row, text};
use serde_json::Value;

fn duration_label(seconds: i64) -> String {
    if seconds < 60 {
        return "less than a minute".into();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" });
    }
    let hours = minutes / 60;
    let remaining = minutes % 60;
    if remaining > 0 {
        format!("{} hour{} {} min", hours, if hours == 1 { "" } else { "s" }, remaining)
    } else {
        format!("{} hour{}", hours, if hours == 1 { "" } else { "s" })
    }
}

fn idle_seconds(review: &Value) -> Option<i64> {
    let created = crate::commands::parse_iso_seconds_pub(review.get("createdAt")?.as_str()?)?;
    let last = crate::commands::parse_iso_seconds_pub(
        review.get("assessment")?.get("lastResponseAt")?.as_str()?,
    )?;
    Some((created - last).max(0))
}

/// Panel compact availability deliberately excludes the cache-review hold and
/// the standalone `isWorking` ordering. Upstream passes the general Claude
/// compaction reason here, so the recommended row is not disabled by the very
/// hold it resolves.
pub(crate) fn compact_disabled_reason(s: &ShellState) -> Option<&'static str> {
    let thread_id = s.selected_thread.as_deref()?;
    let thread = s.threads.iter().find(|thread| thread.id == thread_id)?;
    let (provider, instance_id, _, _) = crate::selected_model_runtime_context(s)?;
    if provider != "claudeAgent" || thread.provider != "claudeAgent" {
        return Some("Compaction is unavailable for this Claude session.");
    }
    let native_key = (instance_id, provider);
    let discovery_reason = match s.model_native_commands.get(&native_key) {
        None => Some("Checking Claude's available commands..."),
        Some(commands) if !commands.iter().any(|command| command == "compact") => {
            Some("Compaction is unavailable for this Claude session.")
        }
        Some(_) => None,
    };
    if discovery_reason.is_some() {
        return discovery_reason;
    }
    let active_turn = s.working
        || matches!(
            thread.turn_status.as_str(),
            "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending" | "started"
        )
        || matches!(thread.session_status.as_str(), "running" | "connecting" | "waiting");
    if active_turn {
        return Some("Wait for Claude and its background tasks to finish.");
    }
    if thread.has_pending_approval || thread.has_pending_user_input {
        return Some("Resolve the pending request before compacting.");
    }
    None
}

#[allow(clippy::too_many_arguments)]

fn copy_lines(copy: &str, width: f32, font_size: f32) -> f32 {
    // Rune's text measure is renderer-side; this intentionally conservative
    // average-glyph estimate is only used to reserve vertical space so the
    // transcript/composer flex chain cannot push the panel off-window.
    let glyphs = copy.chars().count().max(1) as f32;
    ((glyphs * font_size * 0.52) / width.max(1.0)).ceil().max(1.0)
}

/// Reserved height for the visible review panel in the started-thread layout.
/// The transcript viewport is explicitly sized in Rune (rather than flexing
/// like upstream), so it must subtract the panel's natural height.
pub(crate) fn estimated_panel_height(s: &ShellState) -> f32 {
    let Some(thread_id) = s.selected_thread.as_deref() else {
        return 0.0;
    };
    let Some(thread) = s
        .threads
        .iter()
        .find(|thread| thread.id == thread_id && thread.has_claude_cache_review)
    else {
        return 0.0;
    };
    let review = &thread.claude_cache_review;
    let status = review.get("status").and_then(Value::as_str).unwrap_or("pending");
    if status == "responding" || status == "compacting" {
        return 0.0;
    }
    let content_w = crate::composer::chat_column_max(s.appearance_chat_width) - 28.0;
    let body = if status == "uncertain" {
        "Claude may have accepted the request. Sending is paused until its status can be confirmed."
    } else {
        "Resuming the full session will consume a substantial portion of your usage limits. We recommend resuming from a summary. Your message is saved until you choose."
    };
    let descriptions = [
        "Summarize this session, then send your message",
        "Send your message with the full history",
        "Resume as-is now and stop asking. Turn it back on in Settings → Providers",
        "Keep your message without sending it",
    ];
    let row_h: f32 = descriptions
        .iter()
        .map(|description| 12.0 + 19.5 + 2.0 + copy_lines(description, content_w - 20.0, 12.0) * 18.0)
        .sum();
    let error_h = review
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
        .map(|error| 8.0 + copy_lines(error, content_w, 13.0) * 19.5)
        .unwrap_or(0.0);
    24.0
        + copy_lines("This session is 1 hour 15 min old and 120k tokens.", content_w, 13.0) * 19.5
        + 6.0
        + copy_lines(body, content_w, 13.0) * 19.5
        + error_h
        + 10.0
        + row_h
        + 6.0
        + 8.0
}

fn choice_row(
    key: &'static str,
    label: &'static str,
    description: String,
    primary: bool,
    disabled: bool,
    thread_id: String,
    review_id: String,
    message_id: String,
    decision: &'static str,
    disable_future_reviews: bool,
    t: &Synara,
) -> El {
    let clickable = !disabled;
    let label_color = if primary { t.accent_blue } else { t.foreground };
    let content = row()
        .key(format!("{key}-content"))
        .w_full()
        .items_center()
        .gap(10.0)
        .child(
            col()
                .key(format!("{key}-copy"))
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    row()
                        .key(format!("{key}-label-row"))
                        .items_center()
                        .gap(6.0)
                        .child(text(label).font(type_::label_medium()).color(label_color)),
                )
                .child(text(description).w_full().wrap().font(type_::ui_sm()).color(t.muted_foreground)),
        );
    el()
        .key(key)
        .role("button")
        .label(label)
        .w_full()
        .px(10.0)
        .py(6.0)
        .radius(8.0)
        .fill(Color::WHITE.alpha(0.0))
        .hover_fill(if disabled { Color::WHITE.alpha(0.0) } else { t.button_secondary_hover })
        .opacity(if disabled { 0.5 } else { 1.0 })
        .focusable(!disabled)
        .press_on_return()
        .focus_ring(2.0, 0.0, t.accent_orange)
        .child(content)
        .on_press(move |_s: &mut ShellState| {
            if clickable {
                crate::commands::send(crate::commands::ShellCommand::RespondClaudeCacheReview {
                    thread_id: thread_id.clone(),
                    review_id: review_id.clone(),
                    message_id: message_id.clone(),
                    decision: decision.to_string(),
                    disable_future_reviews,
                });
            }
        })
        .into()
}

/// Upstream `ComposerClaudeCacheReviewPanel`: the durable user message remains
/// visible in the transcript while this card owns the resume decision.
pub(crate) fn panel(s: &ShellState, t: &Synara) -> El {
    let Some(thread_id) = s.selected_thread.as_deref() else {
        return el().key("claude-cache-review-none");
    };
    let Some(thread) = s.threads.iter().find(|thread| thread.id == thread_id) else {
        return el().key("claude-cache-review-none");
    };
    let review = thread.claude_cache_review.clone();
    if review.is_null()
        || matches!(
            review.get("status").and_then(Value::as_str),
            Some("responding") | Some("compacting")
        )
    {
        return el().key("claude-cache-review-none");
    }
    let status = review.get("status").and_then(Value::as_str).unwrap_or("pending");
    let actionable = matches!(status, "pending" | "failed");
    let disabled = !actionable;
    let assessment = review.get("assessment").cloned().unwrap_or(Value::Null);
    let context_tokens = assessment.get("contextTokens").and_then(Value::as_f64);
    let title = if status == "uncertain" {
        "Request status is uncertain".to_string()
    } else if let (Some(idle), Some(tokens)) = (idle_seconds(&review), context_tokens) {
        format!(
            "This session is {} old and {} tokens.",
            duration_label(idle),
            crate::context_window::format_tokens(Some(tokens))
        )
    } else {
        "Claude's prompt cache likely expired".to_string()
    };
    let body = if status == "uncertain" {
        "Claude may have accepted the request. Sending is paused until its status can be confirmed."
    } else {
        "Resuming the full session will consume a substantial portion of your usage limits. We recommend resuming from a summary. Your message is saved until you choose."
    };
    let review_id = review.get("reviewId").and_then(Value::as_str).unwrap_or("").to_string();
    let message_id = review.get("messageId").and_then(Value::as_str).unwrap_or("").to_string();
    let tid = thread_id.to_string();
    let compact_reason = compact_disabled_reason(s);
    let compact_disabled = disabled || compact_reason.is_some();
    let choices = col()
        .key("claude-cache-review-choices")
        .w_full()
        .pt(10.0)
        .gap(2.0)
        .child(choice_row(
            "claude-cache-choice-compact",
            "Resume from summary (recommended)",
            compact_reason.unwrap_or("Summarize this session, then send your message").to_string(),
            true,
            compact_disabled,
            tid.clone(),
            review_id.clone(),
            message_id.clone(),
            "compact",
            false,
            t,
        ))
        .child(choice_row(
            "claude-cache-choice-continue",
            "Resume full session as-is",
            "Send your message with the full history".into(),
            false,
            disabled,
            tid.clone(),
            review_id.clone(),
            message_id.clone(),
            "continue",
            false,
            t,
        ))
        .child(choice_row(
            "claude-cache-choice-never",
            "Don't ask me again",
            "Resume as-is now and stop asking. Turn it back on in Settings → Providers".into(),
            false,
            disabled,
            tid.clone(),
            review_id.clone(),
            message_id.clone(),
            "continue",
            true,
            t,
        ))
        .child(choice_row(
            "claude-cache-choice-cancel",
            "Cancel this send",
            "Keep your message without sending it".into(),
            false,
            disabled,
            tid,
            review_id,
            message_id,
            "cancel",
            false,
            t,
        ));
    let error_text = review.get("error").and_then(Value::as_str).unwrap_or("");
    let destructive = if s.ui_dark_theme() { crate::theme::c("#f87171") } else { crate::theme::c("#dc2626") };
    let mut card = col()
        .key("claude-cache-review-panel")
        .w_full()
        .fill(t.card)
        .border(1.0, t.border)
        .radius(19.2)
        .px(14.0)
        .py(12.0)
        .child(
            text(title)
                .w_full()
                .wrap()
                .font(rune::TextStyle::new(13.0, 500.0).lh(19.5))
                .color(t.foreground),
        )
        .child(
            el()
                .key("claude-cache-review-body-wrap")
                .w_full()
                .pt(6.0)
                .child(text(body).w_full().wrap().font(type_::body()).color(t.muted_foreground)),
        );
    if !error_text.is_empty() {
        card = card.child(
            el()
                .key("claude-cache-review-error-wrap")
                .w_full()
                .pt(8.0)
                .child(text(error_text).w_full().wrap().font(type_::body()).color(destructive)),
        );
    }
    card = card.child(choices);
    el()
        .key("claude-cache-review-section")
        .role("group")
        .label("Claude cache review")
        .w_full()
        .pb(8.0)
        .child(card)
        .into()
}

#[cfg(test)]
pub(crate) fn duration_label_for_test(seconds: i64) -> String {
    duration_label(seconds)
}
