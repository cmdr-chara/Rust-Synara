use crate::{El, Kit, ShellState, col, el, motion, row, text, type_};

fn feedback_categories() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("bug", "Bug", "I ran into a bug"),
        ("session", "Session", "I hit a session problem"),
        ("ui", "UI", "Something looked wrong"),
        ("performance", "Performance", "Synara felt slow"),
        ("idea", "Idea", "I have an idea"),
        ("other", "Other", "I have some feedback"),
    ]
}

pub(super) fn open_feedback_dialog(s: &mut ShellState) {
    s.feedback_open = true;
    s.feedback_category = None;
    s.feedback_input = rune::TextEdit::default();
    s.feedback_details_height = 112.0;
    s.feedback_sending = false;
    s.feedback_focus_pending = true;
}

pub(super) fn close_feedback_dialog(s: &mut ShellState) {
    if s.feedback_sending {
        return;
    }
    s.feedback_open = false;
    s.feedback_focus_pending = false;
}

fn cap_feedback_details(s: &mut ShellState) {
    if s.feedback_input.text.encode_utf16().count() <= 5_000 {
        return;
    }
    // Browser maxLength counts UTF-16 code units, so a surrogate pair consumes two.
    let mut units = 0usize;
    let capped: String = s
        .feedback_input
        .text
        .chars()
        .scan((), |_, ch| {
            let len = ch.len_utf16();
            if units + len <= 5_000 {
                units += len;
                Some(ch)
            } else {
                None
            }
        })
        .collect();
    s.feedback_input.amend_text(capped);
}

fn feedback_string(value: &str) -> serde_json::Value {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::json!(trimmed)
    }
}

fn feedback_model_value(model_selection: &serde_json::Value, key: &str) -> serde_json::Value {
    model_selection
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(feedback_string)
        .unwrap_or(serde_json::Value::Null)
}

fn build_feedback_diagnostics(s: &ShellState) -> serde_json::Value {
    let thread = s
        .selected_thread
        .as_deref()
        .and_then(|id| s.threads.iter().find(|thread| thread.id == id));
    let project = thread.and_then(|thread| {
        s.projects
            .iter()
            .find(|project| project.id == thread.project_id)
    });
    let model_selection = thread
        .map(|thread| &thread.model_selection)
        .unwrap_or(&serde_json::Value::Null);
    let provider = feedback_model_value(model_selection, "provider");
    let provider = if provider.is_null() {
        thread
            .map(|thread| feedback_string(&thread.provider))
            .unwrap_or(serde_json::Value::Null)
    } else {
        provider
    };
    let turn_status = thread
        .map(|thread| thread.turn_status.as_str())
        .unwrap_or("");
    let mut diagnostics = serde_json::json!({
        "provider": provider,
        "model": feedback_model_value(model_selection, "model"),
        "projectKind": project.map(|project| feedback_string(&project.kind)).unwrap_or(serde_json::Value::Null),
        "environmentMode": thread.map(|thread| feedback_string(&thread.env_mode)).unwrap_or(serde_json::Value::Null),
        "runtimeMode": feedback_model_value(model_selection, "runtimeMode"),
        "interactionMode": thread.map(|thread| feedback_string(&thread.interaction_mode)).unwrap_or(serde_json::Value::Null),
        "sessionStatus": thread.map(|thread| feedback_string(&thread.session_status)).unwrap_or(serde_json::Value::Null),
        "latestTurnState": feedback_string(turn_status),
        "messageCount": s.messages.len(),
        "activityCount": s.tools.len(),
        "hasPendingApproval": thread.map(|thread| thread.has_pending_approval).unwrap_or(false),
        "hasPendingUserInput": thread.map(|thread| thread.has_pending_user_input).unwrap_or(false),
        "hasThreadError": thread.map(|thread| thread.has_thread_error).unwrap_or(false),
        "appVersion": concat!(env!("CARGO_PKG_VERSION"), "+rune"),
        "submittedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "userAgent": concat!("SynaraRune/", env!("CARGO_PKG_VERSION")),
        "platform": std::env::consts::OS,
        "language": "en-US",
        "viewport": if s.window_viewport_size[0] > 0.0 && s.window_viewport_size[1] > 0.0 {
            format!("{}x{}", s.window_viewport_size[0].round() as u32, s.window_viewport_size[1].round() as u32)
        } else {
            "unknown".to_string()
        },
    });
    if diagnostics["runtimeMode"].is_null() {
        diagnostics["runtimeMode"] = thread
            .map(|thread| feedback_string(&thread.runtime_mode))
            .unwrap_or(serde_json::Value::Null);
    }
    diagnostics
}

fn feedback_diagnostic_string(diagnostics: &serde_json::Value, key: &str) -> Option<String> {
    diagnostics
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

fn format_feedback_summary(category: Option<&str>, diagnostics: &serde_json::Value) -> String {
    let category_row = category.and_then(|value| {
        feedback_categories()
            .iter()
            .find(|(candidate, _, _)| *candidate == value)
    });
    let lead = category_row
        .map(|(_, _, lead)| *lead)
        .unwrap_or("I have some feedback");
    let app_version = feedback_diagnostic_string(diagnostics, "appVersion").unwrap_or_default();
    let provider = feedback_diagnostic_string(diagnostics, "provider");
    let model = feedback_diagnostic_string(diagnostics, "model");
    let usage_context = match (provider, model) {
        (Some(provider), Some(model)) => format!(", using {provider} with {model}"),
        (Some(provider), None) => format!(", using {provider}"),
        _ => " outside an active chat".to_string(),
    };
    let mut flags = Vec::new();
    if diagnostics["hasThreadError"].as_bool().unwrap_or(false) {
        flags.push("the thread was in an error state");
    }
    if diagnostics["hasPendingApproval"].as_bool().unwrap_or(false) {
        flags.push("an approval was pending");
    }
    if diagnostics["hasPendingUserInput"].as_bool().unwrap_or(false) {
        flags.push("the agent was waiting for input");
    }
    let at_submission = if flags.is_empty() {
        "nothing pending.".to_string()
    } else {
        format!("{}.", flags.join(", "))
    };
    let message_count = diagnostics["messageCount"].as_i64().unwrap_or(0);
    let activity_count = diagnostics["activityCount"].as_i64().unwrap_or(0);
    let platform = feedback_diagnostic_string(diagnostics, "platform").unwrap_or_default();
    let viewport = feedback_diagnostic_string(diagnostics, "viewport").unwrap_or_default();
    let rows: Vec<(&str, Option<String>)> = vec![
        ("Report type", category_row.map(|(_, label, _)| (*label).to_string()).or_else(|| Some("Unspecified".to_string()))),
        ("App version", feedback_diagnostic_string(diagnostics, "appVersion")),
        ("Provider", feedback_diagnostic_string(diagnostics, "provider")),
        ("Model", feedback_diagnostic_string(diagnostics, "model")),
        ("Project kind", feedback_diagnostic_string(diagnostics, "projectKind")),
        ("Environment mode", feedback_diagnostic_string(diagnostics, "environmentMode")),
        ("Runtime mode", feedback_diagnostic_string(diagnostics, "runtimeMode")),
        ("Interaction mode", feedback_diagnostic_string(diagnostics, "interactionMode")),
        ("Session status", feedback_diagnostic_string(diagnostics, "sessionStatus")),
        ("Latest turn state", feedback_diagnostic_string(diagnostics, "latestTurnState")),
        ("Thread size", Some(format!("{message_count} messages, {activity_count} activities"))),
        ("At submission", Some(at_submission)),
        ("Platform", Some(format!("{platform}, viewport {viewport}"))),
        ("Language", feedback_diagnostic_string(diagnostics, "language")),
        ("User agent", feedback_diagnostic_string(diagnostics, "userAgent")),
        ("Submitted at", feedback_diagnostic_string(diagnostics, "submittedAt")),
    ];
    let mut lines = vec![format!("{lead} in Synara {app_version}{usage_context}."), String::new()];
    for (label, value) in rows {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            lines.push(format!("{label}: {value}"));
        }
    }
    lines.join("\n")
}

fn build_feedback_submission(s: &ShellState) -> Option<serde_json::Value> {
    let details = s.feedback_input.text.trim();
    if details.is_empty() {
        return None;
    }
    let category = s.feedback_category.clone();
    let diagnostics = build_feedback_diagnostics(s);
    let summary = format_feedback_summary(category.as_deref(), &diagnostics);
    Some(serde_json::json!({
        "category": category,
        "details": details,
        "summary": summary,
        "diagnostics": diagnostics,
    }))
}

fn submit_feedback_dialog(s: &mut ShellState) {
    if s.feedback_sending {
        return;
    }
    let Some(submission) = build_feedback_submission(s) else {
        return;
    };
    s.feedback_sending = true;
    crate::commands::send(crate::commands::ShellCommand::SubmitFeedback(submission));
}

pub(super) fn feedback_dialog_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.feedback_open {
        return el().key("feedback-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let details_empty = s.feedback_input.text.trim().is_empty();
    let can_submit = !details_empty && !s.feedback_sending;
    let sending = s.feedback_sending;
    let close_label = if sending { "Close unavailable while sending" } else { "Close feedback" };

    let mut categories = row().key("feedback-categories")
        .label("Feedback category")
        .w_full()
        .gap(6.0)
        .items_center();
    for &(value, label, _) in feedback_categories() {
        let selected = s.feedback_category.as_deref() == Some(value);
        let pill_text_color = if selected { k.c.text_base } else { k.c.text_muted };
        categories = categories.child(
            el().key(format!("feedback-category-{value}"))
                .role("button")
                .label(format!("{}{label}", if selected { "Remove category " } else { "Choose category " }))
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .checked(selected)
                .px(12.0)
                .py(5.0)
                .radius(999.0)
                .border(1.0, if selected { k.c.border_strong } else { k.c.border_base })
                .fill(if selected { k.c.layer_02 } else { k.c.layer_01 })
                .disabled(sending)
                .opacity(if sending { 0.45 } else { 1.0 })
                .child(
                    row().key(format!("feedback-category-{value}-inner"))
                        .gap(5.0)
                        .items_center()
                        .child(text(if selected { "−" } else { "+" }).font(type_::body()).color(pill_text_color))
                        .child(text(label).font(type_::body()).color(pill_text_color)),
                )
                .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                    if s.feedback_sending {
                        return;
                    }
                    if s.feedback_category.as_deref() == Some(value) {
                        s.feedback_category = None;
                    } else {
                        s.feedback_category = Some(value.to_string());
                    }
                    // upstream prevents the mouse-down default so the caret stays in the
                    // details textarea; Rune focuses the pill first, so pointer activations
                    // immediately return focus here. Keyboard activation keeps its focus.
                    if tx.press_point().is_some() {
                        tx.focus("feedback-details-input", false);
                    }
                }),
        );
    }

    let details_input = rune::text_input(&s.feedback_input, type_::body())
        .key("feedback-details-input")
        .w_full()
        .h(s.feedback_details_height)
        .label("Feedback details")
        .placeholder("Share details (required)", k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .disabled(sending)
        .on_edit(|s: &mut ShellState| &mut s.feedback_input)
        .on_input_change(|s: &mut ShellState, _tx: &mut rune::Tx| {
            cap_feedback_details(s);
        })
        .on_input_key(|s: &mut ShellState, ev: &rune::KeyEvent, _tx: &mut rune::Tx| {
            if ev.key == rune::Key::Escape {
                close_feedback_dialog(s);
                return true;
            }
            false
        });

    let submit_label = if sending { "Sending…" } else { "Submit" };
    let close_button: El = if sending {
        el().key("feedback-close-hidden").w(0.0).h(0.0)
    } else {
        el().key("feedback-close")
            .role("button")
            .label(close_label)
            .focusable(true)
            .press_on_return()
            .tab_always(true)
            .size(28.0, 28.0)
            .radius(7.0)
            .items_center()
            .justify_center()
            .child(text("×").font(rune::TextStyle::new(17.0, 400.0)).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| close_feedback_dialog(s))
    };
    let submit_content: El = if sending {
        row().key("feedback-submit-content")
            .gap(6.0)
            .items_center()
            .child(motion::spin_stepped(
                rune::icon(&crate::central_icons::CI_LOADING_CIRCLE, 12.0)
                    .color(crate::theme::c("#ffffff")),
            ))
            .child(text(submit_label).font(type_::body()).color(crate::theme::c("#ffffff")))
            .into()
    } else {
        text(submit_label).font(type_::body()).color(crate::theme::c("#ffffff")).into()
    };
    let card = motion::dialog_pop_motion(
        col().key("feedback-card")
            .w(576.0)
            .radius(16.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(24.0)
            .py(20.0)
            .gap(14.0),
    )
        .modal(true, |s: &mut ShellState| close_feedback_dialog(s))
        .child(
            row().key("feedback-header")
                .w_full()
                .items_center()
                .child(
                    text("Share feedback".to_string())
                        .font(rune::TextStyle::new(20.0, 500.0))
                        .color(k.c.text_base),
                )
                .child(el().key("feedback-header-spacer").grow(1.0))
                .child(close_button),
        )
        .child(categories)
        .child(
            el().key("feedback-details-shell")
                .w_full()
                .radius(10.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .px(10.0)
                .py(8.0)
                .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                    if s.feedback_focus_pending {
                        s.feedback_focus_pending = false;
                        tx.focus_when_shown("feedback-details-input", false);
                    }
                })
                .child(details_input)
                .child(
                    el().key("feedback-details-resize")
                        .pin(None, None, Some(0.0), Some(0.0))
                        .size(16.0, 16.0)
                        .cursor(rune::Cursor::ResizeNwse)
                        .on_drag(|s: &mut ShellState, drag: &mut rune::Drag, _tx| {
                            if drag.phase == rune::Phase::Down {
                                drag.data = s.feedback_details_height;
                            }
                            let start = if drag.phase == rune::Phase::Down {
                                s.feedback_details_height
                            } else {
                                drag.data
                            };
                            s.feedback_details_height = (start + drag.dy).clamp(64.0, 360.0);
                        }),
                ),
        )
        .child(
            text("Diagnostics include app version, OS, provider/model, modes, and session state — never prompts, messages, paths, or logs.".to_string())
                .font(type_::body())
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        )
        .child(
            el().key("feedback-submit")
                .role("button")
                .label(submit_label)
                .focusable(can_submit)
                .press_on_return()
                .tab_always(true)
                .w_full()
                .h(36.0)
                .radius(8.0)
                .fill(k.c.text_accent)
                .items_center()
                .justify_center()
                .disabled(!can_submit)
                .opacity(if can_submit { 1.0 } else { 0.45 })
                .child(submit_content)
                .on_press(|s: &mut ShellState| submit_feedback_dialog(s)),
        );

    let x = ((win_w - 576.0) * 0.5).max(16.0);
    let y = ((win_h - 430.0) * 0.32).max(40.0);
    el().key("feedback-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("feedback-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

#[cfg(test)]
mod feedback_tests;
