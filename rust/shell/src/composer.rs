//! The composer, structured 1:1 with upstream Electron: a centered 736px
//! column, the surface card (radius 19.2, card fill, hairline border), the
//! editor area, and the footer row with the model chip capsule on the left
//! and the round send button on the right.

use crate::state::ShellState;
use crate::theme::Synara;
use crate::type_scale::type_;
use rune::{Color, El, col, el, row, text, text_input};
use rune_theme_opencode::icons::{ARROW_UP, CHEVRON_DOWN};
pub(crate) mod voice;

pub const CHAT_COLUMN_MAX: f32 = 736.0;
pub const CHAT_COLUMN_WIDE: f32 = 1152.0;
pub const CHAT_COLUMN_FULL: f32 = 100_000.0;

pub(crate) const COMPOSER_FOOTER_MAX_TIER: usize = 4;
pub(crate) const COMPOSER_FOOTER_TIER_PROMOTION_SLACK_PX: f32 = 32.0;
pub(crate) const COMPOSER_FOOTER_COMPACT_BREAKPOINT_PX: f32 = 620.0;
pub(crate) const COMPOSER_FOOTER_WIDE_ACTIONS_COMPACT_BREAKPOINT_PX: f32 = 720.0;

/// Upstream width breakpoint for the composer footer. Wide pending-input/plan
/// actions use the larger breakpoint because they compete for the same row.
pub(crate) fn should_use_compact_composer_footer(width: Option<f32>, has_wide_actions: bool) -> bool {
    let breakpoint = if has_wide_actions {
        COMPOSER_FOOTER_WIDE_ACTIONS_COMPACT_BREAKPOINT_PX
    } else {
        COMPOSER_FOOTER_COMPACT_BREAKPOINT_PX
    };
    width.is_some_and(|width| width < breakpoint)
}

/// Pending user-input and plan follow-up actions are not yet separate Rune
/// composer surfaces, so the current port never has the upstream wide-action set.
pub(crate) fn composer_footer_has_wide_actions(_s: &ShellState) -> bool {
    false
}

pub(crate) fn composer_footer_compact(s: &ShellState) -> bool {
    should_use_compact_composer_footer(
        s.composer_footer_form_width,
        composer_footer_has_wide_actions(s),
    )
}

pub(crate) const COMPOSER_RESUME_CLICK_GUARD_SECONDS: f64 = 0.5;

/// Upstream `resolveTurnResumeTarget` + `shouldOfferComposerResume` target part.
/// An interrupted latest turn offers Continue, and a newest user request that
/// never linked to a turn offers Resend. Failed turns keep their Continue-task
/// banner, and live turns never offer Resume.
pub(crate) fn thread_detail_offers_composer_resume(thread: &serde_json::Value) -> bool {
    let Some(messages) = thread.get("messages").and_then(serde_json::Value::as_array) else {
        return false;
    };
    if messages.is_empty() {
        return false;
    }
    let latest_state = thread
        .get("latestTurn")
        .and_then(|turn| turn.get("state").or_else(|| turn.get("status")))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if latest_state == "running" {
        return false;
    }
    let mut resend = false;
    for message in messages.iter().rev() {
        let role = message
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if role == "assistant" {
            break;
        }
        if role != "user" {
            continue;
        }
        if message
            .get("startsNewTurn")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        {
            continue;
        }
        if message.get("turnId").is_none_or(serde_json::Value::is_null) {
            resend = true;
        }
        break;
    }
    resend || latest_state == "interrupted"
}

pub(crate) fn composer_has_sendable_content(s: &ShellState) -> bool {
    !s.prompt.text.trim().is_empty() || !s.attachments.is_empty()
}

/// Upstream `ChatComposerFooter`/`ChatView` primary action: a draft with text or
/// any attachment submits; only an empty draft with an eligible interrupted turn
/// resumes. Matches `hasContent` taking precedence over `showResume`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerSubmitIntent {
    Send,
    Resume,
    None,
}

pub(crate) fn composer_submit_intent(s: &ShellState) -> ComposerSubmitIntent {
    if composer_has_sendable_content(s) {
        ComposerSubmitIntent::Send
    } else if composer_show_resume(s) && !composer_resume_disabled(s) {
        ComposerSubmitIntent::Resume
    } else {
        ComposerSubmitIntent::None
    }
}

/// Upstream `showComposerResume` eligibility excluding the empty-composer
/// content check: a server thread with messages, no live work, no pending
/// request, no usage-limit wait, no held cache review, and no actionable plan
/// follow-up prompt.
pub(crate) fn composer_resume_available(s: &ShellState) -> bool {
    if s.working || !s.composer_resume_target_available {
        return false;
    }
    let Some(thread_id) = s.selected_thread.as_deref() else {
        return false;
    };
    let Some(thread) = s.threads.iter().find(|thread| thread.id == thread_id) else {
        return false;
    };
    if thread.has_pending_approval
        || thread.has_pending_user_input
        || thread.has_claude_cache_review
        || thread.has_usage_limit_recovery
        || thread.has_actionable_proposed_plan
    {
        return false;
    }
    true
}

/// Upstream footer `showResume`: the empty composer's Send circle becomes
/// Resume when the thread offers a resume target.
pub(crate) fn composer_show_resume(s: &ShellState) -> bool {
    composer_resume_available(s) && !composer_has_sendable_content(s)
}

pub(crate) fn composer_resume_disabled(s: &ShellState) -> bool {
    s.selected_thread
        .as_deref()
        .and_then(|thread_id| s.threads.iter().find(|thread| thread.id == thread_id))
        .is_some_and(|thread| !thread.sidechat_expired_at.trim().is_empty())
}

/// Resume ignores clicks for 500ms after Stop leaves the footer, so a repeated
/// Stop click cannot resume the task it just stopped.
pub(crate) fn composer_resume_click_allowed(s: &ShellState, clock: f64) -> bool {
    clock >= s.composer_resume_guard_until_clock
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ComposerFooterControlsPlan {
    pub(crate) show_context_meter: bool,
    pub(crate) show_account_name: bool,
    pub(crate) show_context_window_label: bool,
    pub(crate) show_effort_bars: bool,
    pub(crate) relocate_leading_controls: bool,
}

/// Progressive footer degradation order, matching the upstream composer footer:
/// context meter, account name, context label + effort bars, then relocated
/// leading controls. Model and effort names remain visible.
pub(crate) fn composer_footer_plan_for_tier(tier: usize, has_context_meter: bool) -> ComposerFooterControlsPlan {
    ComposerFooterControlsPlan {
        show_context_meter: has_context_meter && tier < 1,
        show_account_name: tier < 2,
        show_context_window_label: tier < 3,
        show_effort_bars: tier < 3,
        relocate_leading_controls: tier >= 4,
    }
}

/// One measured-overflow pass. Index i records the footer width at which tier i
/// last overflowed; promotion requires that width plus 32px of slack.
pub(crate) fn resolve_next_composer_footer_tier(
    current_tier: usize,
    client_width: f32,
    is_overflowing: bool,
    demotion_widths: [Option<f32>; COMPOSER_FOOTER_MAX_TIER],
) -> (usize, [Option<f32>; COMPOSER_FOOTER_MAX_TIER]) {
    let mut widths = demotion_widths;
    let mut tier = current_tier.min(COMPOSER_FOOTER_MAX_TIER);
    while tier > 0 {
        let richer_overflowed_at = widths[tier - 1];
        if let Some(width) = richer_overflowed_at {
            if client_width < width + COMPOSER_FOOTER_TIER_PROMOTION_SLACK_PX {
                break;
            }
        }
        tier -= 1;
    }
    if is_overflowing && tier < COMPOSER_FOOTER_MAX_TIER {
        widths[tier] = Some(client_width);
        tier += 1;
    }
    (tier, widths)
}

/// Before tier 3 upstream demotes as soon as the model name ellipsizes. At the
/// deepest tiers it keeps ellipsizing, but treats a narrower-than-52px span as a
/// reason to demote again while any tier remains.
pub(crate) fn composer_footer_model_label_needs_space(
    tier: usize,
    width: Option<f32>,
    truncated: bool,
) -> bool {
    truncated && (tier < 3 || width.is_some_and(|width| width < 52.0))
}

/// Upstream `--app-chat-max-width`: standard 46rem, wide 72rem, full unbounded.
pub fn chat_column_max(mode: usize) -> f32 {
    match mode {
        1 => CHAT_COLUMN_WIDE,
        2 => CHAT_COLUMN_FULL,
        _ => CHAT_COLUMN_MAX,
    }
}

/// Upstream chips show the short model name, not the full provider/model slug.
pub fn display_name(name_or_slug: &str) -> String {
    let short = name_or_slug.rsplit('/').next().unwrap_or(name_or_slug);
    short.to_string()
}

pub(crate) fn composer_model_display_name(provider: &str, name: &str) -> String {
    if provider == "claudeAgent"
        && name
            .get(.."claude".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("claude"))
    {
        let rest = &name["claude".len()..];
        if rest.chars().next().is_some_and(char::is_whitespace) {
            let trimmed = rest.trim_start();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if provider == "codex"
        && name.len() > "gpt-".len()
        && name
            .get(.."gpt-".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("gpt-"))
    {
        let rest = &name["gpt-".len()..];
        if rest.chars().next().is_some_and(|ch| !ch.is_whitespace()) {
            return rest.to_string();
        }
    }
    name.to_string()
}

pub(crate) fn composer_footer_uses_status_row(s: &ShellState) -> bool {
    s.surface == "chat" && s.selected_thread.is_some()
}

pub(crate) fn composer_context_window_runtime(
    s: &ShellState,
) -> Option<&crate::context_window::ContextWindowRuntime> {
    if !s.selected_thread.as_deref().is_some_and(|thread_id| {
        thread_id == s.context_window_runtime_thread_id
    }) {
        return None;
    }
    s.context_window_runtime.as_ref()
}

pub(crate) fn composer_context_window_usage(
    s: &ShellState,
) -> Option<&crate::context_window::ContextWindowUsage> {
    composer_context_window_runtime(s)?.usage.as_ref()
}

pub(crate) fn composer_cumulative_cost_usd(s: &ShellState) -> Option<f64> {
    if !s.selected_thread.as_deref().is_some_and(|thread_id| {
        thread_id == s.context_window_runtime_thread_id
    }) {
        return None;
    }
    s.cumulative_cost_usd
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerCompactAction {
    pub thread_id: String,
    pub disabled_reason: Option<&'static str>,
    pub submitting: bool,
}

/// Upstream standalone Claude compact action availability for the thread
/// states Rune currently models. Cache-review holds and background-task
/// detection remain separate provider-runtime gaps.
pub(crate) fn composer_compact_action(s: &ShellState) -> Option<ComposerCompactAction> {
    let thread_id = s.selected_thread.as_deref()?;
    let thread = s.threads.iter().find(|thread| thread.id == thread_id)?;
    if thread.provider != "claudeAgent" {
        return None;
    }
    let (provider, instance_id, _, _) = crate::selected_model_runtime_context(s)?;
    if provider != "claudeAgent" {
        return None;
    }
    let native_key = (instance_id, provider);
    let discovery_reason = match s.model_native_commands.get(&native_key) {
        None => Some("Checking Claude's available commands..."),
        Some(commands) if !commands.iter().any(|command| command == "compact") => {
            Some("Compaction is unavailable for this Claude session.")
        }
        Some(_) => None,
    };
    let active_turn = s.working
        || matches!(
            thread.turn_status.as_str(),
            "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending" | "started"
        )
        || matches!(thread.session_status.as_str(), "running" | "connecting" | "waiting");
    let submitting = s.claude_compact_submitting_thread_id == thread_id;
    let disabled_reason = if thread.has_claude_cache_review {
        Some("Choose how to resume the held message above.")
    } else if active_turn {
        Some("Wait for Claude to finish before compacting.")
    } else if discovery_reason.is_some() {
        discovery_reason
    } else if thread.has_pending_approval || thread.has_pending_user_input {
        Some("Resolve the pending request before compacting.")
    } else {
        None
    };
    Some(ComposerCompactAction {
        thread_id: thread_id.to_string(),
        disabled_reason,
        submitting,
    })
}

pub(crate) fn composer_selected_context_window_value(s: &ShellState) -> Option<String> {
    let (provider, _, slug, descriptor) = crate::selected_model_runtime_context(s)?;
    if provider != "claudeAgent" {
        return None;
    }
    let options = crate::model_options::current_model_options(s);
    let explicit = crate::model_options::option_string(options, "autoCompactWindow")
        .or_else(|| crate::model_options::option_string(options, "contextWindow"))
        .map(str::to_string);
    crate::model_traits::context_window_trait_for_model(&provider, &slug, descriptor)
        .and_then(|trait_| {
            explicit
                .or(trait_.runtime_current.clone())
                .or_else(|| crate::model_traits::select_trait_default(&trait_))
        })
}

pub(crate) fn composer_has_context_meter(s: &ShellState) -> bool {
    composer_footer_uses_status_row(s) && composer_context_window_usage(s).is_some()
}

/// Shared close path for the context meter popover so click, hover-leave, poll and
/// Escape dismissal clear the same timing state (matching the upstream Popover).
pub(crate) fn close_context_meter_tooltip(s: &mut ShellState) {
    s.context_meter_tooltip_open = false;
    s.context_meter_hover_due_clock = 0.0;
    s.context_meter_opened_clock = 0.0;
    s.context_meter_opened_by_hover = false;
    s.context_meter_cache_refresh_due_clock = 0.0;
    s.context_meter_tooltip_hovered = false;
    s.context_meter_close_due_clock = 0.0;
}

pub(crate) fn composer_footer_controls_plan(s: &ShellState) -> ComposerFooterControlsPlan {
    composer_footer_plan_for_tier(s.composer_footer_tier, composer_has_context_meter(s))
}

pub(crate) fn composer_footer_inputs_key(s: &ShellState) -> String {
    let chip = composer_model_chip_summary(s);
    let bars = composer_effort_bars_summary(s);
    format!(
        "{}|{:?}|{}|{}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        s.surface,
        s.selected_thread,
        s.runtime_mode,
        chip.provider,
        chip.instance_id,
        chip.model_label,
        chip.account_name,
        chip.account_label,
        chip.status_label.unwrap_or_default(),
        chip.context_window_label.unwrap_or_default(),
        chip.shows_fast_badge,
        chip.shows_ultrafast_badge,
        bars.map(|summary| summary.labels.join(",")).unwrap_or_default(),
        crate::type_scale::ui_density_scale(s.appearance_density).to_bits(),
        s.settings_toggles.get("chats-effort-bars").copied().unwrap_or(true),
        s.settings_toggles.get("chats-effort-label").copied().unwrap_or(true),
        composer_has_context_meter(s),
    )
}


fn composer_runtime_mode_label(s: &ShellState) -> &'static str {
    match s.runtime_mode.as_str() {
        "full-access" => "Full access",
        "auto" => "Auto",
        _ => "Approval required",
    }
}

/// Intrinsic width of the home footer's leading cluster while it is still in
/// the footer: the 28px plus button, 4px cluster gap, and the full runtime
/// chip. Upstream measures that cluster's scrollWidth; the chip is otherwise
/// fixed-size, so measuring its text gives the same input without depending on
/// a previously unclipped layout.
pub(crate) fn composer_home_leading_intrinsic_width(s: &ShellState) -> f32 {
    let label_width = rune::text::measure(
        composer_runtime_mode_label(s),
        &[],
        type_::body(),
        None,
    )
    .0;
    28.0 + 4.0 + 54.0 + label_width
}

fn measure_text_width(text: &str, style: rune::TextStyle) -> f32 {
    rune::text::measure(text, &[], style, None).0
}

/// Unclipped width of the runtime/access control in the started-thread status row.
pub(crate) fn composer_status_runtime_intrinsic_width(s: &ShellState) -> f32 {
    // px-6 both sides + 12px shield + two 4px gaps + 10px chevron.
    42.0 + measure_text_width(composer_runtime_mode_label(s), type_::body())
}

/// Unclipped width of the model chip at the current footer tier. Rune has no
/// flex-wrap primitive, so the status row uses this intrinsic measurement to
/// decide when upstream would move the right-hand cluster to the next flex line.
pub(crate) fn composer_model_chip_intrinsic_width(s: &ShellState) -> f32 {
    let summary = composer_model_chip_summary(s);
    let footer_plan = composer_footer_controls_plan(s);
    let frozen_label = if s.picker_open {
        s.model_chip_frozen_label.as_ref()
    } else {
        None
    };
    let model_label = if s.model_explicit {
        frozen_label
            .map(|label| label.model_label.as_str())
            .unwrap_or(summary.model_label.as_str())
    } else {
        "Adaptive"
    };
    let status_label = if s.model_explicit {
        if let Some(label) = frozen_label {
            label.status_label.as_deref()
        } else {
            summary.status_label.as_deref()
        }
    } else {
        None
    };
    let mut context_window_label = if s.model_explicit {
        if let Some(label) = frozen_label {
            label.context_window_label.as_deref()
        } else {
            summary.context_window_label.as_deref()
        }
    } else {
        None
    };
    if !footer_plan.show_context_window_label {
        context_window_label = None;
    }
    let shows_ultrafast_badge = s.model_explicit
        && frozen_label
            .map(|label| label.shows_ultrafast_badge)
            .unwrap_or(summary.shows_ultrafast_badge);
    let shows_fast_badge = s.model_explicit
        && frozen_label
            .map(|label| label.shows_fast_badge)
            .unwrap_or(summary.shows_fast_badge);

    let mut parts = Vec::new();
    if s.model_explicit {
        if crate::provider_icons::named(&summary.provider).is_some() {
            parts.push(if summary.account_accent_color.is_some() { 16.0 } else { 14.0 });
        }
        if footer_plan.show_account_name {
            if let Some(account_name) = summary.account_name.as_deref() {
                parts.push(measure_text_width(account_name, type_::ui_sm()).min(96.0));
            }
        }
    } else {
        parts.push(14.0);
    }
    parts.push(measure_text_width(model_label, type_::ui_sm()));
    if shows_ultrafast_badge || shows_fast_badge {
        parts.push(14.0);
    }
    if let Some(status_label) = status_label {
        parts.push(measure_text_width(status_label, type_::ui_sm()));
    }
    if let Some(context_label) = context_window_label {
        parts.push(measure_text_width(context_label, type_::ui_sm()));
    }
    let content_width = parts.iter().sum::<f32>()
        + 6.0 * parts.len().saturating_sub(1) as f32;
    let has_bars = footer_plan.show_effort_bars && composer_effort_bars_summary(s).is_some();
    10.0 + if has_bars { 4.0 } else { 10.0 } + content_width
}

/// Unclipped width of the started-thread status row's right-hand cluster.
pub(crate) fn composer_status_right_intrinsic_width(s: &ShellState) -> f32 {
    let bars_width = if composer_footer_controls_plan(s).show_effort_bars {
        composer_effort_bars_summary(s)
            .map(|summary| (summary.values.len() as f32 * 6.0 - 8.0).max(0.0))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let meter_width = if composer_footer_uses_status_row(s)
        && composer_footer_controls_plan(s).show_context_meter
    {
        8.0 + 20.0
    } else {
        0.0
    };
    composer_model_chip_intrinsic_width(s) + bars_width + meter_width
}

/// CSS flex line breaking uses the item's hypothetical (unshrunk) width. The
/// status row has runtime controls, a zero-width flexible spacer, and the right
/// cluster, with upstream `gap-1` on both sides of that spacer.
pub(crate) fn composer_status_row_needs_wrap(s: &ShellState, client_width: f32) -> bool {
    composer_footer_uses_status_row(s)
        && composer_status_runtime_intrinsic_width(s)
            + 8.0
            + composer_status_right_intrinsic_width(s)
            > client_width + 1.0
}

fn composer_footer_transition_changes_layout(s: &ShellState, from_tier: usize, to_tier: usize) -> bool {
    let summary = composer_model_chip_summary(s);
    let has_meter = composer_has_context_meter(s);
    let has_account = summary.account_name.is_some();
    let has_context_or_bars = summary.context_window_label.is_some() || composer_effort_bars_summary(s).is_some();
    let uses_status_row = composer_footer_uses_status_row(s);
    [
        has_meter && from_tier < 1,
        has_account && from_tier < 2,
        has_context_or_bars && from_tier < 3,
        !uses_status_row && from_tier < 4,
    ] != [
        has_meter && to_tier < 1,
        has_account && to_tier < 2,
        has_context_or_bars && to_tier < 3,
        !uses_status_row && to_tier < 4,
    ]
}

fn reset_composer_footer_tier_measurements(s: &mut ShellState) {
    s.composer_footer_content_right = None;
    s.composer_footer_model_control_right = None;
    s.composer_footer_context_meter_right = None;
    s.composer_footer_leading_width = None;
    s.composer_footer_model_label_width = None;
    s.composer_footer_model_label_truncated = false;
}

fn composer_footer_measurements_complete(s: &ShellState) -> bool {
    if s.surface != "chat" {
        return false;
    }
    let uses_status_row = composer_footer_uses_status_row(s);
    let meter_ready = !uses_status_row
        || !composer_footer_controls_plan(s).show_context_meter
        || s.composer_footer_context_meter_right.is_some();
    let leading_ready = uses_status_row
        || composer_footer_controls_plan(s).relocate_leading_controls
        || s.composer_footer_leading_width.is_some();
    s.composer_footer_row_client_width.is_some()
        && s.composer_footer_row_right.is_some()
        && s.composer_footer_content_right.is_some()
        && s.composer_footer_model_label_width.is_some()
        && (!uses_status_row || s.composer_footer_model_control_right.is_some())
        && meter_ready
        && leading_ready
}

pub(crate) fn composer_footer_sync(s: &mut ShellState) -> bool {
    let rendered_tier_before = s.composer_footer_tier;
    let inputs_key = composer_footer_inputs_key(s);
    if inputs_key != s.composer_footer_inputs_key {
        let initializing = s.composer_footer_inputs_key.is_empty();
        s.composer_footer_inputs_key = inputs_key;
        s.composer_footer_tier = 0;
        s.composer_footer_demotion_widths = [None; COMPOSER_FOOTER_MAX_TIER];
        if !initializing {
            s.composer_footer_row_client_width = None;
            s.composer_footer_row_right = None;
            s.composer_footer_content_right = None;
            s.composer_footer_model_control_right = None;
            s.composer_footer_context_meter_right = None;
            s.composer_footer_leading_width = None;
            s.composer_footer_model_label_width = None;
            s.composer_footer_model_label_truncated = false;
            return rendered_tier_before != s.composer_footer_tier;
        }
    }
    if !composer_footer_measurements_complete(s) {
        return false;
    }
    let (Some(client_width), Some(row_right), Some(content_right)) = (
        s.composer_footer_row_client_width,
        s.composer_footer_row_right,
        s.composer_footer_content_right,
    ) else {
        return false;
    };
    let leading_clips = !composer_footer_uses_status_row(s)
        && !composer_footer_controls_plan(s).relocate_leading_controls
        && composer_footer_compact(s)
        && s.composer_footer_leading_width.is_some_and(|width| {
            composer_home_leading_intrinsic_width(s) > width + 1.0
        });
    let status_wrap = composer_status_row_needs_wrap(s, client_width);
    if status_wrap != s.composer_footer_status_wrap {
        s.composer_footer_status_wrap = status_wrap;
        // Measurements came from the opposite one-line/two-line arrangement and
        // are not valid for tier decisions. Re-measure the rearranged row first;
        // upstream's flex-wrap performs this line break before layout measurement.
        reset_composer_footer_tier_measurements(s);
        return true;
    }
    let is_overflowing = content_right > row_right + 1.0
        || leading_clips
        || composer_footer_model_label_needs_space(
            s.composer_footer_tier,
            s.composer_footer_model_label_width,
            s.composer_footer_model_label_truncated,
        );
    let (mut tier, mut widths) = resolve_next_composer_footer_tier(
        s.composer_footer_tier,
        client_width,
        is_overflowing,
        s.composer_footer_demotion_widths,
    );
    // Rune layout callbacks do not fire when a tier change removes no rendered
    // control. Upstream still re-measures after every tier render, so skip those
    // inert tiers immediately instead of stalling the degradation loop.
    while is_overflowing
        && tier < COMPOSER_FOOTER_MAX_TIER
        && !composer_footer_transition_changes_layout(s, tier.saturating_sub(1), tier)
    {
        widths[tier] = Some(client_width);
        tier += 1;
    }
    if s.composer_footer_demotion_widths != widths {
        s.composer_footer_demotion_widths = widths;
    }
    if s.composer_footer_tier != tier {
        s.composer_footer_tier = tier;
        // Tier changes alter which fixed controls participate in the footer and
        // how much width the ellipsizing model label receives. Upstream performs
        // another post-render measurement before demoting again; drop dependent
        // measurements so Rune cannot cascade through tiers using stale rects.
        reset_composer_footer_tier_measurements(s);
    }
    rendered_tier_before != s.composer_footer_tier
}

fn composer_model_label_text(s: &ShellState) -> String {
    if !s.model_explicit {
        return "Adaptive".to_string();
    }
    let frozen_label = if s.picker_open {
        s.model_chip_frozen_label.as_ref()
    } else {
        None
    };
    frozen_label
        .map(|label| label.model_label.clone())
        .unwrap_or_else(|| composer_model_chip_summary(s).model_label)
}

fn composer_model_label_key(s: &ShellState) -> String {
    format!("model-label-{}", composer_model_label_text(s))
}

fn clear_composer_footer_row(s: &mut ShellState) {
    let changed = s.composer_footer_row_client_width.take().is_some()
        | s.composer_footer_row_right.take().is_some();
    if changed {
        s.composer_footer_sync_pending = true;
    }
}

fn clear_composer_footer_content_right(s: &mut ShellState) {
    if s.composer_footer_content_right.take().is_some() {
        s.composer_footer_sync_pending = true;
    }
}

fn clear_composer_footer_model_control_right(s: &mut ShellState) {
    if s.composer_footer_model_control_right.take().is_some() {
        s.composer_footer_sync_pending = true;
    }
    refresh_status_row_content_right(s);
}

fn clear_composer_footer_context_meter_right(s: &mut ShellState) {
    if s.composer_footer_context_meter_right.take().is_some() {
        s.composer_footer_sync_pending = true;
    }
    refresh_status_row_content_right(s);
}

fn clear_composer_footer_leading_width(s: &mut ShellState) {
    if s.composer_footer_leading_width.take().is_some() {
        s.composer_footer_sync_pending = true;
    }
}

fn note_composer_footer_leading_width(s: &mut ShellState, rect: [f32; 4]) {
    let width = rect[2];
    let changed = s
        .composer_footer_leading_width
        .map_or(true, |old| (old - width).abs() > 0.05);
    if changed {
        s.composer_footer_leading_width = Some(width);
        s.composer_footer_sync_pending = true;
    }
}

/// The upstream compact breakpoint observes the composer form, not the footer
/// row. Keeping the raw width live-only is safe while the derived compactness
/// is unchanged; when compactness flips the view must commit because the
/// leading cluster gains or loses its clipped rendering.
fn note_composer_footer_form_width(s: &mut ShellState, rect: [f32; 4], tx: &mut rune::Tx) {
    let width = rect[2];
    let before = composer_footer_compact(s);
    let changed = s
        .composer_footer_form_width
        .map_or(true, |old| (old - width).abs() > 0.05);
    if changed {
        s.composer_footer_form_width = Some(width);
    }
    let after = composer_footer_compact(s);
    if before != after {
        s.composer_footer_leading_width = None;
        s.composer_footer_sync_pending = true;
    } else {
        tx.live_only();
    }
}

fn clear_composer_footer_model_label_width(s: &mut ShellState) {
    let changed = s.composer_footer_model_label_width.take().is_some()
        | std::mem::take(&mut s.composer_footer_model_label_truncated);
    if changed {
        s.composer_footer_sync_pending = true;
    }
}

fn wake_composer_footer_sync(s: &ShellState, tx: &mut rune::Tx) {
    if s.composer_footer_sync_pending {
        tx.wake_after(std::time::Duration::ZERO);
    }
}

fn queue_composer_footer_layout_reads(s: &ShellState, tx: &mut rune::Tx) {
    if s.surface != "chat" {
        return;
    }
    if composer_footer_uses_status_row(s) {
        tx.read_layout("composer-strip", |s: &mut ShellState, rect, tx| {
            if let Some(rect) = rect {
                note_composer_footer_row(s, rect, 10.0);
            } else {
                clear_composer_footer_row(s);
            }
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
        tx.read_layout("composer-model-control", |s: &mut ShellState, rect, tx| {
            if let Some(rect) = rect {
                note_composer_footer_model_control_right(s, rect);
            } else {
                clear_composer_footer_model_control_right(s);
            }
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
        tx.read_layout("context-meter", |s: &mut ShellState, rect, tx| {
            if let Some(rect) = rect {
                note_composer_footer_context_meter_right(s, rect);
            } else {
                clear_composer_footer_context_meter_right(s);
            }
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
    } else {
        let padding = 12.0 * crate::type_scale::ui_density_scale(s.appearance_density);
        tx.read_layout("composer-footer", move |s: &mut ShellState, rect, tx| {
            if let Some(rect) = rect {
                note_composer_footer_row(s, rect, padding);
            } else {
                clear_composer_footer_row(s);
            }
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
        tx.read_layout("send-button", |s: &mut ShellState, rect, tx| {
            if let Some(rect) = rect {
                note_composer_footer_content_right(s, rect);
            } else {
                clear_composer_footer_content_right(s);
            }
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
        tx.read_layout("composer-footer-leading", |s: &mut ShellState, rect, tx| {
            if let Some(rect) = rect {
                note_composer_footer_leading_width(s, rect);
            } else {
                clear_composer_footer_leading_width(s);
            }
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
    }
    let label_key = composer_model_label_key(s);
    tx.read_layout(label_key, |s: &mut ShellState, rect, tx| {
        if let Some(rect) = rect {
            note_composer_footer_model_label_width(s, rect);
        } else {
            clear_composer_footer_model_label_width(s);
        }
        wake_composer_footer_sync(s, tx);
        tx.live_only();
    });
}

/// Runs the post-layout measurement pass at the next frame, matching the upstream
/// layout effect that measures once the whole footer render is complete. Reads are
/// queued while measurements are dirty or incomplete because Rune layout observers
/// do not necessarily refire when a keyed footer is remounted with identical
/// geometry; their mutations land before the next poll, so synchronization never
/// mixes partial rects from two renders.
pub(crate) fn composer_footer_poll(
    s: &mut ShellState,
    clock: f64,
    tx: &mut rune::Tx,
) -> bool {
    let mut changed = false;
    let show_stop = s.working;
    if s.composer_show_stop_prev && !show_stop {
        s.composer_resume_guard_until_clock = clock + COMPOSER_RESUME_CLICK_GUARD_SECONDS;
        changed = true;
    }
    s.composer_show_stop_prev = show_stop;
    if composer_footer_inputs_key(s) != s.composer_footer_inputs_key {
        let synced = composer_footer_sync(s);
        if synced {
            tx.wake_after(std::time::Duration::ZERO);
        }
        return changed || synced;
    }
    let reads_needed = s.surface == "chat" && !composer_footer_measurements_complete(s);
    if reads_needed {
        queue_composer_footer_layout_reads(s, tx);
    }
    if !s.composer_footer_sync_pending {
        return changed;
    }
    s.composer_footer_sync_pending = false;
    let synced = composer_footer_sync(s);
    if synced {
        // The next measurement pass must observe the newly rendered tier. A
        // tier commit does not by itself arm another poll when all layout
        // observers are live-only, so explicitly wake once; measurement reads
        // chain any further wakes they need.
        tx.wake_after(std::time::Duration::ZERO);
    }
    changed || synced
}

pub(crate) fn note_composer_footer_row(s: &mut ShellState, rect: [f32; 4], horizontal_padding: f32) {
    let client_width = (rect[2] - horizontal_padding * 2.0).max(0.0);
    let row_right = rect[0] + rect[2] - horizontal_padding;
    let changed = s
        .composer_footer_row_client_width
        .map_or(true, |old| (old - client_width).abs() > 0.05)
        || s.composer_footer_row_right.map_or(true, |old| (old - row_right).abs() > 0.05);
    if changed {
        s.composer_footer_row_client_width = Some(client_width);
        s.composer_footer_row_right = Some(row_right);
        s.composer_footer_sync_pending = true;
    }
}

fn set_composer_footer_content_right(s: &mut ShellState, content_right: f32) -> bool {
    let changed = s
        .composer_footer_content_right
        .map_or(true, |old| (old - content_right).abs() > 0.05);
    if changed {
        s.composer_footer_content_right = Some(content_right);
    }
    changed
}

pub(crate) fn note_composer_footer_content_right(s: &mut ShellState, rect: [f32; 4]) {
    if set_composer_footer_content_right(s, rect[0] + rect[2]) {
        s.composer_footer_sync_pending = true;
    }
}

fn refresh_status_row_content_right(s: &mut ShellState) {
    if !composer_footer_uses_status_row(s) {
        return;
    }
    let mut content_right = s.composer_footer_model_control_right;
    if composer_footer_controls_plan(s).show_context_meter {
        content_right = match (content_right, s.composer_footer_context_meter_right) {
            (Some(control), Some(meter)) => Some(control.max(meter)),
            (None, meter) => meter,
            (control, None) => control,
        };
    }
    if let Some(content_right) = content_right {
        if set_composer_footer_content_right(s, content_right) {
            s.composer_footer_sync_pending = true;
        }
    }
}

fn note_composer_footer_model_control_right(s: &mut ShellState, rect: [f32; 4]) {
    let right = rect[0] + rect[2];
    let changed = s
        .composer_footer_model_control_right
        .map_or(true, |old| (old - right).abs() > 0.05);
    if changed {
        s.composer_footer_model_control_right = Some(right);
    }
    refresh_status_row_content_right(s);
}

fn note_composer_footer_context_meter_right(s: &mut ShellState, rect: [f32; 4]) {
    let right = rect[0] + rect[2];
    let changed = s
        .composer_footer_context_meter_right
        .map_or(true, |old| (old - right).abs() > 0.05);
    if changed {
        s.composer_footer_context_meter_right = Some(right);
    }
    refresh_status_row_content_right(s);
}

fn note_composer_footer_model_label_width(s: &mut ShellState, rect: [f32; 4]) {
    let width = rect[2];
    let full_width = rune::text::measure(
        &composer_model_label_text(s),
        &[],
        type_::ui_sm(),
        None,
    )
    .0;
    let truncated = width + 1.0 < full_width;
    let changed = s
        .composer_footer_model_label_width
        .map_or(true, |old| (old - width).abs() > 0.05)
        || s.composer_footer_model_label_truncated != truncated;
    if changed {
        s.composer_footer_model_label_width = Some(width);
        s.composer_footer_model_label_truncated = truncated;
        s.composer_footer_sync_pending = true;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerModelChipSummary {
    pub(crate) provider: String,
    pub(crate) instance_id: String,
    pub(crate) model_label: String,
    pub(crate) account_name: Option<String>,
    pub(crate) account_label: Option<String>,
    pub(crate) account_accent_color: Option<String>,
    pub(crate) status_label: Option<String>,
    pub(crate) context_window_label: Option<String>,
    pub(crate) shows_fast_badge: bool,
    pub(crate) shows_ultrafast_badge: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerEffortBarsSummary {
    pub(crate) values: Vec<String>,
    pub(crate) labels: Vec<String>,
    pub(crate) active_index: usize,
}

pub(crate) fn composer_effort_bars_summary(s: &ShellState) -> Option<ComposerEffortBarsSummary> {
    if !s
        .settings_toggles
        .get("chats-effort-bars")
        .copied()
        .unwrap_or(true)
    {
        return None;
    }
    let (levels, active_index) = crate::picker::ordered_effort_ladder(s)?;
    Some(ComposerEffortBarsSummary {
        values: levels.iter().map(|level| level.value.clone()).collect(),
        labels: levels.iter().map(|level| level.label.clone()).collect(),
        active_index,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerEffortLadderRow {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) index: usize,
    pub(crate) active: bool,
    pub(crate) highlighted: bool,
}

/// Tooltip rows are highest-effort first, matching wheel-up raising effort.
pub(crate) fn composer_effort_ladder_rows(s: &ShellState) -> Option<Vec<ComposerEffortLadderRow>> {
    let summary = composer_effort_bars_summary(s)?;
    let preview = s.effort_bars_preview_index;
    let mut rows = summary
        .values
        .iter()
        .zip(summary.labels.iter())
        .enumerate()
        .map(|(index, (value, label))| ComposerEffortLadderRow {
            value: value.clone(),
            label: label.clone(),
            index,
            active: index == summary.active_index,
            highlighted: preview == Some(index),
        })
        .collect::<Vec<_>>();
    rows.reverse();
    Some(rows)
}

fn normalize_provider_accent_color(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.len() == 7
        && trimmed.starts_with('#')
        && trimmed[1..].chars().all(|ch| ch.is_ascii_hexdigit())
    {
        Some(trimmed.to_lowercase())
    } else {
        None
    }
}

pub(crate) fn composer_model_chip_summary(s: &ShellState) -> ComposerModelChipSummary {
    let fallback_label = display_name(&s.model_name);
    let Some((provider, instance_id, slug, descriptor)) = crate::selected_model_runtime_context(s) else {
        return ComposerModelChipSummary {
            provider: String::new(),
            instance_id: String::new(),
            model_label: fallback_label,
            account_name: None,
            account_label: None,
            account_accent_color: None,
            status_label: None,
            context_window_label: None,
            shows_fast_badge: false,
            shows_ultrafast_badge: false,
        };
    };

    let account = crate::picker::account_tabs(s)
        .into_iter()
        .find(|tab| tab.instance_id == instance_id);
    let account_name = account
        .as_ref()
        .filter(|tab| tab.dotted && !tab.name.is_empty())
        .map(|tab| tab.name.clone());
    let account_label = account
        .as_ref()
        .filter(|tab| !tab.name.is_empty())
        .map(|tab| tab.label.clone());
    let account_accent_color = account
        .as_ref()
        .and_then(|tab| normalize_provider_accent_color(&tab.accent_color));

    let levels = crate::model_traits::effort_levels_for_model(&provider, &slug, descriptor);
    let status_label = if crate::picker::ultrathink_prompt_controlled(s) {
        Some("Ultrathink".to_string())
    } else if !levels.is_empty() {
        let runtime_effort = descriptor.and_then(crate::model_traits::descriptor_current_effort);
        let mut selected_effort = crate::model_options::current_effort(s).or(runtime_effort);
        if selected_effort.as_deref().is_some_and(|value| {
            levels.iter().any(|level| {
                level.value == value
                    && level.control == crate::model_metadata::StaticEffortControl::PromptPrefix
            })
        }) {
            selected_effort = None;
        }
        if let Some(selected) = selected_effort {
            levels
                .iter()
                .find(|level| level.value == selected)
                .map(|level| level.label.clone())
                .or(Some(selected))
        } else {
            let index = crate::model_traits::selected_effort_index(&levels, None);
            levels.get(index).map(|level| level.label.clone())
        }
    } else {
        crate::model_options::current_thinking_enabled(s)
            .map(|enabled| if enabled { "Thinking On".to_string() } else { "Thinking Off".to_string() })
    };

    let effort_label_enabled = s
        .settings_toggles
        .get("chats-effort-label")
        .copied()
        .unwrap_or(true);
    let status_label = if composer_effort_bars_summary(s).is_some() && !effort_label_enabled {
        None
    } else {
        status_label
    };

    let shows_ultrafast_badge = crate::model_options::current_ultrafast_supported(s)
        && crate::model_options::current_ultrafast_enabled(s);
    let shows_fast_badge = !shows_ultrafast_badge
        && crate::model_options::effective_fast_mode_enabled(s)
        && crate::model_traits::supports_fast_control(&provider, &slug, descriptor);

    let context_window_label = if provider == "claudeAgent" {
        let selected_context = composer_selected_context_window_value(s);
        crate::context_window::composer_label(
            &provider,
            &slug,
            composer_context_window_runtime(s),
            selected_context.as_deref(),
        )
    } else {
        None
    };

    ComposerModelChipSummary {
        model_label: composer_model_display_name(&provider, &fallback_label),
        provider,
        instance_id,
        account_name,
        account_label,
        account_accent_color,
        status_label,
        context_window_label,
        shows_fast_badge,
        shows_ultrafast_badge,
    }
}

/// Upstream `ComposerModelMenuTrigger`'s hidden trigger title: the qualified
/// account label (when the provider has sibling accounts) and the context
/// window label once narrow-footer degradation hides it, joined with " · ".
/// Rune prunes visually hidden text from its accessibility tree, so the chip
/// carries this as its accessible description instead of sr-only spans.
pub(crate) fn composer_model_chip_title(
    summary: &ComposerModelChipSummary,
    footer_plan: ComposerFooterControlsPlan,
) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(account_label) = summary
        .account_label
        .as_deref()
        .filter(|label| !label.is_empty())
    {
        parts.push(account_label);
    }
    if !footer_plan.show_context_window_label {
        if let Some(context_label) = summary
            .context_window_label
            .as_deref()
            .filter(|label| !label.is_empty())
        {
            parts.push(context_label);
        }
    }
    parts.join(" · ")
}

const CAPSULE_H: f32 = 28.0;


/// Extract an active `@query` mention at the end of the composer text.
/// Returns `(byte_start_of_at, query_without_at)` if `@` starts the buffer
/// or follows whitespace and has no spaces after it.
pub fn active_mention_query(input: &str) -> Option<(usize, &str)> {
    let at = input.rfind('@')?;
    if at > 0 {
        let prev = input[..at].chars().next_back()?;
        if !prev.is_whitespace() {
            return None;
        }
    }
    let query = &input[at + 1..];
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    Some((at, query))
}

/// Replace the active `@query` starting at `at_byte` with `@{insert} `.
pub fn apply_mention_completion(input: &str, at_byte: usize, insert: &str) -> String {
    let prefix = input.get(..at_byte).unwrap_or("");
    format!("{prefix}@{insert} ")
}

/// Collect up to 6 `@` mention candidates from the active project directory and known projects.
pub fn mention_candidates(s: &ShellState, query: &str) -> Vec<(String, String)> {
    let q = query.to_ascii_lowercase();
    let mut out: Vec<(String, String)> = Vec::new();
    let root = s
        .projects
        .first()
        .map(|p| std::path::PathBuf::from(&p.root))
        .filter(|p| p.is_dir());

    if let Some(root_dir) = root {
        let mut stack = vec![(root_dir.clone(), 0usize)];
        let mut scanned = 0usize;
        while let Some((dir, depth)) = stack.pop() {
            if depth > 3 || scanned > 200 || out.len() >= 6 {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                if out.len() >= 6 || scanned > 200 {
                    break;
                }
                scanned += 1;
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name == "target" || name == "node_modules" {
                    continue;
                }
                let path = entry.path();
                let rel = path
                    .strip_prefix(&root_dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_string();
                if path.is_dir() {
                    if depth < 3 {
                        stack.push((path, depth + 1));
                    }
                } else if q.is_empty() || rel.to_ascii_lowercase().contains(&q) {
                    out.push((rel.clone(), rel));
                }
            }
        }
    }
    for p in &s.projects {
        if out.len() >= 6 {
            break;
        }
        if q.is_empty() || p.name.to_ascii_lowercase().contains(&q) {
            if !out.iter().any(|(_, v)| v == &p.name) {
                out.push((format!("project: {}", p.name), p.name.clone()));
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerMenuKind {
    Slash,
    Mention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerMenuNudge {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerMenuItemKind {
    SlashCommand,
    ProviderNativeCommand,
    Skill,
    Mention,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerMenuItem {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) insert: String,
    pub(crate) kind: ComposerMenuItemKind,
    pub(crate) trailing: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerMenuSnapshot {
    pub(crate) kind: ComposerMenuKind,
    pub(crate) at_byte: usize,
    pub(crate) items: Vec<ComposerMenuItem>,
}

const SLASH_COMMANDS: &[(&str, &str, &str)] = &[
    ("Fork", "Fork this thread into local or a new worktree", "/fork"),
    ("Sidechat", "Open a guarded Side from this thread", "/side"),
    ("Export", "Download this thread as a ZIP archive (thread.json + transcript.md)", "/export"),
    ("Goal", "Set, edit, pause, resume, or clear this thread's persistent goal", "/goal"),
    ("Rename", "Regenerate this thread title, or set an exact title", "/rename"),
    ("Debug Mode", "Switch this thread into evidence-first debug mode", "/debug"),
    ("Default Mode", "Switch this thread back to normal chat mode", "/default"),
    ("Feedback Synara", "Send feedback to the Synara team", "/feedback"),
    ("Automation", "Create a scheduled automation from this prompt", "/automation"),
];

fn trailing_composer_token(prompt: &str) -> &str {
    let token_start = prompt
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(0);
    &prompt[token_start..]
}

/// Upstream composer `skill` trigger: the token at the cursor starts with `$`.
pub(crate) fn active_skill_query(prompt: &str) -> Option<&str> {
    trailing_composer_token(prompt).strip_prefix('$')
}

fn active_slash_command_query(prompt: &str) -> Option<&str> {
    let token = trailing_composer_token(prompt);
    let query = token.strip_prefix('/')?;
    // Upstream treats a slash-containing query as plain text, and `/model` as
    // the separate slash-model trigger rather than slash-command.
    if query.contains('/') || query.eq_ignore_ascii_case("model") {
        return None;
    }
    Some(query)
}

/// Mirrors the raw composer trigger kinds that enable provider skill discovery
/// upstream: `slash-command` and `skill`.
pub(crate) fn composer_skill_discovery_triggered(prompt: &str) -> bool {
    active_slash_command_query(prompt).is_some() || active_skill_query(prompt).is_some()
}

fn slash_menu_query(prompt: &str) -> Option<&str> {
    let trimmed = prompt.trim_start();
    if !trimmed.starts_with('/') || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    let query = &trimmed[1..];
    if query.contains('/') {
        return None;
    }
    Some(query)
}

pub(crate) fn slash_menu_items(prompt: &str) -> Vec<ComposerMenuItem> {
    let Some(raw_query) = slash_menu_query(prompt) else {
        return Vec::new();
    };
    let query = raw_query.to_lowercase();
    SLASH_COMMANDS
        .iter()
        .copied()
        .filter(|(label, _, command)| {
            query.is_empty()
                || label.to_lowercase().contains(&query)
                || command.to_lowercase().contains(&query)
        })
        .map(|(label, description, command)| ComposerMenuItem {
            id: format!("slash:{}", command.trim_start_matches('/')),
            label: label.to_string(),
            description: description.to_string(),
            insert: command.to_string(),
            kind: ComposerMenuItemKind::SlashCommand,
            trailing: command.to_string(),
        })
        .collect()
}

fn normalize_composer_slash_command_name(value: &str) -> String {
    value.trim().trim_start_matches('/').to_lowercase()
}

fn builtin_slash_command_names() -> std::collections::BTreeSet<&'static str> {
    SLASH_COMMANDS
        .iter()
        .map(|(_, _, command)| command.trim_start_matches('/'))
        .collect()
}

fn claude_native_command_aliases(command: &str) -> &'static [&'static str] {
    match command {
        "clear" => &["reset", "new"],
        "config" => &["settings"],
        "desktop" => &["app"],
        "exit" => &["quit"],
        "feedback" => &["bug"],
        "mobile" => &["ios", "android"],
        "permissions" => &["allowed-tools"],
        "remote-control" => &["rc"],
        "resume" => &["continue"],
        _ => &[],
    }
}

fn provider_native_search_terms(provider: &str, command: &str) -> Vec<String> {
    let normalized = normalize_composer_slash_command_name(command);
    let mut terms = vec![normalized.clone()];
    if provider == "claudeAgent" && !normalized.is_empty() {
        terms.extend(
            claude_native_command_aliases(&normalized)
                .iter()
                .map(|alias| alias.to_string()),
        );
    }
    terms
}

fn should_hide_provider_native_command(
    provider: &str,
    command: &str,
    available_app_commands: &std::collections::BTreeSet<&'static str>,
) -> bool {
    let normalized = normalize_composer_slash_command_name(command);
    let app_command_is_available = available_app_commands
        .iter()
        .any(|known| *known == normalized.as_str());
    normalized == "automation"
        || normalized == "computer-use"
        || normalized == "debug"
        || normalized == "default"
        || (normalized == "design" && app_command_is_available)
        || (normalized == "export" && app_command_is_available)
        || (normalized == "feedback" && app_command_is_available)
        || (normalized == "fork" && app_command_is_available)
        || (normalized == "goal" && app_command_is_available)
        || (normalized == "rename" && app_command_is_available)
        || ((provider == "codex" || provider == "opencode") && normalized == "review")
}

fn normalize_provider_discovery_text(value: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for ch in value.to_lowercase().chars() {
        if ch.is_whitespace() || matches!(ch, ':' | '/' | '_' | '-') {
            separator = true;
            continue;
        }
        if separator && !out.is_empty() {
            out.push(' ');
        }
        separator = false;
        out.push(ch);
    }
    out
}

fn compact_normalized_text(value: &str) -> String {
    value.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn score_subsequence_match(value: &str, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let value_chars: Vec<char> = value.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let mut query_index = 0usize;
    let mut first_match: Option<usize> = None;
    let mut previous_match: Option<usize> = None;
    let mut gap_penalty = 0usize;
    for (value_index, ch) in value_chars.iter().enumerate() {
        if *ch != query_chars[query_index] {
            continue;
        }
        if first_match.is_none() {
            first_match = Some(value_index);
        }
        if let Some(previous) = previous_match {
            gap_penalty += value_index.saturating_sub(previous + 1);
        }
        previous_match = Some(value_index);
        query_index += 1;
        if query_index == query_chars.len() {
            let length_penalty = value_chars.len().saturating_sub(query_chars.len()).min(64);
            return Some(first_match.unwrap_or(0) * 2 + gap_penalty * 4 + length_penalty);
        }
    }
    None
}

fn score_token_coverage(value: &str, query: &str) -> Option<usize> {
    let tokens: Vec<&str> = query.split(' ').filter(|token| !token.is_empty()).collect();
    if tokens.len() <= 1 {
        return None;
    }
    let value_chars: Vec<char> = value.chars().collect();
    let mut offset = 0usize;
    let mut total_distance = 0usize;
    for token in tokens {
        let token_chars: Vec<char> = token.chars().collect();
        if token_chars.is_empty() || token_chars.len() > value_chars.len().saturating_sub(offset) {
            return None;
        }
        let available = value_chars.len().saturating_sub(token_chars.len());
        let mut found = None;
        for start in offset..=available {
            let end = start + token_chars.len();
            if value_chars[start..end] == token_chars[..] {
                found = Some(start);
                break;
            }
        }
        let index = found?;
        total_distance += index - offset;
        offset = index + token_chars.len();
    }
    Some(total_distance)
}

fn score_normalized_discovery_text(value: &str, query: &str, allow_fuzzy: bool) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    if value.is_empty() {
        return None;
    }
    let compact_value = compact_normalized_text(value);
    let compact_query = compact_normalized_text(query);
    if value == query || compact_value == compact_query {
        return Some(0);
    }
    if value.starts_with(query) || compact_value.starts_with(compact_query.as_str()) {
        return Some(10);
    }
    let word_prefix = value
        .split(' ')
        .filter(|word| !word.is_empty())
        .position(|word| word.starts_with(query));
    if let Some(index) = word_prefix {
        return Some(20 + index);
    }
    let boundary_needle = format!(" {query}");
    if let Some(index) = value.find(&boundary_needle) {
        return Some(30 + value[..index].chars().count());
    }
    if let Some(index) = value.find(query) {
        return Some(40 + value[..index].chars().count());
    }
    if let Some(distance) = score_token_coverage(value, query) {
        return Some(80 + distance);
    }
    if !allow_fuzzy {
        return None;
    }
    if let Some(subsequence) = score_subsequence_match(&compact_value, &compact_query) {
        return Some(120 + subsequence);
    }
    None
}

fn humanize_provider_command_name(command: &str) -> String {
    command
        .split(|ch| ch == '-' || ch == '_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn provider_command_menu_title(command: &str) -> String {
    match normalize_composer_slash_command_name(command).as_str() {
        "clear" => "Clear".to_string(),
        "compact" => "Compact Context".to_string(),
        "model" => "Model".to_string(),
        "fast" => "Fast Mode".to_string(),
        "plan" => "Plan Mode".to_string(),
        "debug" => "Debug Mode".to_string(),
        "default" => "Default Mode".to_string(),
        "review" => "Code Review".to_string(),
        "fork" => "Fork".to_string(),
        "side" => "Sidechat".to_string(),
        "status" => "Status".to_string(),
        "subagents" => "Subagents".to_string(),
        "feedback" => "Feedback Synara".to_string(),
        _ => humanize_provider_command_name(command),
    }
}

pub(crate) fn provider_slash_menu_items(
    provider: &str,
    command_names: &[String],
    query: &str,
) -> Vec<ComposerMenuItem> {
    let available_app_commands = builtin_slash_command_names();
    let normalized_query = normalize_provider_discovery_text(query);
    let mut ranked = command_names
        .iter()
        .enumerate()
        .filter_map(|(index, raw)| {
            let name = raw.trim();
            let normalized = normalize_composer_slash_command_name(name);
            if normalized.is_empty()
                || should_hide_provider_native_command(
                    provider,
                    &normalized,
                    &available_app_commands,
                )
            {
                return None;
            }
            let score = if normalized_query.is_empty() {
                0
            } else {
                provider_native_search_terms(provider, &normalized)
                    .iter()
                    .filter_map(|term| {
                        score_normalized_discovery_text(
                            &normalize_provider_discovery_text(term),
                            &normalized_query,
                            true,
                        )
                    })
                    .min()?
            };
            Some((score, index, name))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    ranked
        .into_iter()
        .map(|(_, _, name)| ComposerMenuItem {
            id: format!("provider-command:{provider}:{name}"),
            label: provider_command_menu_title(name),
            description: format!("Run {provider} native command"),
            insert: format!("/{name}"),
            kind: ComposerMenuItemKind::ProviderNativeCommand,
            trailing: format!("/{name}"),
        })
        .collect()
}

fn score_provider_discovery_fields(normalized_query: &str, fields: &[(&str, usize)]) -> Option<usize> {
    if normalized_query.is_empty() {
        return Some(0);
    }
    let mut best: Option<usize> = None;
    for (value, weight) in fields {
        let normalized_value = normalize_provider_discovery_text(value);
        let Some(field_score) = score_normalized_discovery_text(
            &normalized_value,
            normalized_query,
            *weight == 0,
        ) else {
            continue;
        };
        let weighted_score = weight + field_score;
        if best.is_none_or(|current| weighted_score < current) {
            best = Some(weighted_score);
        }
    }
    best
}

pub(crate) fn skill_mention_prefix(provider: &str) -> &'static str {
    if provider == "pi" { "/skill:" } else { "/" }
}

pub(crate) fn format_skill_scope(scope: Option<&str>) -> String {
    let normalized = scope.unwrap_or("").trim();
    if normalized.is_empty() {
        return "Personal".to_string();
    }
    let mut chars = normalized.chars();
    let Some(first) = chars.next() else {
        return "Personal".to_string();
    };
    let mut out = String::new();
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
}

pub(crate) fn provider_skill_slash_menu_items(
    provider: &str,
    skills: &[crate::state::ProviderSkillOption],
    query: &str,
) -> Vec<ComposerMenuItem> {
    let normalized_query = normalize_provider_discovery_text(query);
    let mut ranked = skills
        .iter()
        .enumerate()
        .filter_map(|(index, skill)| {
            if skill.name.trim().is_empty() || skill.path.trim().is_empty() {
                return None;
            }
            let fields = [
                (skill.name.as_str(), 0usize),
                (skill.display_name.as_deref().unwrap_or(""), 0),
                (skill.short_description.as_deref().unwrap_or(""), 200),
                (skill.description.as_deref().unwrap_or(""), 200),
                (skill.path.as_str(), 400),
            ];
            let score = score_provider_discovery_fields(&normalized_query, &fields)?;
            Some((score, index, skill))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    ranked
        .into_iter()
        .map(|(_, _, skill)| ComposerMenuItem {
            id: format!("skill:{}", skill.path),
            label: skill
                .display_name
                .clone()
                .unwrap_or_else(|| skill.name.clone()),
            description: skill
                .short_description
                .clone()
                .or_else(|| skill.description.clone())
                .unwrap_or_else(|| skill.path.clone()),
            insert: format!("{}{}", skill_mention_prefix(provider), skill.name),
            kind: ComposerMenuItemKind::Skill,
            trailing: format_skill_scope(skill.scope.as_deref()),
        })
        .collect()
}

fn provider_skill_slash_menu_items_for_state(s: &ShellState, query: &str) -> Vec<ComposerMenuItem> {
    let Some((provider, instance_id, _, _)) = crate::selected_model_runtime_context(s) else {
        return Vec::new();
    };
    let key = (
        instance_id,
        provider.clone(),
        crate::bridge::provider_skill_discovery_cwd(s).unwrap_or_default(),
        crate::bridge::provider_skill_agent_dir(s, &provider).unwrap_or_default(),
    );
    let Some(skills) = s.model_skills.get(&key) else {
        return Vec::new();
    };
    provider_skill_slash_menu_items(&provider, skills, query)
}

fn provider_slash_menu_items_for_state(s: &ShellState, query: &str) -> Vec<ComposerMenuItem> {
    let Some((provider, instance_id, _, _)) = crate::selected_model_runtime_context(s) else {
        return Vec::new();
    };
    let Some(command_names) = s
        .model_native_commands
        .get(&(instance_id, provider.clone()))
    else {
        return Vec::new();
    };
    provider_slash_menu_items(&provider, command_names, query)
}

pub(crate) fn mention_menu(s: &ShellState) -> Option<ComposerMenuSnapshot> {
    let (at_byte, query) = active_mention_query(&s.prompt.text)?;
    let items = mention_candidates(s, query);
    if items.is_empty() {
        return None;
    }
    Some(ComposerMenuSnapshot {
        kind: ComposerMenuKind::Mention,
        at_byte,
        items: items
            .into_iter()
            .map(|(label, insert)| ComposerMenuItem {
                id: format!("mention:{insert}"),
                label,
                description: String::new(),
                insert,
                kind: ComposerMenuItemKind::Mention,
                trailing: String::new(),
            })
            .collect(),
    })
}

struct ComposerSlashMenuSections {
    built_in: Vec<ComposerMenuItem>,
    provider: Vec<ComposerMenuItem>,
    skills: Vec<ComposerMenuItem>,
}

impl ComposerSlashMenuSections {
    fn items(&self) -> Vec<ComposerMenuItem> {
        self.built_in
            .iter()
            .chain(self.provider.iter())
            .chain(self.skills.iter())
            .cloned()
            .collect()
    }
}

fn composer_slash_menu_sections(s: &ShellState) -> Option<ComposerSlashMenuSections> {
    let query = slash_menu_query(&s.prompt.text)?;
    let built_in = slash_menu_items(&s.prompt.text);
    let provider = provider_slash_menu_items_for_state(s, query);
    let skills = provider_skill_slash_menu_items_for_state(s, query);
    if built_in.is_empty() && provider.is_empty() && skills.is_empty() {
        return None;
    }
    Some(ComposerSlashMenuSections {
        built_in,
        provider,
        skills,
    })
}

pub(crate) fn slash_menu(s: &ShellState) -> Option<ComposerMenuSnapshot> {
    let sections = composer_slash_menu_sections(s)?;
    Some(ComposerMenuSnapshot {
        kind: ComposerMenuKind::Slash,
        at_byte: 0,
        items: sections.items(),
    })
}

pub(crate) fn active_composer_menu(s: &ShellState) -> Option<ComposerMenuSnapshot> {
    slash_menu(s).or_else(|| mention_menu(s))
}

pub(crate) fn resolve_composer_highlight_index(
    highlighted_item_id: Option<&str>,
    items: &[ComposerMenuItem],
) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    if let Some(id) = highlighted_item_id {
        if let Some(index) = items.iter().position(|item| item.id == id) {
            return Some(index);
        }
    }
    Some(0)
}

pub(crate) fn nudge_composer_menu_highlight(
    highlighted_item_id: Option<&str>,
    items: &[ComposerMenuItem],
    nudge: ComposerMenuNudge,
) -> Option<String> {
    let current = resolve_composer_highlight_index(highlighted_item_id, items)?;
    let len = items.len();
    let next = match nudge {
        ComposerMenuNudge::Down => (current + 1) % len,
        ComposerMenuNudge::Up => (current + len - 1) % len,
    };
    items.get(next).map(|item| item.id.clone())
}

pub(crate) fn choose_mention_menu_item(s: &mut ShellState, at_byte: usize, insert: &str) {
    let next = apply_mention_completion(&s.prompt.text, at_byte, insert);
    s.prompt = rune::TextEdit::new(next);
    let tag = format!("@{insert}");
    if !s.attachments.contains(&tag) {
        s.attachments.push(tag);
    }
    s.composer_menu_highlighted_id = None;
}

pub(crate) fn choose_slash_menu_item(s: &mut ShellState, command: &str) {
    s.prompt = rune::TextEdit::new(format!("{command} "));
    s.composer_menu_highlighted_id = None;
}

pub(crate) fn select_composer_menu_item(
    s: &mut ShellState,
    menu: &ComposerMenuSnapshot,
    item: &ComposerMenuItem,
) {
    match menu.kind {
        ComposerMenuKind::Slash => choose_slash_menu_item(s, &item.insert),
        ComposerMenuKind::Mention => choose_mention_menu_item(s, menu.at_byte, &item.insert),
    }
}

pub(crate) fn sync_composer_menu_highlight(s: &mut ShellState) {
    if let Some((provider, instance_id, _, _)) = crate::selected_model_runtime_context(s) {
        crate::bridge::queue_provider_skills_fetch(s, &provider, &instance_id);
    }
    let Some(menu) = active_composer_menu(s) else {
        s.composer_menu_highlighted_id = None;
        return;
    };
    let resolved = resolve_composer_highlight_index(
        s.composer_menu_highlighted_id.as_deref(),
        &menu.items,
    )
    .map(|index| menu.items[index].id.clone());
    if s.composer_menu_highlighted_id != resolved {
        s.composer_menu_highlighted_id = resolved;
    }
}

fn send_draft(s: &mut ShellState, opposite: bool) {
    // Keep the draft intact until the server has acknowledged the access change.
    if s.selected_thread.as_ref().is_some_and(|id| s.split_chat.pending_modes.contains_key(id)) {
        return;
    }
    if !crate::design_canvas::chrome::chat_active(s) && crate::automations::setup::intercept(s) {
        return;
    }
    let text = std::mem::take(&mut s.prompt.text);
    s.prompt = rune::TextEdit::default();
    let attachments = std::mem::take(&mut s.attachments);
    crate::commands::submit_message(s, text, attachments, opposite);
}

pub(crate) fn handle_composer_input_key(s: &mut ShellState, ev: &rune::KeyEvent) -> bool {
    if s.automation_setup.label().is_some() && ev.key == rune::Key::Escape {
        crate::automations::setup::Setup::cancel(s);
        return true;
    }
    if voice::key(s, ev) {
        return true;
    }
    if crate::predictions::accept(s, ev) {
        return true;
    }
    let bare_slash = matches!(&ev.key, rune::Key::Text(text) if text == "/")
        && !ev.mods.cmd
        && !ev.mods.ctrl
        && !ev.mods.alt
        && !ev.mods.logo;
    if bare_slash && s.prompt.text == "/" {
        s.prompt = rune::TextEdit::new("");
        s.composer_menu_highlighted_id = None;
        return true;
    }
    if ev.key == rune::Key::Tab && ev.mods.shift {
        return false;
    }
    let Some(menu) = active_composer_menu(s) else {
        if ev.key == rune::Key::Enter && (ev.mods.cmd || ev.mods.ctrl || ev.mods.logo)
            && !ev.mods.alt && !ev.mods.shift && composer_has_sendable_content(s)
        {
            send_draft(s, true);
            return true;
        }
        return false;
    };
    match ev.key {
        rune::Key::Down => {
            if let Some(id) = nudge_composer_menu_highlight(
                s.composer_menu_highlighted_id.as_deref(),
                &menu.items,
                ComposerMenuNudge::Down,
            ) {
                s.composer_menu_highlighted_id = Some(id);
                return true;
            }
        }
        rune::Key::Up => {
            if let Some(id) = nudge_composer_menu_highlight(
                s.composer_menu_highlighted_id.as_deref(),
                &menu.items,
                ComposerMenuNudge::Up,
            ) {
                s.composer_menu_highlighted_id = Some(id);
                return true;
            }
        }
        rune::Key::Tab | rune::Key::Enter => {
            if let Some(index) = resolve_composer_highlight_index(
                s.composer_menu_highlighted_id.as_deref(),
                &menu.items,
            ) {
                let item = menu.items[index].clone();
                select_composer_menu_item(s, &menu, &item);
                return true;
            }
        }
        _ => {}
    }
    false
}

/// Capture an image from the macOS pasteboard (PNG/TIFF) into the flavor-owned
/// `paste-cache/` directory and return the saved file path if the clipboard contains an image.
pub fn paste_clipboard_image() -> Option<String> {
    let dir = crate::desktop_identity::configured_home_dir().join("paste-cache");
    let _ = std::fs::create_dir_all(&dir);
    let ts = chrono::Utc::now().timestamp_millis();
    let out = dir.join(format!("paste-{ts}.png"));
    let script = format!(
        "try\nset img to the clipboard as «class PNGf»\nset fp to open for access POSIX file \"{}\" with write permission\nwrite img to fp\nclose access fp\nreturn \"ok\"\non error\nreturn \"none\"\nend try",
        out.display()
    );
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim() != "ok" {
        let _ = std::fs::remove_file(&out);
        return None;
    }
    let bytes = std::fs::read(&out).ok()?;
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        Some(out.file_name()?.to_string_lossy().to_string())
    } else {
        let _ = std::fs::remove_file(&out);
        None
    }
}

fn mentions_popover(s: &ShellState, t: &Synara) -> El {
    let Some(menu) = mention_menu(s) else {
        let has_trigger = active_mention_query(&s.prompt.text).is_some();
        return el().key(if has_trigger {
            "composer-mentions-empty"
        } else {
            "composer-mentions-none"
        });
    };
    let active_index = resolve_composer_highlight_index(
        s.composer_menu_highlighted_id.as_deref(),
        &menu.items,
    );
    let at_byte = menu.at_byte;
    let mut list = col()
        .key("composer-mentions-popover")
        .w_full()
        .mb(6.0)
        .px(4.0)
        .py(4.0)
        .gap(2.0)
        .radius(10.0)
        .fill(t.card.alpha(0.86))
        .backdrop_blur(14.0)
        .border(1.0, t.border);
    for (idx, item) in menu.items.iter().enumerate() {
        let label = item.label.clone();
        let ins = item.insert.clone();
        let active = active_index == Some(idx);
        let row_el = row()
            .key(format!("composer-mention-{idx}"))
            .role("button")
            .label(format!("Mention {label}"))
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(6.0)
            .radius(6.0)
            .items_center()
            .fill(if active {
                t.button_secondary_hover
            } else {
                Color::TRANSPARENT
            })
            .child(text("@").font(type_::mono_caption()).color(t.accent_orange))
            .child(text(label).font(type_::body()).color(t.foreground));
        list = list.child(
            crate::motion::interactive_row(row_el, t.chip_fill).on_press(
                move |s: &mut ShellState| {
                    choose_mention_menu_item(s, at_byte, &ins);
                },
            ),
        );
    }
    list.into()
}

fn effort_bars(s: &ShellState, t: &Synara) -> El {
    if !composer_footer_controls_plan(s).show_effort_bars {
        return el().key("composer-effort-bars-empty").w(0.0).h(0.0);
    }
    let Some(summary) = composer_effort_bars_summary(s) else {
        return el().key("composer-effort-bars-empty").w(0.0).h(0.0);
    };
    let count = summary.values.len();
    let active = summary.active_index;
    let filled_through = s.effort_bars_preview_index.unwrap_or(active);
    let active_label = summary
        .labels
        .get(active)
        .cloned()
        .unwrap_or_else(|| "Effort".to_string());
    let mut hits = row().key("composer-effort-bar-hits").items_center();
    for index in 0..count {
        let denominator = count.saturating_sub(1).max(1) as f32;
        let height = 10.0 * (40.0 + 60.0 * index as f32 / denominator) / 100.0;
        let filled = index <= filled_through;
        hits = hits.child(
            el().key(format!("composer-effort-bar-hit-{index}"))
                .role("button")
                .label(format!("Effort {}", summary.labels[index]))
                .a11y_hidden()
                .w(6.0)
                .h(CAPSULE_H)
                .center()
                .on_hover_change(move |s: &mut ShellState, inside: bool, _tx: &mut rune::Tx| {
                    if inside {
                        s.effort_bars_preview_index = Some(index);
                    } else if s.effort_bars_preview_index == Some(index) {
                        s.effort_bars_preview_index = None;
                    }
                })
                .on_press(move |s: &mut ShellState| {
                    crate::picker::commit_ordered_effort_ladder_index(s, index);
                })
                .child(
                    el().key(format!("composer-effort-bar-{index}"))
                        .w(3.0)
                        .h(height)
                        .radius(1.0)
                        .fill(t.muted_foreground.alpha(if filled { 1.0 } else { 0.25 })),
                ),
        );
    }

    el().key("composer-effort-bars")
        .role("slider")
        .label("Reasoning effort")
        .orientation(rune::Orientation::Horizontal)
        .range_value((active + 1) as f64, 1.0, count as f64)
        .range_step(1.0)
        .a11y_value(active_label)
        .on_step(|s: &mut ShellState, delta, _tx| {
            let current = composer_effort_bars_summary(s)
                .map(|summary| summary.active_index)
                .unwrap_or(0);
            let next = (current as isize + delta as isize).max(0) as usize;
            crate::picker::commit_ordered_effort_ladder_index(s, next);
        })
        .on_step_limit(|s: &mut ShellState, max, _tx| {
            let Some(summary) = composer_effort_bars_summary(s) else {
                return;
            };
            let index = if max { summary.values.len() - 1 } else { 0 };
            crate::picker::commit_ordered_effort_ladder_index(s, index);
        })
        .on_set_value(|s: &mut ShellState, value, _tx| {
            let Some(summary) = composer_effort_bars_summary(s) else {
                return;
            };
            let index = (value - 1.0)
                .round()
                .clamp(0.0, summary.values.len() as f64 - 1.0) as usize;
            crate::picker::commit_ordered_effort_ladder_index(s, index);
        })
        .on_focus_change(|s: &mut ShellState, focused: bool, tx: &mut rune::Tx| {
            // Upstream TooltipTrigger opens the ladder on keyboard focus as well as hover.
            // Pointer focus stays silent, matching the tooltip's focus-visible semantics.
            if focused {
                if tx.focus_visible() {
                    s.effort_bars_ladder_open = true;
                }
            } else if s.effort_bars_hover_due_clock <= 0.0
                && s.effort_bars_preview_index.is_none()
            {
                s.effort_bars_ladder_open = false;
            }
        })
        .h(CAPSULE_H)
        .px(2.0)
        .ml(-8.5)
        .mr(-3.5)
        .radius(6.0)
        .focus_ring_for("composer-effort-bars", 1.0, 0.0, t.accent_orange.alpha(0.4))
        .on_hover_change(|s: &mut ShellState, inside: bool, tx: &mut rune::Tx| {
            if inside {
                s.effort_bars_hover_due_clock = tx.clock() + 0.15;
                tx.wake_after(std::time::Duration::from_millis(150));
            } else {
                s.effort_bars_hover_due_clock = 0.0;
                s.effort_bars_ladder_open = false;
                s.effort_bars_preview_index = None;
            }
        })
        .on_wheel(|s: &mut ShellState, wheel, _tx| {
            let handled = crate::picker::ordered_effort_wheel(s, wheel);
            if handled {
                s.effort_bars_hover_due_clock = 0.0;
                s.effort_bars_preview_index = None;
                s.effort_bars_ladder_open = true;
            }
            handled
        })
        .child(hits)
        .into()
}

/// Compact effort ladder tooltip, highest level first like upstream
/// `ComposerEffortBars`; anchored centered above the bars with picker chrome.
pub fn effort_ladder_overlay(s: &ShellState, t: &Synara, k: &rune_kit::Kit) -> El {
    if !s.effort_bars_ladder_open {
        return el().key("composer-effort-ladder-none");
    }
    let Some(rows) = composer_effort_ladder_rows(s) else {
        return el().key("composer-effort-ladder-none");
    };
    let longest = rows.iter().map(|row| row.label.chars().count()).max().unwrap_or(0);
    let width = (42.0 + longest as f32 * 6.0).clamp(72.0, 180.0);
    let mut panel = col().key("composer-effort-ladder")
        .w(width)
        .px(4.0)
        .py(6.0)
        .gap(1.0);
    for ladder_row in rows {
        let row_key = format!("composer-effort-ladder-row-{}", ladder_row.index);
        let check_key = format!("composer-effort-ladder-check-{}", ladder_row.index);
        let foreground = if ladder_row.active || ladder_row.highlighted {
            t.foreground
        } else {
            t.muted_foreground
        };
        panel = panel.child(
            row().key(row_key)
                .h(20.0)
                .pl(4.0)
                .pr(8.0)
                .gap(6.0)
                .items_center()
                .radius(10.0)
                .fill(if ladder_row.highlighted { t.button_secondary_hover } else { Color::TRANSPARENT })
                .child(if ladder_row.active {
                    rune::icon(crate::picker::ICON_CHECK, 12.0).color(t.foreground).key(check_key)
                } else {
                    el().key(check_key).size(12.0, 12.0)
                })
                .child(text(ladder_row.label).font(type_::ui_sm()).color(foreground)),
        );
    }
    rune_kit::popover::anchored(
        k,
        rune_kit::popover::raised(k, panel, 14.0),
        "composer-effort-bars",
        rune_kit::Placement::Top,
        6.0,
    )
    .on_escape(|s: &mut ShellState, _tx: &mut rune::Tx| {
        s.effort_bars_ladder_open = false;
        s.effort_bars_hover_due_clock = 0.0;
        s.effort_bars_preview_index = None;
    })
}

pub(crate) fn model_picker_shortcut_label(s: &ShellState) -> String {
    crate::keybindings::label_for_command(&s.keybindings, "modelPicker.toggle", &|_| true)
        .or_else(|| {
            crate::keybindings::label_for_command(&s.default_keybindings, "modelPicker.toggle", &|_| true)
        })
        .unwrap_or_else(|| crate::platform_shortcut_label("⇧⌘M", "Ctrl+Shift+M").to_string())
}

/// Base UI tooltip attached to the model chip: picker chrome, top-centered,
/// “Change model” plus the active shortcut capsule.
pub fn model_chip_tooltip_overlay(s: &ShellState, t: &Synara, k: &rune_kit::Kit) -> El {
    if !s.model_chip_tooltip_open || s.picker_open {
        return el().key("model-chip-shortcut-tooltip-none");
    }
    let shortcut = model_picker_shortcut_label(s);
    if shortcut.is_empty() {
        return el().key("model-chip-shortcut-tooltip-none");
    }
    let shortcut_fill = t.foreground.alpha(if s.ui_dark_theme() { 0.12 } else { 0.05 });
    let panel = el().key("model-chip-shortcut-tooltip")
        .px(8.0)
        .py(4.0)
        .child(
            row().key("model-chip-shortcut-tooltip-content")
                .gap(8.0)
                .px(4.0)
                .py(2.0)
                .items_center()
                .child(
                    text("Change model".to_string())
                        .font(type_::ui_sm())
                        .color(t.foreground),
                )
                .child(
                    el().key("model-chip-shortcut-kbd")
                        .label(shortcut.clone())
                        .h(16.0)
                        .px(8.0)
                        .radius(9999.0)
                        .center()
                        .fill(shortcut_fill)
                        .child(
                            text(shortcut)
                                .font(rune::TextStyle::new(10.0, 500.0).lh(13.75))
                                .color(t.muted_foreground),
                        ),
                ),
        );
    rune_kit::popover::anchored(
        k,
        rune_kit::popover::raised(k, panel, 14.0),
        "model-chip",
        rune_kit::Placement::Top,
        6.0,
    )
    .on_escape(|s: &mut ShellState, _tx: &mut rune::Tx| {
        s.model_chip_tooltip_open = false;
        s.model_chip_tooltip_due_clock = 0.0;
    })
}

/// Native-title equivalent for a refused/paused fast badge. Upstream relies on the
/// browser's `title` chrome; Rune uses a small popup anchored above the badge.
pub fn fast_badge_tooltip_overlay(s: &ShellState, t: &Synara, k: &rune_kit::Kit) -> El {
    if !s.fast_badge_tooltip_open {
        return el().key("model-chip-fast-tooltip-none");
    }
    let Some(notice) = crate::picker::composer_fast_mode_notice(s) else {
        return el().key("model-chip-fast-tooltip-none");
    };
    let panel = el().key("model-chip-fast-tooltip")
        .w(320.0)
        .px(8.0)
        .py(4.0)
        .child(
            text(notice.detail)
                .font(type_::ui_sm())
                .color(t.foreground)
                .w(304.0)
                .wrap(),
        );
    rune_kit::popover::anchored(
        k,
        rune_kit::popover::raised(k, panel, 6.0),
        "model-chip-fast-icon",
        rune_kit::Placement::TopStart,
        6.0,
    )
    .on_escape(|s: &mut ShellState, _tx: &mut rune::Tx| {
        s.fast_badge_tooltip_open = false;
        s.fast_badge_hover_due_clock = 0.0;
    })
}

fn model_chip(s: &ShellState, t: &Synara) -> El {
    let footer_plan = composer_footer_controls_plan(s);
    let summary = composer_model_chip_summary(s);
    let frozen_label = if s.picker_open {
        s.model_chip_frozen_label.as_ref()
    } else {
        None
    };
    let model_label = if s.model_explicit {
        frozen_label
            .map(|label| label.model_label.clone())
            .unwrap_or_else(|| summary.model_label.clone())
    } else {
        "Adaptive".to_string()
    };
    let label_key = composer_model_label_key(s);
    let status_label = if s.model_explicit {
        if let Some(label) = frozen_label {
            label.status_label.clone()
        } else {
            summary.status_label.clone()
        }
    } else {
        None
    };
    let mut context_window_label = if s.model_explicit {
        if let Some(label) = frozen_label {
            label.context_window_label.clone()
        } else {
            summary.context_window_label.clone()
        }
    } else {
        None
    };
    if !footer_plan.show_context_window_label {
        context_window_label = None;
    }
    let shows_ultrafast_badge = s.model_explicit
        && frozen_label
            .map(|label| label.shows_ultrafast_badge)
            .unwrap_or(summary.shows_ultrafast_badge);
    let shows_fast_badge = s.model_explicit
        && frozen_label
            .map(|label| label.shows_fast_badge)
            .unwrap_or(summary.shows_fast_badge);
    let active_prov_icon = if summary.provider.is_empty() {
        None
    } else {
        crate::provider_icons::named(&summary.provider)
    };

    let mut label_content = row().key("model-chip-label-content")
        .gap(6.0)
        .items_center()
        .min_w(0.0)
        .shrink()
        .clip_rounded(0.0);

    if s.model_explicit {
        if let Some(ic) = active_prov_icon {
            let has_account_dot = summary.account_accent_color.is_some();
            let mut icon_box = el().key("model-chip-provider-icon")
                .size(if has_account_dot { 16.0 } else { 14.0 }, 14.0)
                .child(rune::icon(ic, 14.0).color(t.foreground));
            if let Some(accent) = summary.account_accent_color.as_deref() {
                icon_box = icon_box.child(
                    el().key("model-chip-account-dot")
                        .pin(Some(10.0), Some(0.0), None, None)
                        .size(6.0, 6.0)
                        .radius(3.0)
                        .fill(crate::theme::c(accent)),
                );
            }
            label_content = label_content.child(icon_box);
        }
    } else {
        label_content = label_content.child(
            el().key("model-chip-adaptive-icon")
                .center()
                .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 14.0).color(t.foreground)),
        );
    }

    if s.model_explicit {
        if footer_plan.show_account_name && summary.account_name.is_some() {
            let account_name = summary.account_name.as_ref().expect("checked account name");
            label_content = label_content.child(
                el().key("model-chip-account-name")
                    .max_w(96.0)
                    .child(
                        text(account_name.clone())
                            .font(type_::ui_sm())
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            );
        }
    }

    let model_label_box = el().key(label_key)
        .min_w(0.0)
        .shrink()
        .on_layout_tx(|s: &mut ShellState, rect, tx| {
            note_composer_footer_model_label_width(s, rect);
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
    let model_label_text = text(model_label)
        .font(type_::ui_sm())
        .color(t.foreground)
        .truncate();
    label_content = label_content.child(
        crate::motion::composer_label_enter(
            model_label_box.child(model_label_text),
        ),
    );

    if shows_ultrafast_badge {
        label_content = label_content.child(
            el().key("model-chip-ultrafast-icon")
                .role("img")
                .label("Ultrafast")
                .center()
                .child(crate::picker::ultrafast_glyph("model-chip-ultrafast-glyph", t.foreground)),
        );
    } else if shows_fast_badge {
        let notice = crate::picker::composer_fast_mode_notice(s);
        let (fast_color, fast_icon) = if notice.is_some() {
            (t.muted_foreground.alpha(0.7), crate::picker::ICON_ZAP)
        } else {
            (t.foreground, crate::picker::ICON_ZAP_FILLED)
        };
        let has_fast_notice = notice.is_some();
        let fast_a11y_label = notice
            .as_ref()
            .map(|notice| notice.label.clone())
            .unwrap_or_else(|| "Fast mode".to_string());
        label_content = label_content.child(
            el().key("model-chip-fast-icon")
                .role("img")
                .label(fast_a11y_label)
                .size(14.0, 14.0)
                .center()
                .on_hover_change(move |s: &mut ShellState, inside: bool, tx: &mut rune::Tx| {
                    if inside && has_fast_notice {
                        // Browser `title` tooltips are platform-timed; 600ms matches the
                        // app tooltip primitive used elsewhere in upstream composer chrome.
                        s.fast_badge_hover_due_clock = tx.clock() + 0.6;
                        tx.wake_after(std::time::Duration::from_millis(600));
                    } else {
                        s.fast_badge_hover_due_clock = 0.0;
                        s.fast_badge_tooltip_open = false;
                    }
                })
                .child(rune::icon(fast_icon, 14.0).color(fast_color)),
        );
    }

    if let Some(status_label) = status_label {
        label_content = label_content.child(
            el().key("model-chip-status")
                .child(
                    text(status_label)
                        .font(type_::ui_sm())
                        .color(t.muted_foreground),
                ),
        );
    }
    if let Some(context_label) = context_window_label {
        label_content = label_content.child(
            el().key("model-chip-context")
                .child(
                    text(context_label)
                        .font(type_::ui_sm())
                        .color(t.muted_foreground),
                ),
        );
    }

    if frozen_label.is_some() {
        label_content = label_content.opacity(0.0).a11y_hidden();
    }
    let mut label_wrap = row().key("model-chip-label-wrap")
        .items_center()
        .min_w(0.0)
        .shrink()
        .child(label_content);

    if frozen_label.is_some() {
        label_wrap = label_wrap.child(
            crate::motion::composer_label_enter(
                el().key("model-chip-open-placeholder")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .child(
                        text("Select effort".to_string())
                            .font(type_::ui_sm())
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            ),
        );
    }

    let content = row().key("model-chip")
        .role("button")
        .label("Change model and reasoning")
        .expanded(s.picker_open)
        .has_popup(rune::HasPopup::Menu)
        .h(CAPSULE_H)
        .pl(10.0)
        .pr(if footer_plan.show_effort_bars && composer_effort_bars_summary(s).is_some() { 4.0 } else { 10.0 })
        .radius(9999.0)
        .items_center()
        .min_w(0.0)
        .shrink();
    let hidden_trigger_title = composer_model_chip_title(&summary, footer_plan);
    let content = if hidden_trigger_title.is_empty() {
        content
    } else {
        content.description(hidden_trigger_title)
    };
    let content = content.child(label_wrap);

    crate::motion::interactive_button(content, t.chip_fill)
        .focusable(true)
        .focus_on_press()
        .press_on_return()
        .focus_ring(2.0, 0.0, t.accent_orange)
        .on_focus_change(|s: &mut ShellState, focused: bool, tx: &mut rune::Tx| {
            s.model_chip_focused = focused;
            if focused {
                s.model_chip_tooltip_due_clock = 0.0;
                s.model_chip_tooltip_open = tx.focus_visible() && !s.picker_open;
            } else {
                s.model_chip_tooltip_due_clock = 0.0;
                s.model_chip_tooltip_open = false;
            }
        })
        .on_pointer_move_local(|s: &mut ShellState, point: rune::PointerEvent, tx: &mut rune::Tx| {
            if s.picker_open || s.model_chip_tooltip_open {
                return;
            }
            let last = s.model_chip_hover_point;
            let dx = point.x - last[0];
            let dy = point.y - last[1];
            let moved = !last[0].is_finite() || dx * dx + dy * dy >= 2.0;
            if moved {
                // Base UI uses restMs for this tooltip: movement re-arms the 600ms
                // rest timer; sub-pixel jitter below movementX/Y² < 2 does not.
                s.model_chip_hover_point = [point.x, point.y];
                s.model_chip_tooltip_due_clock = tx.clock() + 0.6;
                tx.wake_after(std::time::Duration::from_millis(600));
            }
        })
        .on_hover_change(|s: &mut ShellState, inside: bool, _tx: &mut rune::Tx| {
            if !inside {
                s.model_chip_hover_point = [f32::NAN, f32::NAN];
                s.model_chip_tooltip_due_clock = 0.0;
                if !s.model_chip_focused {
                    s.model_chip_tooltip_open = false;
                }
            }
        })
        .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
            s.fast_badge_hover_due_clock = 0.0;
            s.fast_badge_tooltip_open = false;
            s.model_chip_tooltip_due_clock = 0.0;
            s.model_chip_tooltip_open = false;
            if s.picker_open {
                crate::picker::close_picker(s);
            } else {
                s.picker_open = true;
                crate::picker::prepare_open(s);
                crate::picker::reveal_active_tab(s, tx);
            }
        })
}

pub(super) fn stop_button(t: &Synara, target: Option<String>) -> El {
    el().key("send-button")
        .role("button")
        .label("Stop turn")
        .size(28.0, 28.0)
        .radius(9999.0)
        .center()
        .fill(t.foreground)
        .press_scale(0.94)
        .press_motion(crate::motion::press_in(), crate::motion::press_out())
        .child(el().size(9.0, 9.0).radius(1.5).fill(t.background))
        .on_press(move |_: &mut ShellState| {
            if let Some(id) = &target {
                crate::commands::send(crate::commands::ShellCommand::StopTurn(id.clone()));
            }
        })
        .into()
}

fn send_button(s: &ShellState, t: &Synara) -> El {
    let canvas = crate::design_canvas::chrome::chat_active(s);
    let has_content = if canvas {
        !s.canvas.read_only && !s.canvas.sending
            && (!s.canvas.prompt.text.trim().is_empty() || !s.canvas.attachments.is_empty())
    } else {
        composer_has_sendable_content(s)
    };
    if s.working && (!canvas || (s.canvas.chat_id.is_some() && s.canvas.chat_id == s.selected_thread)) {
        // upstream: while a turn runs the send circle becomes a stop control —
        // prominent fill with a small filled square glyph inside
        return stop_button(t, s.selected_thread.clone())
            .chain_on_layout_tx(|s: &mut ShellState, rect, tx| {
                if !composer_footer_uses_status_row(s) {
                    note_composer_footer_content_right(s, rect);
                    wake_composer_footer_sync(s, tx);
                    tx.read_layout("composer-footer", |s: &mut ShellState, row_rect, tx| {
                        if let Some(row_rect) = row_rect {
                            let density = crate::type_scale::ui_density_scale(s.appearance_density);
                            note_composer_footer_row(s, row_rect, 12.0 * density);
                        }
                        wake_composer_footer_sync(s, tx);
                        tx.live_only();
                    });
                }
                tx.live_only();
            });
    }
    if !canvas && composer_show_resume(s) {
        let disabled = composer_resume_disabled(s);
        let disabled_fill = crate::theme::c(if s.ui_dark_theme() { "#3a3a3a" } else { "#cdcdcd" });
        let disabled_icon = crate::theme::c(if s.ui_dark_theme() { "#141414" } else { "#ffffff" });
        return el().key("send-button")
            .role("button")
            .label("Resume task")
            .description("Resume task")
            .disabled(disabled)
            .size(28.0, 28.0)
            .radius(9999.0)
            .center()
            .fill(if disabled { disabled_fill } else { t.foreground })
            .press_scale(if disabled { 1.0 } else { 0.94 })
            .press_motion(crate::motion::press_in(), crate::motion::press_out())
            .child(
                rune::icon(&crate::central_icons::CI_PLAY, 14.0)
                    .color(if disabled { disabled_icon } else { t.background }),
            )
            .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
                if composer_resume_disabled(s) || !composer_resume_click_allowed(s, tx.clock()) {
                    return;
                }
                crate::commands::send(crate::commands::ShellCommand::ResumeTurn);
            })
            .chain_on_layout_tx(|s: &mut ShellState, rect, tx| {
                if !composer_footer_uses_status_row(s) {
                    note_composer_footer_content_right(s, rect);
                    wake_composer_footer_sync(s, tx);
                    tx.read_layout("composer-footer", |s: &mut ShellState, row_rect, tx| {
                        if let Some(row_rect) = row_rect {
                            let density = crate::type_scale::ui_density_scale(s.appearance_density);
                            note_composer_footer_row(s, row_rect, 12.0 * density);
                        }
                        wake_composer_footer_sync(s, tx);
                        tx.live_only();
                    });
                }
                tx.live_only();
            });
    }
    el().key("send-button")
        .role("button")
        .label("Send message")
        .disabled(!has_content)
        .size(28.0, 28.0)
        .radius(9999.0)
        .center()
        .fill(if has_content {
            t.foreground
        } else {
            // measured upstream disabled prominent circle: #3a3a3a dark / #cdcdcd light
            crate::theme::c(if s.ui_dark_theme() { "#3a3a3a" } else { "#cdcdcd" })
        })
        .press_scale(0.94)
        .press_motion(crate::motion::press_in(), crate::motion::press_out())
        .child(
            rune::icon(&ARROW_UP, 14.0).color(if has_content {
                t.background
            } else {
                crate::theme::c(if s.ui_dark_theme() { "#141414" } else { "#ffffff" })
            }),
        )
        .on_press(|s: &mut ShellState| {
            if crate::design_canvas::chrome::chat_active(s) {
                return crate::commands::canvas_chat::submit(s);
            }
            if !composer_has_sendable_content(s) {
                return;
            }
            send_draft(s, false);
        })
        .chain_on_layout_tx(|s: &mut ShellState, rect, tx| {
            if !composer_footer_uses_status_row(s) {
                note_composer_footer_content_right(s, rect);
                wake_composer_footer_sync(s, tx);
                tx.read_layout("composer-footer", |s: &mut ShellState, row_rect, tx| {
                    if let Some(row_rect) = row_rect {
                        let density = crate::type_scale::ui_density_scale(s.appearance_density);
                        note_composer_footer_row(s, row_rect, 12.0 * density);
                    }
                    wake_composer_footer_sync(s, tx);
                    tx.live_only();
                });
            }
            tx.live_only();
        })
}

pub(crate) fn context_meter_ring_pixels(percent: f64, dark: bool) -> rune::Pixels {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(u8, bool), rune::Pixels>>,
    > = std::sync::OnceLock::new();
    let quantized = percent.clamp(0.0, 100.0).round() as u8;
    let key = (quantized, dark);
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Some(pixels) = cache.lock().ok().and_then(|cache| cache.get(&key).cloned()) {
        return pixels;
    }

    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let center = SIZE as f32 / 2.0;
    let radius = 12.0;
    let stroke = 4.0;
    let arc_fraction = f64::from(quantized) / 100.0;
    let (base, fill) = if dark {
        ((138u8, 138u8, 138u8), (245u8, 245u8, 245u8))
    } else {
        ((82u8, 82u8, 82u8), (23u8, 23u8, 23u8))
    };
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 + 0.5 - center;
            let dy = y as f32 + 0.5 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            let outer = radius + stroke / 2.0 + 0.5 - distance;
            let inner = distance - (radius - stroke / 2.0 - 0.5);
            let coverage = outer.min(inner).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            let angle = f64::from(dx).atan2(f64::from(-dy)).rem_euclid(std::f64::consts::TAU)
                / std::f64::consts::TAU;
            let color = if arc_fraction >= 1.0 || angle <= arc_fraction { fill } else { base };
            let offset = (y * SIZE + x) * 4;
            rgba[offset] = color.0;
            rgba[offset + 1] = color.1;
            rgba[offset + 2] = color.2;
            rgba[offset + 3] = (coverage * 255.0).round() as u8;
        }
    }
    let pixels = rune::Pixels::from_rgba(SIZE as u32, SIZE as u32, rgba);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, pixels.clone());
    }
    pixels
}

/// upstream context meter: a small ring beside the model chip showing context
/// window usage. The ring is absent until the runtime reports a usage snapshot.
fn context_meter(s: &ShellState, t: &Synara) -> El {
    let Some(usage) = composer_context_window_usage(s) else {
        return el().key("context-meter-none");
    };
    let (_, _, normalized_percentage, aria_label) = crate::context_window::meter_display(usage);
    let pixels = context_meter_ring_pixels(normalized_percentage, s.ui_dark_theme());
    el().key("context-meter")
        .role("button")
        .label(aria_label)
        .expanded(s.context_meter_tooltip_open)
        .has_popup(rune::HasPopup::Dialog)
        .size(20.0, 20.0)
        .center()
        .focusable(true)
        .focus_on_press()
        .press_on_return()
        .focus_ring(2.0, 0.0, t.accent_orange)
        .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
            s.context_meter_hover_due_clock = 0.0;
            let clock = tx.clock();
            if s.context_meter_tooltip_open {
                // Base UI keeps a hover-opened popover open for the first patient click
                // within 500ms, so an eager click does not immediately dismiss it.
                let patient_click = s.context_meter_opened_by_hover
                    && clock - s.context_meter_opened_clock < 0.5;
                if !patient_click {
                    close_context_meter_tooltip(s);
                }
            } else {
                s.context_meter_cache_now_ms = crate::context_window::now_ms();
                s.context_meter_tooltip_open = true;
                s.context_meter_opened_clock = clock;
                s.context_meter_opened_by_hover = false;
                s.context_meter_cache_refresh_due_clock = clock + 10.0;
            }
        })
        .on_hover_change(|s: &mut ShellState, inside: bool, tx: &mut rune::Tx| {
            s.context_meter_trigger_hovered = inside;
            if inside {
                s.context_meter_hover_due_clock = tx.clock() + 0.15;
                s.context_meter_close_due_clock = 0.0;
                tx.wake_after(std::time::Duration::from_millis(150));
            } else {
                s.context_meter_hover_due_clock = 0.0;
                if s.context_meter_opened_by_hover {
                    // Base UI's closeDelay is zero, but pointer leave/enter can
                    // arrive as separate input events while crossing the small
                    // positioner gap. Defer one input cadence so the popup can
                    // claim the pointer before the trigger closes it.
                    s.context_meter_close_due_clock = tx.clock() + 0.05;
                    tx.wake_after(std::time::Duration::from_millis(50));
                }
            }
        })
        .on_layout_tx(|s: &mut ShellState, rect, tx| {
            if composer_footer_uses_status_row(s) {
                note_composer_footer_context_meter_right(s, rect);
                wake_composer_footer_sync(s, tx);
            }
            tx.live_only();
        })
        .child(
            el().key("context-meter-ring")
                .size(16.0, 16.0)
                .pixels_fit(&pixels, rune::SurfaceFit::Fit),
        )
}

pub(crate) fn composer_show_claude_cache(s: &ShellState) -> bool {
    s.selected_thread.as_deref().and_then(|thread_id| {
        s.threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .map(|thread| thread.provider.as_str())
    }) == Some("claudeAgent")
}

fn cache_state_label(state: &str) -> &'static str {
    match state {
        "likely-warm" => "Likely warm",
        "likely-expired" => "Likely expired",
        _ => "Unknown",
    }
}

fn cache_token_row(key: &str, label: &str, value: Option<f64>, width: f32, t: &Synara) -> El {
    row().key(format!("context-meter-cache-{key}"))
        .w(width)
        .justify_between()
        .gap(16.0)
        .child(text(label.to_string()).font(type_::body()).color(t.muted_foreground))
        .child(
            text(crate::context_window::format_cache_tokens(value))
                .font(type_::body())
                .color(t.muted_foreground),
        )
}

/// Upstream `ContextWindowMeter` popup: usage ratio, window selection state,
/// automatic compaction note, and Claude prompt-cache details.
pub fn context_meter_tooltip_overlay(s: &ShellState, t: &Synara, k: &rune_kit::Kit) -> El {
    if !s.context_meter_tooltip_open {
        return el().key("context-meter-tooltip-none");
    }
    let Some(usage) = composer_context_window_usage(s) else {
        return el().key("context-meter-tooltip-none");
    };
    let runtime = composer_context_window_runtime(s);
    let (percentage_label, token_usage_label, _, _) = crate::context_window::meter_display(usage);
    let max_label = crate::context_window::format_tokens(usage.max_tokens);
    let usage_line = if let Some(percentage_label) = percentage_label {
        if usage.has_reliable_token_ratio() {
            format!("{percentage_label} ⋅ {token_usage_label}/{max_label} context used")
        } else {
            format!("{percentage_label} context used")
        }
    } else {
        format!("{token_usage_label} tokens used so far")
    };
    let selected_value = composer_selected_context_window_value(s);
    let status = crate::context_window::selection_status(runtime, selected_value.as_deref());
    let show_claude_cache = composer_show_claude_cache(s);
    let cost_label = composer_cumulative_cost_usd(s)
        .map(|cost| format!("Session cost: {}", crate::context_window::format_cost_usd(cost)));
    let cache_details_visible = show_claude_cache
        || runtime.and_then(|runtime| runtime.claude_cache.as_ref()).is_some();
    let width = if cache_details_visible {
        312.0
    } else {
        let mut longest = ["Context window", usage_line.as_str()]
            .iter()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        if usage.max_tokens.is_some() && !usage.has_reliable_token_ratio() {
            longest = longest.max(format!("Active context limit {max_label} tokens").chars().count());
        }
        if let Some(total_processed_tokens) = usage
            .total_processed_tokens
            .filter(|total| *total > usage.used_tokens)
        {
            longest = longest.max(
                format!(
                    "Estimated total processed: {} tokens",
                    crate::context_window::format_tokens(Some(total_processed_tokens)),
                )
                .chars()
                .count(),
            );
        }
        if usage.compacts_automatically {
            longest = longest.max("Automatically compacts its context when needed.".chars().count());
        }
        if let Some(cost_label) = cost_label.as_ref() {
            longest = longest.max(cost_label.chars().count());
        }
        (longest as f32 * 6.1 + 24.0).clamp(132.0, 320.0)
    };
    let content_width = width - 24.0;
    let mut lines = col().key("context-meter-tooltip-lines")
        .gap(6.0)
        .child(
            text("Context window")
                .font(type_::mono_caption())
                .color(t.muted_foreground),
        );
    if status.pending_selected_label.is_some() {
        lines = lines.child(
            text(format!(
                "Current session: {}",
                status.active_label.as_deref().unwrap_or("Unknown"),
            ))
                .font(type_::body())
                .color(t.muted_foreground),
        );
    }
    lines = lines.child(
        text(usage_line)
            .font(type_::label_medium())
            .color(t.foreground),
    );
    if usage.max_tokens.is_some() && !usage.has_reliable_token_ratio() {
        lines = lines.child(
            text(format!("Active context limit {max_label} tokens"))
                .font(type_::body())
                .color(t.muted_foreground),
        );
    }
    if show_claude_cache {
        if let Some(active_label) = status.active_label.as_ref() {
            let target = if active_label == "Auto" {
                crate::context_window::infer_selection_label(usage.max_tokens)
                    .unwrap_or_else(|| active_label.clone())
            } else {
                active_label.clone()
            };
            lines = lines.child(
                text(format!("Auto-compact target: {target}"))
                    .font(type_::body())
                    .color(t.muted_foreground),
            );
        }
    }
    if let Some(pending_label) = status.pending_selected_label.as_ref() {
        lines = lines.child(
            text(format!("Next turn: {pending_label}"))
                .font(type_::body())
                .color(t.muted_foreground),
        );
    }
    if let Some(total_processed_tokens) = usage
        .total_processed_tokens
        .filter(|total| *total > usage.used_tokens)
    {
        let label = if usage.token_accounting_version == Some(1) {
            "Estimated total processed"
        } else {
            "Total processed"
        };
        lines = lines.child(
            text(format!(
                "{label}: {} tokens",
                crate::context_window::format_tokens(Some(total_processed_tokens)),
            ))
                .font(type_::body())
                .color(t.muted_foreground),
        );
    }
    if usage.compacts_automatically {
        lines = lines.child(
            text("Automatically compacts its context when needed.")
                .font(type_::body())
                .color(t.muted_foreground),
        );
    }
    if let Some(cost_label) = cost_label.as_ref() {
        lines = lines.child(
            el().key("context-meter-session-cost").child(
                text(cost_label.clone())
                    .font(type_::body())
                    .color(t.muted_foreground),
            ),
        );
    }

    if cache_details_visible {
        let cache = runtime.and_then(|runtime| runtime.claude_cache.as_ref());
        let now_ms = if s.context_meter_cache_now_ms == 0 {
            crate::context_window::now_ms()
        } else {
            s.context_meter_cache_now_ms
        };
        let assessment = crate::context_window::assess_claude_cache(cache, now_ms);
        lines = lines.child(
            el().key("context-meter-cache-divider")
                .h(1.0)
                .w(content_width)
                .fill(t.border),
        );
        lines = lines.child(
            text(format!("Claude prompt cache: {}", cache_state_label(assessment.state)))
                .font(type_::label_medium())
                .color(t.foreground),
        );
        if let Some(cache) = cache {
            if let Some(ttl_seconds) = cache.ttl_seconds {
                let partial = cache.partial_ttl_seconds.map(|seconds| {
                    format!("{} to ", crate::context_window::format_cache_duration(seconds as u64))
                }).unwrap_or_default();
                lines = lines.child(
                    text(format!(
                        "Observed lifetime: {partial}{}",
                        crate::context_window::format_cache_duration(ttl_seconds as u64),
                    ))
                        .font(type_::body())
                        .color(t.muted_foreground),
                );
            } else {
                lines = lines.child(
                    text("Cache lifetime is unavailable.")
                        .font(type_::body())
                        .color(t.muted_foreground),
                );
            }
            if let Some(idle_seconds) = assessment.idle_seconds {
                lines = lines.child(
                    text(format!(
                        "Last response: {} ago",
                        crate::context_window::format_cache_duration(idle_seconds),
                    ))
                        .font(type_::body())
                        .color(t.muted_foreground),
                );
            }
            if assessment.state == "likely-expired" {
                if let Some(context_tokens) = cache.context_tokens {
                    lines = lines.child(
                        text(format!(
                            "The next request may reprocess about {} tokens.",
                            crate::context_window::format_tokens(Some(context_tokens)),
                        ))
                            .font(type_::body())
                            .color(t.muted_foreground)
                            .w(content_width)
                            .wrap(),
                    );
                }
            }
            if let Some(request) = cache.last_request.as_ref() {
                lines = lines
                    .child(cache_token_row(
                        "read",
                        "Last request · cache read",
                        request.cache_read_input_tokens,
                        content_width,
                        t,
                    ))
                    .child(cache_token_row(
                        "written",
                        "Cache written",
                        request.cache_creation_input_tokens,
                        content_width,
                        t,
                    ))
                    .child(cache_token_row(
                        "outside",
                        "Input outside cache",
                        request.input_tokens,
                        content_width,
                        t,
                    ));
            }
        } else {
            lines = lines.child(
                text("Cache lifetime is unavailable.")
                    .font(type_::body())
                    .color(t.muted_foreground),
            );
        }
        lines = lines.child(
            text("Cache state is estimated. It does not measure your plan's remaining usage.")
                .font(type_::body())
                .color(t.muted_foreground)
                .w(content_width)
                .wrap(),
        );
    }

    if let Some(action) = composer_compact_action(s) {
        let disabled = action.disabled_reason.is_some() || action.submitting;
        let label = if action.submitting {
            "Starting compaction..."
        } else {
            "Compact now"
        };
        let compact_thread_id = action.thread_id.clone();
        let compact_width = content_width.min(288.0);
        lines = lines.child(
            el().key("context-meter-compact-section")
                .w(compact_width)
                .child(
                    col()
                        .key("context-meter-compact-section-lines")
                        .gap(6.0)
                        .child(
                            el().key("context-meter-compact-divider")
                                .h(1.0)
                                .w(compact_width)
                                .fill(t.border),
                        )
                        .child(
                            crate::motion::interactive_button(
                                el().key("context-meter-compact-button")
                                    .role("button")
                                    .label(label)
                                    .focusable(!disabled)
                                    .press_on_return()
                                    .focus_ring(2.0, 1.0, t.accent_orange)
                                    .px(10.0)
                                    .py(5.0)
                                    .radius(8.0)
                                    .border(1.0, t.input_border)
                                    .child(
                                        text(label)
                                            .font(type_::ui_sm())
                                            .color(t.foreground),
                                    ),
                                t.button_secondary_hover,
                            )
                            .opacity(if disabled { 0.64 } else { 1.0 })
                            .disabled(disabled)
                            .on_press(move |s: &mut ShellState| {
                                if composer_compact_action(s)
                                    .is_none_or(|action| action.disabled_reason.is_some() || action.submitting)
                                {
                                    return;
                                }
                                s.claude_compact_submitting_thread_id = compact_thread_id.clone();
                                crate::commands::send(crate::commands::ShellCommand::CompactThread(
                                    compact_thread_id.clone(),
                                ));
                            }),
                        )
                        .child(
                            text(action.disabled_reason.unwrap_or(
                                "Compaction processes this conversation and consumes usage. Later turns use its summary.",
                            ))
                                .font(type_::body())
                                .color(t.muted_foreground)
                                .w(compact_width)
                                .wrap(),
                        ),
                ),
        );
    }

    let panel = el().key("context-meter-tooltip")
        .w(width)
        .px(12.0)
        .py(8.0)
        .child(lines);
    rune_kit::popover::anchored(
        k,
        rune_kit::popover::raised(k, panel, 6.0),
        "context-meter",
        rune_kit::Placement::TopEnd,
        4.0,
    )
    .on_hover_change(|s: &mut ShellState, inside: bool, _tx| {
        s.context_meter_tooltip_hovered = inside;
        if inside {
            s.context_meter_close_due_clock = 0.0;
        } else if s.context_meter_opened_by_hover && !s.context_meter_trigger_hovered {
            close_context_meter_tooltip(s);
        }
    })
    .on_escape(|s: &mut ShellState, _tx: &mut rune::Tx| close_context_meter_tooltip(s))
}

fn plus_button(t: &Synara) -> El {
    crate::motion::interactive_button(
        el().key("composer-plus")
            .role("button")
            .label("Add attachment")
            .size(28.0, 28.0)
            .radius(9999.0)
            .center()
            .fill(t.button_secondary_hover)
            .child(rune::icon(&rune_theme_opencode::icons::PLUS, 13.0).color(t.muted_foreground)),
        t.chip_fill,
    )
    .on_press(|s: &mut ShellState| {
        s.extras_menu_open = !s.extras_menu_open;
    })
}

fn input_editor(s: &ShellState, t: &Synara, placeholder: &str, min_lines: usize, max_lines: usize) -> El {
    let placeholder_color = if s.ui_dark_theme() {
        crate::theme::c("#666666")
    } else {
        t.muted_foreground
    };
    if crate::design_canvas::chrome::chat_active(s) {
        let field = text_input(&s.canvas.prompt, type_::body())
            .key("prompt")
            .label("Canvas message")
            .w_full()
            .disabled(s.canvas.read_only || s.canvas.sending)
            .placeholder(placeholder, placeholder_color)
            .on_edit(|s: &mut ShellState| &mut s.canvas.prompt)
            .on_submit(|s: &mut ShellState, _| crate::commands::canvas_chat::submit(s));
        return rune::auto_grow(field, min_lines, max_lines).grow(1.0);
    }
    let suggestion = crate::predictions::visible(s);
    let field = text_input(&s.prompt, type_::body())
        .key("prompt")
        .label("Message composer")
        .focusable(true)
        .focus_on_press()
        .w_full()
        .placeholder(suggestion.unwrap_or(placeholder), placeholder_color)
        .on_edit(|s: &mut ShellState| &mut s.prompt)
        .on_input_change(|s: &mut ShellState, _tx: &mut rune::Tx| {
            #[cfg(target_os = "macos")]
            s.appsnap.interact(s.selected_thread.clone());
            crate::composer::sync_composer_menu_highlight(s);
        })
        .on_input_key(|s: &mut ShellState, ev: &rune::KeyEvent, _tx: &mut rune::Tx| {
            crate::composer::handle_composer_input_key(s, ev)
        })
        .on_submit(|s: &mut ShellState, _tx| match composer_submit_intent(s) {
            _ if s.voice.is_some() => voice::stop(s, s.general.voice_enter == "send"),
            ComposerSubmitIntent::Send => send_draft(s, false),
            ComposerSubmitIntent::Resume => {
                crate::commands::send(crate::commands::ShellCommand::ResumeTurn);
            }
            ComposerSubmitIntent::None => {}
        });
    let editor = rune::auto_grow(field, min_lines, max_lines).grow(1.0);
    if let Some(suggestion) = suggestion {
        editor.max_w(measure_text_width(suggestion, type_::body()).ceil() + 1.)
    } else {
        editor
    }
}

fn started_runtime_mode_chip(s: &ShellState, t: &Synara) -> El {
    crate::motion::interactive_button(
        row().key("runtime-mode-chip")
            .role("button")
            .label("Runtime mode")
            .px(6.0)
            .py(3.0)
            .radius(7.0)
            .gap(4.0)
            .items_center()
            .child(rune::icon(&crate::central_icons::CI_SHIELD_ALERT, 12.0).color(t.accent_orange))
            .child(text(composer_runtime_mode_label(s).to_string()).font(type_::body()).color(t.accent_orange))
            .child(rune::icon(&CHEVRON_DOWN, 10.0).color(t.accent_orange)),
        t.chip_fill,
    )
    .on_press(|s: &mut ShellState| {
        s.runtime_menu_open = !s.runtime_menu_open;
    })
}

fn started_status_right_controls(s: &ShellState, t: &Synara) -> El {
    let mut right = row().key("strip-right").gap(8.0).items_center()
        .min_w(0.0)
        .shrink()
        .child(
            row().key("composer-model-control")
                .items_center()
                .min_w(0.0)
                .shrink()
                .on_layout_tx(|s: &mut ShellState, rect, tx| {
                    if composer_footer_uses_status_row(s) {
                        note_composer_footer_model_control_right(s, rect);
                        wake_composer_footer_sync(s, tx);
                        tx.read_layout("composer-strip", |s: &mut ShellState, row_rect, tx| {
                            if let Some(row_rect) = row_rect {
                                note_composer_footer_row(s, row_rect, 10.0);
                            }
                            wake_composer_footer_sync(s, tx);
                            tx.live_only();
                        });
                    }
                    tx.live_only();
                })
                .child(model_chip(s, t))
                .child(effort_bars(s, t)),
        );
    if s.surface == "chat"
        && s.selected_thread.is_some()
        && composer_footer_controls_plan(s).show_context_meter
    {
        right = right.child(context_meter(s, t));
    }
    right
}

/// Shared composer attachment chips (`ComposerReferenceAttachments`): upstream
/// renders them above the editor in both the home and started-thread layouts.
fn composer_attachments_row(s: &ShellState, t: &Synara, horizontal_padding: f32) -> El {
    let canvas = crate::design_canvas::chrome::chat_active(s);
    let attachments = if canvas { &s.canvas.attachments } else { &s.attachments };
    if attachments.is_empty() {
        return el().key("composer-attachments-none");
    }
    let mut chips = row()
        .key("composer-attachments")
        .px(horizontal_padding)
        .pb(2.0)
        .gap(6.0)
        .items_center();
    for (i, name) in attachments.iter().enumerate() {
        let nm = name.clone();
        #[cfg(target_os = "macos")]
        let label = s.appsnap.attachment_label(name).unwrap_or_else(|| name.clone());
        #[cfg(not(target_os = "macos"))]
        let label = name.clone();
        let icon = rune::icon(&rune_theme_opencode::icons::FILE_DOCUMENT, 10.0).color(t.muted_foreground);
        #[cfg(target_os = "macos")]
        let icon: El = match s.appsnap.icons.get(name) {
            Some(pixels) => el().w(16.).h(16.).pixels_fit(pixels, rune::SurfaceFit::Fit),
            None => icon.into(),
        };
        chips = chips.child(
            crate::motion::chip_motion(
                crate::motion::interactive_button(
                    row()
                        .key(format!("composer-attach-{i}"))
                        .role("button")
                        .label(format!("Remove {label}"))
                        .px(8.0)
                        .py(3.0)
                        .gap(5.0)
                        .items_center()
                        .radius(9999.0)
                        .border(1.0, t.border)
                        .fill(t.chip_fill)
                        .child(icon)
                        .child(text(label.chars().take(48).collect::<String>()).font(type_::body()).color(t.foreground))
                        .child(
                            text("\u{00d7}".to_string())
                                .font(type_::body())
                                .color(t.muted_foreground),
                        ),
                    t.button_secondary_hover,
                ),
            )
            .focusable(true)
            .press_on_return()
            .on_press(move |s: &mut ShellState| {
                let attachments = if canvas { &mut s.canvas.attachments } else { &mut s.attachments };
                if let Some(pos) = attachments.iter().position(|a| a == &nm) {
                    attachments.remove(pos);
                    #[cfg(target_os = "macos")]
                    if !canvas {
                        crate::appsnap::drafts::forget(&nm);
                        s.appsnap.icons.remove(&nm);
                        s.appsnap.sources.remove(&nm);
                    }
                }
            }),
        );
    }
    chips.into()
}

fn pill_composer(s: &ShellState, t: &Synara) -> El {
    // upstream in-thread composer: ONE card contains both the input pill row and
    // the strip below (runtime mode accent left, model chip right).
    let mut pill = row().key("composer-pill")
        .w_full()
        .min_h(40.0)
        .pl(8.0)
        .pr(6.0)
        .py(5.0)
        .gap(6.0)
        .items_center()
        .fill(t.card)
        .radius(20.0)
        .border(1.0, t.border)
        .child(plus_button(t))
        .child(input_editor(s, t, if s.working { "Ask for follow-up changes" } else { "Do anything in Synara" }, 1, 6));
    // The editor must keep its parent and focus across prediction changes.
    if let Some(suggestion) = crate::predictions::visible(s) {
        pill = pill.child(
            el().key("prediction-tab")
                .role("button")
                .label(format!("Accept suggestion: {suggestion}"))
                .px(5.).py(2.).radius(4.).fill(t.chip_fill)
                .child(text("Tab").font(type_::body()).color(t.muted_foreground))
                .on_press_tx(|s: &mut ShellState, tx| {
                    if crate::predictions::insert(s) {
                        tx.focus("prompt", false);
                    }
                }),
        ).child(el().grow(1.0).on_press_tx(|_: &mut ShellState, tx| tx.focus("prompt", false)));
    }
    let pill = pill.child(voice::controls(s, t));
    let strip: El = if s.composer_footer_status_wrap {
        col().key("composer-strip")
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .py(6.0)
            .gap(4.0)
            .child(
                row().key("composer-strip-leading-line")
                    .w_full()
                    .items_center()
                    .child(started_runtime_mode_chip(s, t)),
            )
            .child(
                row().key("composer-strip-right-line")
                    .w_full()
                    .items_center()
                    .child(el().key("strip-wrap-spacer").grow(1.0))
                    .child(started_status_right_controls(s, t)),
            )
            .into()
    } else {
        row().key("composer-strip")
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .py(6.0)
            .items_center()
            .child(started_runtime_mode_chip(s, t))
            .child(el().key("strip-spacer").grow(1.0))
            .child(started_status_right_controls(s, t))
            .into()
    };
    // upstream: the pill and the strip both live inside one outer surface card
    // (near-white fill, hairline border, large radius); the pill itself is a
    // lighter inset.
    col().key("composer-column")
        .w_full()
        .child(mentions_popover(s, t))
        .child(
            col().key("composer-outer")
                .w_full()
                .on_layout_tx(|s: &mut ShellState, rect, tx| {
                    note_composer_footer_form_width(s, rect, tx);
                })
                .fill(t.composer_outer_fill(s.ui_dark_theme()))
                .border(1.0, t.border)
                .radius(22.0)
                .px(6.0)
                .py(6.0)
                .child(composer_attachments_row(s, t, 6.0))
                .child(row().key("pill-row").child(pill))
                .child(strip),
        )
}

fn home_plus_button(t: &Synara, dark: bool, canvas: bool) -> El {
    crate::motion::interactive_button(
        el().key("composer-plus")
            .role("button")
            .label("Add attachment")
            .size(28.0, 28.0)
            .center()
            .fill(if dark { crate::theme::c("#242424") } else { t.chip_fill })
            .radius(9999.0)
            .child(
                rune::icon(&rune_theme_opencode::icons::PLUS, 13.0)
                    .color(if dark { crate::theme::c("#d4d4d4") } else { t.muted_foreground }),
            ),
        t.button_secondary_hover,
    )
    .on_press(move |s: &mut ShellState| {
        if canvas {
            crate::commands::send(crate::commands::ShellCommand::CanvasPaste(s.canvas.active_work_id.clone()));
        } else {
            s.extras_menu_open = !s.extras_menu_open;
        }
    })
}

fn home_runtime_mode_chip(s: &ShellState, t: &Synara, icon_only: bool) -> El {
    let runtime_color = if s.ui_dark_theme() {
        crate::theme::c("#fe8549")
    } else {
        t.accent_orange
    };
    let mut chip = row().key("runtime-mode-chip")
        .role("button")
        .label("Runtime mode")
        .h(CAPSULE_H)
        .px(if icon_only { 8.0 } else { 10.0 })
        .radius(9999.0)
        .gap(5.0)
        .items_center()
        .child(rune::icon(&crate::central_icons::CI_SHIELD_ALERT, 13.0).color(runtime_color));
    if !icon_only {
        chip = chip
            .child(
                text(composer_runtime_mode_label(s).to_string())
                .font(type_::ui_sm())
                .color(runtime_color),
            )
            .child(
                rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(runtime_color),
            );
    }
    crate::motion::interactive_button(chip, t.chip_fill)
        .on_press(|s: &mut ShellState| {
            s.runtime_menu_open = !s.runtime_menu_open;
        })
}

fn block_composer(s: &ShellState, t: &Synara) -> El {
    // upstream home/empty-state composer: three rows inside the card —
    // project/branch + workspace row, editor row with change-model hint,
    // footer row with + / full-access / model chip / send.
    let canvas = crate::design_canvas::chrome::chat_active(s);
    let attach_row = composer_attachments_row(s, t, 12.0);

    // upstream: the editor row is only the input; "Change model" is the chip's
    // accessibility label, never visible text.
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    let editor = row().key("composer-editor")
        .px(13.0 * density_scale)
        .pt(12.0 * density_scale)
        .pb(6.0 * density_scale)
        .min_h(60.25 * density_scale)
        .items_start()
        .child(input_editor(s, t, "Do anything in Synara", 2, 8));

    let footer_plan = composer_footer_controls_plan(s);
    let relocate_leading = footer_plan.relocate_leading_controls;
    let footer_padding = 7.0 * density_scale;
    let mut leading = row().key("composer-footer-leading")
        .min_w(0.0)
        .grow(1.0)
        .gap(4.0)
        .items_center()
        .on_layout_tx(|s: &mut ShellState, rect, tx| {
            note_composer_footer_leading_width(s, rect);
            wake_composer_footer_sync(s, tx);
            tx.live_only();
        });
    if composer_footer_compact(s) {
        leading = leading.clip_rounded(0.0);
    }
    if !relocate_leading {
        leading = leading
            .child(home_plus_button(t, s.ui_dark_theme(), canvas))
            .child(home_runtime_mode_chip(s, t, false));
    }
    let footer = row().key("composer-footer")
        .w_full()
        .min_w(0.0)
        .px(footer_padding)
        .pt(4.0 * density_scale)
        .pb(7.0 * density_scale)
        .gap(6.0)
        .items_center()
        .child(leading)
        .child(
            row().key("footer-right").gap(8.0).items_center()
                .min_w(0.0)
                .shrink()
                .child(
                    {
                        row().key("composer-model-control")
                            .items_center()
                            .min_w(0.0)
                            .shrink()
                            .child(model_chip(s, t))
                            .child(effort_bars(s, t))
                    },
                )
                .child(voice::controls(s, t)),
        );

    // upstream home composer: a slim project-chip card sits above the input
    // card — folder icon plus "Work in a project" or the picked project and path.
    // upstream: the composer chip targets the active workspace project —
    // pseudo-projects (kind chat/group) never qualify.
    let project = if canvas {
        s.projects.iter().find(|p| Some(&p.id) == s.canvas.project_id.as_ref())
    } else {
        s.draft_project().filter(|p| p.kind == "project")
    };
    let pname = project.map(|p| p.name.clone()).unwrap_or_default();
    let mode_label = if s.draft_mode() == "worktree" { "Worktree" } else { "Local" };
    // Electron COMPOSER_TOOLBAR_CHIP_TRIGGER_CLASS_NAME: borderless capsule triggers
    // (h-7 px-2.5 rounded-full hover:bg-button-secondary-hover, primary foreground text).
    let proj_chip = row().key("composer-projchip")
        .w_full()
        .h(39.0)
        .px(10.0)
        .gap(4.0)
        .items_center()
        .child(if pname.is_empty() {
            el().key("projchip-host-none").w(0.0)
        } else {
            row().key("projchip-host")
                .h(CAPSULE_H)
                .px(10.0)
                .radius(9999.0)
                .gap(5.0)
                .items_center()
                .hover_fill(t.button_secondary_hover)
                .child(text("This computer").font(type_::ui_sm()).color(t.foreground))
                .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(t.muted_foreground))
        })
        .child(
            row().key("projchip-proj")
                .h(CAPSULE_H)
                .px(10.0)
                .radius(9999.0)
                .gap(5.0)
                .items_center()
                .hover_fill(t.button_secondary_hover)
                .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 13.0).color(t.muted_foreground))
                .child(
                    text(if pname.is_empty() { "Work in a project".to_string() } else { pname.clone() })
                        .font(type_::ui_sm())
                        .color(t.foreground),
                )
                .child(if pname.is_empty() {
                    el().key("projchip-no-chevron").w(0.0)
                } else {
                    rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(t.muted_foreground)
                }),
        )
        .child(if pname.is_empty() {
            el().key("projchip-branch-none").w(0.0).into()
        } else {
            row().key("projchip-branch")
                .h(CAPSULE_H)
                .px(10.0)
                .radius(9999.0)
                .gap(5.0)
                .items_center()
                .hover_fill(t.button_secondary_hover)
                .child(text("HEAD").font(type_::mono_caption()).color(t.foreground))
                .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(t.muted_foreground))
                .into()
        })
        .child(el().key("projchip-spacer").grow(1.0))
        .child(if pname.is_empty() {
            el().key("projchip-none").w(0.0).into()
        } else {
            row().key("projchip-mode")
                .role("button")
                .label(format!("Thread mode: {mode_label}"))
                .h(CAPSULE_H)
                .px(10.0)
                .radius(9999.0)
                .gap(5.0)
                .items_center()
                .hover_fill(t.button_secondary_hover)
                .child(rune::icon(&crate::central_icons::CI_CLOCK, 12.0).color(t.muted_foreground))
                .child(text(mode_label.to_string()).font(type_::ui_sm()).color(t.foreground))
                .on_press(|s: &mut ShellState| {
                    s.composer_thread_mode = Some(if s.draft_mode() == "worktree" {
                        "local"
                    } else {
                        "worktree"
                    });
                })
                .into()
        });
    let proj_chip = if canvas {
        row().key("canvas-project").w_full().h(36.0).px(12.0).gap(6.0).items_center()
            .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 13.0).color(t.muted_foreground))
            .child(text(project.map_or("Work in a project", |p| p.name.as_str()).to_owned())
                .font(type_::ui_sm()).color(t.foreground).truncate())
    } else {
        proj_chip
    };
    let outer_fill = if s.ui_dark_theme() {
        t.card
    } else {
        t.composer_outer_fill(false)
    };
    let outer_border = if s.ui_dark_theme() {
        crate::theme::c("#ffffff12")
    } else {
        t.border
    };
    let inner_border = if s.ui_dark_theme() {
        crate::theme::c("#ffffff0e")
    } else {
        t.border
    };
    let relocated_leading = if relocate_leading {
        row().key("composer-relocated-leading")
            .w_full()
            .pt(3.0)
            .pl(5.0)
            .gap(4.0)
            .items_center()
            .child(home_plus_button(t, s.ui_dark_theme(), canvas))
            .child(home_runtime_mode_chip(s, t, true))
            .into()
    } else {
        el().key("composer-relocated-leading-none").w(0.0).h(0.0).into()
    };
    col().key("composer-column")
        .w_full()
        .children((!canvas).then(|| mentions_popover(s, t)))
        .child(
            col().key("composer-outer")
                .w_full()
                .on_layout_tx(|s: &mut ShellState, rect, tx| {
                    note_composer_footer_form_width(s, rect, tx);
                })
                .fill(outer_fill)
                .border(1.0, outer_border)
                .radius(24.2)
                .px(4.0)
                .pb(4.0)
                .child(proj_chip)
                .child(
                    col().key("composer-surface")
                        .w_full()
                        .fill(if s.ui_dark_theme() { t.card } else { crate::theme::c("#ffffff").alpha(0.55) })
                        .border(1.0, inner_border)
                        .radius(19.2)
                        .children(crate::design_canvas::chrome::selection_chip(s, t))
                        .child(attach_row)
                        .child(editor)
                        .child(footer),
                ),
        )
        .child(relocated_leading)
}

pub fn composer(s: &ShellState, t: &Synara) -> El {
    let input = if s.selected_thread.is_some() && !crate::design_canvas::chrome::chat_active(s) {
        pill_composer(s, t)
    } else {
        block_composer(s, t)
    };
    let Some(question) = s.automation_setup.label() else { return input };
    col().key("automation-composer").w_full().gap(8.)
        .child(row().key("automation-setup").w_full().items_center().gap(8.)
            .child(text(question.to_owned()).font(type_::body()).color(t.muted_foreground).grow(1.).wrap())
            .child(el().key("automation-setup-cancel").role("button").label("Cancel automation setup")
                .focusable(true).press_on_return()
                .child(text("Cancel").font(type_::body()).color(t.foreground))
                .on_press(crate::automations::setup::Setup::cancel)))
        .child(input).into()
}

/// Centered wrapper: the composer column fills the available chat pane up to
/// `CHAT_COLUMN_MAX` so split-view docks never clip the composer or right pane.
pub fn composer_wrap(s: &ShellState, t: &Synara) -> El {
    let stack = col()
        .key("composer-wrap-stack")
        .grow(1.0)
        .max_w(chat_column_max(s.appearance_chat_width))
        .min_w(0.0)
        .children((!crate::design_canvas::chrome::chat_active(s)).then(|| crate::cache_review::panel(s, t)))
        .children((!crate::design_canvas::chrome::chat_active(s)).then(|| crate::mods_ui::render_composer_bands(s, t)))
        .child(crate::interactions::panel(s, t).unwrap_or_else(|| composer(s, t)));
    row().key("composer-wrap")
        .w_full()
        .px(20.0 * crate::type_scale::ui_density_scale(s.appearance_density))
        .pt(0.0)
        .pb(16.0)
        .center()
        .child(stack)
}

fn slash_menu_row(
    s: &ShellState,
    t: &Synara,
    item: &ComposerMenuItem,
    index: usize,
    active_index: Option<usize>,
    icons: &[&'static rune::Icon; 8],
) -> El {
    let name = item.label.clone();
    let desc = item.description.clone();
    let cmd = item.insert.clone();
    let trailing = item.trailing.clone();
    let active_bg = if active_index == Some(index) {
        crate::theme::c(if s.ui_dark_theme() { "#ffffff" } else { "#000000" }).alpha(0.08)
    } else {
        Color::TRANSPARENT
    };
    let ic: &'static rune::Icon = match item.kind {
        ComposerMenuItemKind::ProviderNativeCommand => &crate::central_icons::CI_ROBOT,
        ComposerMenuItemKind::Skill => &crate::central_icons::CI_BUILDING_BLOCKS,
        _ => icons[index % icons.len()],
    };
    crate::motion::interactive_row(
        row()
            .key(format!("slash-cmd-{index}"))
            .role("button")
            .label(name.clone())
            .w_full()
            .px(8.0)
            .py(6.0)
            .gap(7.0)
            .radius(7.0)
            .fill(active_bg)
            .items_center()
            .child(rune::icon(ic, 12.0).color(t.muted_foreground))
            .child(text(name).font(type_::body()).color(t.foreground))
            .child(
                el().key(format!("slash-cmd-{index}-desc"))
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        text(desc)
                            .font(type_::mono_caption())
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            )
            .child(text(trailing).font(type_::mono_caption()).color(t.muted_foreground)),
        t.chip_fill,
    )
    .on_press(move |s: &mut ShellState| {
        choose_slash_menu_item(s, &cmd);
    })
}

/// Frosted-glass `/` slash-command popover anchored above the composer surface,
/// matching upstream `composerPickerStyles.ts` (`bg-popover/70` + `backdrop-blur-2xl`).
pub fn slash_overlay(s: &ShellState, t: &Synara, k: &rune_kit::Kit) -> El {
    let trimmed = s.prompt.text.trim_start();
    let trigger = trimmed.starts_with('/') && !trimmed.chars().any(char::is_whitespace);
    let Some(sections) = composer_slash_menu_sections(s) else {
        return el().key(if trigger {
            "slash-popover-empty"
        } else {
            "slash-popover-none"
        });
    };
    let items = sections.items();
    let active_index = resolve_composer_highlight_index(
        s.composer_menu_highlighted_id.as_deref(),
        &items,
    );
    let icons: [&'static rune::Icon; 8] = [
        &crate::central_icons::CI_EXTERNAL,
        &crate::central_icons::CI_FILE_READ,
        &crate::central_icons::CI_UNDO,
        &crate::central_icons::CI_CHECK_CIRCLE,
        &crate::central_icons::CI_SHIELD_ALERT,
        &crate::central_icons::CI_USER,
        &crate::central_icons::CI_ROBOT,
        &crate::central_icons::CI_LOADER,
    ];
    let panel_w = if s.dock_active == "device" { 356.0 } else { 456.0 };
    let mut panel = col()
        .key("slash-popover")
        .w(panel_w)
        .px(6.0)
        .py(6.0)
        .gap(1.0)
        .radius(12.0)
        .fill(crate::theme::c(if s.ui_dark_theme() { "#18181a" } else { "#ffffff" }).alpha(0.74))
        .border(1.0, crate::theme::c(if s.ui_dark_theme() { "#ffffff1a" } else { "#00000018" }));
    let mut row_index = 0usize;
    if !sections.built_in.is_empty() {
        panel = panel.child(
            el().key("slash-section-hdr")
                .px(8.0)
                .pt(3.0)
                .pb(5.0)
                .child(text("Built-in").font(type_::mono_caption()).color(t.muted_foreground)),
        );
        for item in &sections.built_in {
            panel = panel.child(slash_menu_row(
                s,
                t,
                item,
                row_index,
                active_index,
                &icons,
            ));
            row_index += 1;
        }
    }
    if !sections.provider.is_empty() {
        if row_index > 0 {
            panel = panel.child(
                el().key("slash-sep")
                    .w_full()
                    .h(1.0)
                    .mt(3.0)
                    .mb(2.0)
                    .fill(t.border),
            );
        }
        panel = panel.child(
            el().key("slash-provider-hdr")
                .px(8.0)
                .py(3.0)
                .child(text("Provider").font(type_::mono_caption()).color(t.muted_foreground.alpha(0.55))),
        );
        for item in &sections.provider {
            panel = panel.child(slash_menu_row(
                s,
                t,
                item,
                row_index,
                active_index,
                &icons,
            ));
            row_index += 1;
        }
    }
    if !sections.skills.is_empty() {
        if row_index > 0 {
            panel = panel.child(
                el().key("slash-skills-sep")
                    .w_full()
                    .h(1.0)
                    .mt(3.0)
                    .mb(2.0)
                    .fill(t.border),
            );
        }
        panel = panel.child(
            el().key("slash-skills-hdr")
                .px(8.0)
                .py(3.0)
                .child(text("Skills").font(type_::mono_caption()).color(t.muted_foreground.alpha(0.55))),
        );
        for item in &sections.skills {
            panel = panel.child(slash_menu_row(
                s,
                t,
                item,
                row_index,
                active_index,
                &icons,
            ));
            row_index += 1;
        }
    }
    let floating = crate::motion::popover_motion(panel);
    rune_kit::popover::anchored(k, floating, "composer-column", rune_kit::Placement::TopStart, 8.0)
}

/// Silence unused-import warnings during scaffolding.
#[allow(dead_code)]
fn _unused(t: &Synara) -> Color {
    t.input_border
}
