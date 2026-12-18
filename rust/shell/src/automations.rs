use crate::accounts::provider_enabled;
use crate::{Color, El, Kit, ShellState, col, display_font, el, motion, row, text, type_};

fn open_automation_dialog(s: &mut ShellState) {
    s.automation_dialog_open = true;
}

pub(super) fn list_section_surface(
    key: &str,
    title: &str,
    new_label: &str,
    empty_sidebar: &str,
    sidebar_sections: &[&str],
    main_icon: Option<&'static rune::Icon>,
    main_title: &str,
    main_body: &str,
    main_button: Option<&str>,
    new_action: Option<fn(&mut ShellState)>,
    with_sidebar: bool,
    dark: bool,
    k: &Kit,
) -> El {
    // shared upstream shape: narrow sub-sidebar (title, new-action row, empty list)
    // plus a centered main pane prompting the first action.
    // upstream empty state: glyph inside a thin circle outline, bold title in the
    // base text color, centered wrapping caption, black-pill action button.
    let dark_btn = if dark { "#f5f5f5" } else { "#0e0e0e" };
    let light_btn_text = if dark { "#0e0e0e" } else { "#f5f5f5" };
    let mut main_col = col().key(format!("{key}-main-inner"))
        .items_center()
        .pb(48.0)
        .gap(6.0)
        .child(if let Some(ic) = main_icon {
            // upstream: plain muted glyph, no circle (automations empty state)
            el().key(format!("{key}-icon-plain"))
                .center()
                .child(rune::icon(ic, 32.0).color(k.c.text_muted))
                .into()
        } else {
            el().key(format!("{key}-icon-none")).h(0.0).into()
        })
        .child(el().key(format!("{key}-icon-gap")).h(2.0))
        .child(text(main_title.to_string()).font(type_::ui_lg_semibold()).color(k.c.text_base))
        .child(
            text(main_body.to_string()).font(type_::body()).color(k.c.text_muted).w(320.0).wrap().align(rune::Align::Center),
        );
    if let Some(btn) = main_button {
        let mut button = el().key(format!("{key}-main-btn"))
            .role("button")
            .label(btn)
            .px(12.0)
            .py(5.0)
            .radius(7.0)
            .fill(crate::theme::c(dark_btn))
            .child(
                text(btn.to_string())
                    .font(type_::body())
                    .color(crate::theme::c(light_btn_text)),
            );
        if let Some(action) = new_action {
            button = button.on_press(action);
        }
        main_col = main_col
            .child(el().key(format!("{key}-btn-gap")).h(6.0))
            .child(button);
    }
    row().key(key)
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(if !with_sidebar {
            el().key(format!("{key}-sidebar-none")).w(0.0).into()
        } else {
            col().key(format!("{key}-sidebar"))
                .w(crate::SIDEBAR_WIDTH)
                .h_full()
                .fill(crate::theme::of(dark).sidebar)
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .px(16.0)
                .pt(6.0)
                .gap(8.0)
                .child(
                    row().key(format!("{key}-header"))
                        .w_full()
                        .h(32.0)
                        .items_center()
                        .child(
                            text(title.to_string()).font(crate::display_font(17.0).lh(25.5)).color(k.c.text_base),
                        ),
                )
                .child({
                    let mut new_row = row().key(format!("{key}-new"))
                        .role("button")
                        .label(new_label)
                        .h(28.0)
                        .gap(8.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 12.0).color(k.c.text_base))
                        .child(text(new_label.to_string()).font(type_::body()).color(k.c.text_base));
                    if let Some(action) = new_action {
                        new_row = new_row.on_press(action);
                    }
                    new_row
                })
                .child(el().key(format!("{key}-gap")).h(6.0))
                .child(if empty_sidebar.is_empty() {
                    el().key(format!("{key}-noempty")).h(0.0).into()
                } else {
                    col().key(format!("{key}-empty-wrap"))
                        .w_full()
                        .pt(6.0)
                        .items_center()
                        .child(
                            text(empty_sidebar.to_string()).font(type_::body()).color(k.c.text_muted),
                        )
                        .into()
                })
                .children(sidebar_sections.iter().map(|sec| {
                    el().key(format!("{key}-sec-{sec}"))
                        .w_full()
                        .px(2.0)
                        .pt(8.0)
                        .child(
                            text(sec.to_string()).font(type_::body()).color(k.c.text_muted),
                        )
                        .into()
                })).into()
        })
        .child(
            col().key(format!("{key}-main"))
                .grow(1.0)
                .center()
                .child(main_col),
        )
        .into()
}

fn automation_status_icon<'a>(status: &str, enabled: bool) -> (&'static rune::Icon, &'static str) {
    if !enabled {
        return (&crate::central_icons::CI_PAUSE, "paused");
    }
    match status {
        "running" | "claimed" | "pending" | "waiting-for-approval" => (&crate::central_icons::CI_LOADING_CIRCLE, "running"),
        "succeeded" => (&crate::central_icons::CI_CIRCLE_CHECK, "succeeded"),
        "failed" | "cancelled" | "interrupted" => (&crate::central_icons::CI_EXCLAMATION_CIRCLE, "failed"),
        _ => (&crate::central_icons::CI_CLOCK, "scheduled"),
    }
}

pub(super) fn truncate_chars(text: &str, max: usize) -> String {
    // rune does not ellipsize; overflowing text would spill outside the sidebar
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() { format!("{collected}\u{2026}") } else { collected }
}

fn automation_row_ui(a: &crate::state::AutomationRow, active: bool, k: &Kit) -> El {
    let id = a.id.clone();
    let row_name = a.name.clone();
    let row_prompt = a.prompt.clone();
    let row_unread = a.unread;
    let row_run_id = a.run_id.clone();
    let (icon, icon_kind) = automation_status_icon(&a.status, a.enabled);
    let icon_color = match icon_kind {
        "succeeded" => crate::theme::c("#22c55e"),
        "failed" => crate::theme::c("#f59e0b"),
        "running" => crate::theme::c("#3b82f6"),
        "paused" => k.c.text_muted,
        _ => k.c.text_base,
    };
    let title_color = if a.enabled { k.c.text_base } else { k.c.text_muted };
    let detail_color = if a.enabled { k.c.text_muted } else { k.c.text_faint };
    let icon_el: El = if a.status == "running" {
        motion::spin_stepped(
            el().key(format!("automation-icon-{}", a.id))
                .pt(2.0)
                .child(rune::icon(icon, 16.0).color(icon_color)),
        )
    } else {
        el().key(format!("automation-icon-{}", a.id))
            .pt(2.0)
            .child(rune::icon(icon, 16.0).color(icon_color))
    };
    motion::interactive_row(
        row().key(format!("automation-row-{}", a.id))
            .role("button")
            .label(a.name.clone())
            .w_full()
            .px(8.0)
            .py(6.0)
            .gap(8.0)
            .radius(6.0)
            .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
            .child(icon_el),
        k.c.layer_02,
    )
        .child(
            col().key(format!("automation-copy-{}", a.id))
                .grow(1.0)
                .gap(2.0)
                .child(text(truncate_chars(&a.name, 30)).font(type_::body()).color(title_color))
                .child(text(truncate_chars(&a.detail, 34)).font(type_::ui_sm()).color(detail_color)),
        )
        .child(if a.unread {
            el().key(format!("automation-unread-{}", a.id))
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(k.c.text_accent)
                .into()
        } else {
            el().key(format!("automation-unread-none-{}", a.id)).w(0.0).h(0.0).into()
        })
        .on_press(move |s: &mut ShellState| {
            s.automation_selected = Some(id.clone());
            s.automation_edit_name = rune::TextEdit::new(&row_name);
            s.automation_edit_prompt = rune::TextEdit::new(&row_prompt);
            if row_unread && !row_run_id.is_empty() {
                crate::commands::send(crate::commands::ShellCommand::MarkAutomationRunRead(row_run_id.clone(), false));
            }
        })
        .into()
}

fn automation_detail_row(key: &str, label: &str, value: El, k: &Kit) -> El {
    row().key(format!("automation-detail-row-{key}"))
        .w_full()
        .px(6.0)
        .py(6.0)
        .items_center()
        .child(text(label.to_string()).font(type_::body()).color(k.c.text_muted))
        .child(el().key(format!("automation-detail-row-spacer-{key}")).grow(1.0))
        .child(value)
        .into()
}

fn automation_detail_text(key: &str, label: &str, value: String, muted: bool, k: &Kit) -> El {
    automation_detail_row(
        key,
        label,
        text(value).font(type_::body()).color(if muted { k.c.text_muted } else { k.c.text_base }),
        k,
    )
}

fn automation_detail_group(key: &str, title: &str, rows: Vec<El>, k: &Kit) -> El {
    col().key(format!("automation-group-{key}"))
        .w_full()
        .gap(2.0)
        .child(
            el().key(format!("automation-group-title-{key}"))
                .w_full()
                .px(6.0)
                .pb(4.0)
                .child(text(title.to_string()).font(type_::body()).color(k.c.text_faint)),
        )
        .children(rows)
        .into()
}

fn automation_detail_page(a: &crate::state::AutomationRow, s: &ShellState, dark: bool, k: &Kit) -> El {
    let status_label = if a.enabled { "Active" } else { "Paused" };
    let status_dot = if a.enabled { crate::theme::c("#10b981") } else { crate::theme::c("#f59e0b") };
    let status_value = row().key("automation-status-value")
        .items_center()
        .gap(6.0)
        .child(el().key("automation-status-value-dot").size(7.0, 7.0).radius(4.0).fill(status_dot))
        .child(text(status_label.to_string()).font(type_::body()).color(k.c.text_base))
        .into();
    let project_name = s.projects.iter()
        .find(|p| p.id == a.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "Unknown project".to_string());
    let automation_id = a.id.clone();
    let delete_automation_id = a.id.clone();
    let automation_enabled = a.enabled;
    let run_automation_id = a.id.clone();
    let worktree = match a.worktree_mode.as_str() {
        "local" => "Local",
        "worktree" => "Worktree",
        _ => "Auto",
    };
    let mode = match a.mode.as_str() {
        "heartbeat" => "Heartbeat",
        "dedicated" => "Dedicated thread",
        _ => "Standalone",
    };
    let runtime = match a.runtime_mode.as_str() {
        "full-access" => "Full access",
        _ => "Approval required",
    };
    let status_rows = vec![
        automation_detail_row("status", "Status", status_value, k),
        automation_detail_text("next-run", "Next run", if a.enabled { s.general.run_timestamp(a.next_run_at.as_deref()) } else { "—".into() }, true, k),
        automation_detail_text("last-ran", "Last ran", s.general.run_timestamp(a.last_run_at.as_deref()), true, k),
    ];
    let detail_rows = vec![
        automation_detail_text("runs-in", "Runs in", worktree.to_string(), false, k),
        automation_detail_text("project", "Project", project_name, false, k),
        automation_detail_text("repeats", "Repeats", a.cadence.clone(), false, k),
        automation_detail_text("mode", "Mode", mode.to_string(), false, k),
        automation_detail_text("runtime", "Runtime mode", runtime.to_string(), false, k),
    ];
    let memory_text = if a.memory.trim().is_empty() { "No persistent memory yet.".to_string() } else { a.memory.clone() };
    let memory_box = el().key("automation-memory-box")
        .w_full()
        .px(10.0)
        .py(8.0)
        .radius(6.0)
        .fill(k.c.layer_02)
        .child(text(memory_text).font(type_::ui_sm()).color(k.c.text_muted).w(280.0).wrap())
        .into();
    let status_label = |st: &str| match st {
        "succeeded" => "Completed",
        "failed" => "Failed",
        "cancelled" => "Cancelled",
        "interrupted" => "Interrupted",
        "running" => "Running",
        "claimed" => "Starting",
        "waiting-for-approval" => "Waiting for approval",
        "pending" | "queued" => "Queued",
        _ => "Skipped",
    };
    let mut run_rows: Vec<El> = Vec::new();
    if a.runs.is_empty() {
        run_rows.push(
            el().key("automation-no-runs")
                .w_full()
                .px(6.0)
                .py(4.0)
                .child(text("No runs yet.".to_string()).font(type_::body()).color(k.c.text_muted))
                .into(),
        );
    } else {
        for r in &a.runs {
            let time = s.general.run_timestamp(r.run_at.as_deref());
            let mut summary = if r.summary.is_empty() { time } else { format!("{} · {time}", r.summary) };
            // rune text does not ellipsize; the right panel fits roughly 30 chars at
            // label size once the status prefix and action button are accounted for.
            if summary.chars().count() > 20 {
                summary = summary.chars().take(17).collect::<String>() + "…";
            }
            let live = matches!(r.status.as_str(), "pending" | "queued" | "claimed" | "running" | "waiting-for-approval");
            let rid = r.id.clone();
            let mut row_el = row().key(format!("automation-run-row-{}", r.id))
                .w_full()
                .px(6.0)
                .py(6.0)
                .gap(8.0)
                .items_center()
                .child({
                    let (icon, icon_kind) = automation_status_icon(&r.status, true);
                    let icon_color = match icon_kind {
                        "succeeded" => crate::theme::c("#22c55e"),
                        "failed" => crate::theme::c("#f59e0b"),
                        "running" => crate::theme::c("#3b82f6"),
                        _ => k.c.text_muted,
                    };
                    rune::icon(icon, 15.0).color(icon_color)
                })
                .child(
                    el().key(format!("automation-run-label-{}", r.id)).grow(1.0).child(
                        text(format!("{} · {}", status_label(&r.status), summary)).font(type_::body()).color(k.c.text_base),
                    ),
                );
            if live {
                row_el = row_el.child(
                    el().key(format!("automation-run-cancel-{}", r.id))
                        .role("button")
                        .label("Cancel run")
                        .size(20.0, 20.0)
                        .center()
                        .radius(4.0)
                        .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            let _ = s;
                            crate::commands::send(crate::commands::ShellCommand::CancelAutomationRun(rid.clone()));
                        }),
                );
            } else {
                let toggle_rid = r.id.clone();
                let target_unread = !r.unread;
                let toggle_label = if r.unread { "Read" } else { "Unread" };
                row_el = row_el.child(
                    el().key(format!("automation-run-readtoggle-{}", r.id))
                        .role("button")
                        .label(toggle_label)
                        .px(4.0)
                        .h(20.0)
                        .center()
                        .radius(4.0)
                        .child(text(toggle_label).font(type_::ui_xs()).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            let _ = s;
                            crate::commands::send(crate::commands::ShellCommand::MarkAutomationRunRead(toggle_rid.clone(), target_unread));
                        }),
                );
                let archive_rid = r.id.clone();
                row_el = row_el.child(
                    el().key(format!("automation-run-archive-{}", r.id))
                        .role("button")
                        .label("Archive run")
                        .size(20.0, 20.0)
                        .center()
                        .radius(4.0)
                        .child(rune::icon(&crate::central_icons::CI_ARCHIVE, 13.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            let _ = s;
                            crate::commands::send(crate::commands::ShellCommand::ArchiveAutomationRun(archive_rid.clone()));
                        }),
                );
            }
            let thread_id = r.thread_id.clone();
            if !thread_id.is_empty() {
                row_el = row_el.on_press(move |s: &mut ShellState| {
                    let _ = s;
                    crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id.clone()));
                });
            }
            run_rows.push(row_el.into());
        }
    }

    row().key("automation-detail")
        // rune does not propagate the parent's grow width into nested rows; the
        // default 1200pt window leaves 910pt here after rail + automations sidebar.
        .w(910.0)
        .h_full()
        .child(
            col().key("automation-detail-left")
                .w(590.0)
                .h_full()
                .child(
                    row().key("automation-detail-breadcrumb")
                        .w_full()
                        .h(52.0)
                        .px(16.0)
                        .items_center()
                        .gap(6.0)
                        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                        .child(text("Automations".to_string()).font(type_::body()).color(k.c.text_muted))
                        .child(rune::icon(&crate::central_icons::CI_CHEVRON_RIGHT_SMALL, 14.0).color(k.c.text_muted))
                        .child(text(a.name.clone()).font(type_::label_medium()).color(k.c.text_base)),
                )
                .child(
                    col().key("automation-detail-main")
                        .w_full()
                        .px(32.0)
                        .pt(48.0)
                        .gap(16.0)
                        .child(
                            col().key("automation-detail-heading-fields")
                                .w(526.0)
                                .gap(12.0)
                                .child(
                                    rune::text_input(&s.automation_edit_name, rune::TextStyle::new(24.0, 400.0))
                                        .key("automation-edit-name")
                                        .w(526.0)
                                        .color(k.c.text_base)
                                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                        .placeholder("Automation title", k.c.text_muted)
                                        .on_edit(|s: &mut ShellState| &mut s.automation_edit_name)
                                        .on_submit(|s: &mut ShellState, _tx| {
                                            if let Some(id) = s.automation_selected.clone() {
                                                let name = s.automation_edit_name.text.clone();
                                                let prompt = s.automation_edit_prompt.text.clone();
                                                crate::commands::send(crate::commands::ShellCommand::UpdateAutomationFields(id, name, prompt));
                                            }
                                        })
                                )
                                .child(
                                    rune::text_input(&s.automation_edit_prompt, rune::TextStyle::new(15.0, 400.0))
                                        .key("automation-edit-prompt")
                                        .w(526.0)
                                        .color(k.c.text_muted)
                                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                        .placeholder("Add prompt", k.c.text_muted)
                                        .on_edit(|s: &mut ShellState| &mut s.automation_edit_prompt)
                                        .on_submit(|s: &mut ShellState, _tx| {
                                            if let Some(id) = s.automation_selected.clone() {
                                                let name = s.automation_edit_name.text.clone();
                                                let prompt = s.automation_edit_prompt.text.clone();
                                                crate::commands::send(crate::commands::ShellCommand::UpdateAutomationFields(id, name, prompt));
                                            }
                                        })
                                )
                                .child(text("Run on this computer. Keep Synara running on that computer.".to_string()).font(type_::ui_sm()).color(k.c.text_muted))
                                .child(el().key("automation-save-status-space").h(16.0)),
                        ),
                ),
        )
        .child(
            col().key("automation-detail-right")
                .w(320.0)
                .h_full()
                .child(
                    row().key("automation-detail-actions")
                        .w_full()
                        .h(52.0)
                        .px(16.0)
                        .items_center()
                        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                        .child(el().key("automation-actions-spacer").grow(1.0))
                        .child(
                            el().key("automation-pause-button")
                                .role("button")
                                .label(if a.enabled { "Pause" } else { "Resume" })
                                .size(28.0, 28.0)
                                .center()
                                .radius(6.0)
                                .child(rune::icon(if a.enabled { &crate::central_icons::CI_PAUSE } else { &crate::central_icons::CI_PLAY }, 16.0).color(k.c.text_muted))
                                .on_press(move |s: &mut ShellState| {
                                    let _ = s;
                                    crate::commands::send(crate::commands::ShellCommand::SetAutomationEnabled(automation_id.clone(), !automation_enabled));
                                }),
                        )
                        .child(
                            el().key("automation-delete-button")
                                .role("button")
                                .label("Delete")
                                .size(28.0, 28.0)
                                .center()
                                .radius(6.0)
                                .child(rune::icon(&crate::central_icons::CI_TRASH_CAN_SIMPLE, 16.0).color(k.c.text_muted))
                                .on_press(move |s: &mut ShellState| {
                                    s.automation_delete_confirm = Some(delete_automation_id.clone());
                                }),
                        )
                        .child(
                            row().key("automation-run-now")
                                .role("button")
                                .label("Run now")
                                .px(10.0)
                                .py(5.0)
                                .gap(5.0)
                                .items_center()
                                .radius(7.0)
                                .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                                .child(rune::icon(&crate::central_icons::CI_PLAY, 13.0).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })))
                                .child(text("Run now".to_string()).font(type_::body()).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })))
                                .on_press(move |s: &mut ShellState| {
                                    let _ = s;
                                    crate::commands::send(crate::commands::ShellCommand::RunAutomationNow(run_automation_id.clone()));
                                }),
                        ),
                )
                .child(
                    col().key("automation-detail-panel")
                        .w_full()
                        .grow(1.0)
                        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
                        .px(16.0)
                        .py(32.0)
                        .gap(24.0)
                        .child(automation_detail_group("status", "Status", status_rows, k))
                        .child(automation_detail_group("details", "Details", detail_rows, k))
                        .child(automation_detail_group("memory", "Memory", vec![memory_box], k))
                        .child(automation_detail_group("runs", "Previous runs", run_rows, k)),
                ),
        )
        .into()
}

fn automation_section(label: &str, rows: Vec<El>, k: &Kit) -> El {
    if rows.is_empty() {
        return el().key(format!("automation-section-none-{label}")).w(0.0).h(0.0).into();
    }
    col().key(format!("automation-section-{label}"))
        .w_full()
        .gap(2.0)
        .child(
            el().key(format!("automation-section-label-{label}"))
                .w_full()
                .h(28.0)
                .px(8.0)
                .child(text(label.to_string()).font(type_::body()).color(k.c.text_muted)),
        )
        .children(rows)
        .into()
}

pub(super) fn automations_surface(s: &ShellState, dark: bool, k: &Kit) -> El {
    if s.automations.is_empty() {
        return list_section_surface(
            "automations",
            "Automations",
            "New automation",
            "No automations yet",
            &[],
            Some(&rune_kit::glyphs::CLOCK),
            "Automations",
            "Pick an automation in the panel to see its runs, or schedule a new one.",
            Some("New automation"),
            Some(open_automation_dialog),
            !s.sidebar_hidden,
            dark,
            k,
        );
    }

    let active_rows: Vec<El> = s.automations.iter()
        .filter(|a| a.enabled)
        .map(|a| automation_row_ui(a, s.automation_selected.as_deref() == Some(a.id.as_str()), k))
        .collect();
    let paused_rows: Vec<El> = s.automations.iter()
        .filter(|a| !a.enabled)
        .map(|a| automation_row_ui(a, s.automation_selected.as_deref() == Some(a.id.as_str()), k))
        .collect();

    let selected = s.automation_selected.as_deref()
        .and_then(|id| s.automations.iter().find(|a| a.id == id));
    let main_content: El = if let Some(a) = selected {
        automation_detail_page(a, s, dark, k)
    } else {
        col().key("automations-main-inner")
            .items_center()
            .gap(6.0)
            .child(rune::icon(&rune_kit::glyphs::CLOCK, 30.0).color(k.c.text_muted))
            .child(el().key("automations-icon-gap").h(4.0))
            .child(text("Automations".to_string()).font(type_::title()).color(k.c.text_base))
            .child(
                text("Pick an automation in the panel to see its runs, or schedule a new one.".to_string())
                    .font(type_::body())
                    .color(k.c.text_muted)
                    .w(320.0)
                    .wrap()
                    .align(rune::Align::Center),
            )
            .into()
    };

    row().key("automations")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col().key("automations-sidebar")
                .w(if s.sidebar_hidden { 0.0 } else { crate::SIDEBAR_WIDTH })
                .clip_rounded(0.0)
                .fill(crate::theme::of(dark).sidebar)
                .h_full()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .px(10.0)
                .py(10.0)
                .gap(6.0)
                .child(
                    row().key("automations-header")
                        .w_full()
                        .items_center()
                        .child(
                            row().key("automations-title-row")
                                .gap(4.0)
                                .items_center()
                                .child(text("Automations".to_string()).font(display_font(17.0)).color(k.c.text_base))
                                .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted)),
                        )
                        .child(el().key("automations-header-spacer").grow(1.0))
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 11.0).color(k.c.text_muted)),
                )
                .child(
                    row().key("automations-new")
                        .role("button")
                        .gap(6.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 11.0).color(k.c.text_base))
                        .child(text("New automation".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_dialog_open = true;
                        }),
                )
                .child(el().key("automations-gap").h(6.0))
                .child(automation_section("Active", active_rows, k))
                .child(automation_section("Paused", paused_rows, k)),
        )
        .child(if selected.is_some() {
            col().key("automations-main")
                .grow(1.0)
                .child(main_content)
                .into()
        } else {
            col().key("automations-main")
                .grow(1.0)
                .center()
                .child(main_content)
                .into()
        })
        .into()
}

pub(super) fn automation_dialog_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.automation_dialog_open {
        return el().key("automation-dialog-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let project_name = s.projects.iter()
        .find(|p| p.id == s.automation_project_id)
        .or_else(|| s.projects.first())
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "Project".into());
    let card = motion::dialog_pop_motion(
        col().key("automation-dialog-card")
            .w(768.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    )
        .child(
            row().key("automation-dialog-head")
                .w_full()
                .px(20.0)
                .pt(20.0)
                .items_center()
                .child(
                    rune::text_input(&s.automation_name_input, rune::TextStyle::new(18.0, 500.0))
                        .key("automation-name-input")
                        .grow(1.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("Automation title", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.automation_name_input)
                )
                .child(
                    el().key("automation-dialog-info")
                        .size(28.0, 28.0)
                        .center()
                        .child(rune::icon(&crate::central_icons::CI_CIRCLE_INFO, 16.0).color(k.c.text_muted)),
                )
                .child(
                    el().key("automation-dialog-template")
                        .role("button")
                        .label("Use template")
                        .px(10.0)
                        .py(5.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .child(text("Use template".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_template_menu_open = !s.automation_template_menu_open;
                        }),
                )
                .child(
                    el().key("automation-dialog-close")
                        .role("button")
                        .label("Close")
                        .size(28.0, 28.0)
                        .center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 12.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_dialog_open = false;
                        }),
                ),
        )
        .child(
            col().key("automation-dialog-body")
                .w_full()
                .px(20.0)
                .py(12.0)
                .child(
                    el().key("automation-prompt-area")
                        .w_full()
                        .h(240.0)
                        .child(
                            rune::text_input(&s.automation_prompt_input, type_::body())
                                .key("automation-prompt-input")
                                .w(728.0)
                                .color(k.c.text_base)
                                .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                .placeholder("Add prompt e.g. look for crashes in $sentry", k.c.text_muted)
                                .on_edit(|s: &mut ShellState| &mut s.automation_prompt_input)
                        ),
                ),
        )
        .child(if s.automation_schedule_kind == "cron" {
            col().key("automation-cron-row")
                .w_full()
                .px(20.0)
                .pb(8.0)
                .gap(4.0)
                .child(text("Cron expression".to_string()).font(type_::body()).color(k.c.text_muted))
                .child(
                    rune::text_input(&s.automation_cron_input, type_::body())
                        .key("automation-cron-input")
                        .w(300.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("0 9 * * *", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.automation_cron_input)
                )
                .into()
        } else if s.automation_schedule_kind == "once" {
            col().key("automation-once-row")
                .w_full()
                .px(20.0)
                .pb(8.0)
                .gap(4.0)
                .child(text("Run at".to_string()).font(type_::body()).color(k.c.text_muted))
                .child(
                    rune::text_input(&s.automation_once_input, type_::body())
                        .key("automation-once-input")
                        .w(300.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("YYYY-MM-DD HH:MM", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.automation_once_input)
                )
                .into()
        } else {
            el().key("automation-cron-none").w(0.0).h(0.0).into()
        })
        .child(
            col().key("automation-dialog-runon")
                .w_full()
                .px(20.0)
                .pb(12.0)
                .gap(2.0)
                .child(
                    row().key("automation-dialog-runon-row")
                        .gap(6.0)
                        .child(text("Run on".to_string()).font(type_::ui_sm()).color(k.c.text_muted))
                        .child(text("This computer".to_string()).font(type_::ui_sm()).color(k.c.text_base)),
                )
                .child(text("This computer must stay awake with Synara running. Other computers can be closed.".to_string()).font(type_::ui_sm()).color(k.c.text_muted)),
        )
        .child(
            row().key("automation-dialog-footer")
                .w_full()
                .px(16.0)
                .pb(16.0)
                .pt(4.0)
                .items_center()
                .gaps(6.0, 6.0)
                .flex_wrap()
                .child(
                    row().key("automation-chip-worktree")
                        .role("button")
                        .label("Worktree mode")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_WORKTREE, 12.0).color(k.c.text_muted))
                        .child(text(s.automation_worktree_mode.clone()).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_worktree_menu_open = !s.automation_worktree_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        }),
                )
                .child(
                    row().key("automation-chip-project")
                        .role("button")
                        .label("Project")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 12.0).color(k.c.text_muted))
                        .child(text(project_name).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_project_menu_open = !s.automation_project_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        }),
                )
                .child({
                    let kind_label = match s.automation_schedule_kind.as_str() {
                        "manual" => "Manual",
                        "once" => "Once",
                        "hourly" => "Hourly",
                        "daily" => "Daily",
                        "weekdays" => "Weekdays",
                        "weekly" => "Weekly",
                        "custom" => "Custom",
                        "cron" => "Cron",
                        _ => "Hourly",
                    };
                    row().key("automation-chip-schedule")
                        .role("button")
                        .label("Schedule")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&crate::central_icons::CI_CLOCK, 12.0).color(k.c.text_muted))
                        .child(text(kind_label.to_string()).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_schedule_menu_open = !s.automation_schedule_menu_open;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child(if s.automation_schedule_kind == "weekly" {
                    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
                    let day_label = days[(s.automation_day_of_week.clamp(0, 6)) as usize];
                    row().key("automation-chip-day")
                        .role("button")
                        .label("Day of week")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(text(day_label.to_string()).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_day_menu_open = !s.automation_day_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_model_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                            s.automation_interval_menu_open = false;
                        })
                        .into()
                } else {
                    el().key("automation-chip-day-none").w(0.0).h(0.0).into()
                })
                .child(if s.automation_schedule_kind == "custom" {
                    let interval_label = if s.automation_interval % 3600 == 0 {
                        format!("Every {}h", s.automation_interval / 3600)
                    } else if s.automation_interval % 60 == 0 {
                        format!("Every {}m", s.automation_interval / 60)
                    } else {
                        format!("Every {}s", s.automation_interval)
                    };
                    row().key("automation-chip-interval")
                        .role("button")
                        .label("Interval")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(text(interval_label).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_interval_menu_open = !s.automation_interval_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_model_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                            s.automation_day_menu_open = false;
                        })
                        .into()
                } else {
                    el().key("automation-chip-interval-none").w(0.0).h(0.0).into()
                })
                .child({
                    let model_label = s.automation_model.rsplit('/').next().unwrap_or(&s.automation_model).to_string();
                    row().key("automation-chip-model")
                        .role("button")
                        .label("Model")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 12.0).color(k.c.text_muted))
                        .child(text(model_label).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_model_menu_open = !s.automation_model_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child({
                    let mode_label = match s.automation_mode.as_str() {
                        "heartbeat" => "Heartbeat",
                        "dedicated" => "Dedicated",
                        _ => "Standalone",
                    };
                    row().key("automation-chip-mode")
                        .role("button")
                        .label(mode_label)
                        .size(28.0, 28.0).center().radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::CUBE, 14.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_mode_menu_open = !s.automation_mode_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child({
                    let rt_label = if s.automation_runtime == "full-access" { "Full access" } else { "Approval required" };
                    row().key("automation-chip-runtime")
                        .role("button")
                        .label(rt_label)
                        .size(28.0, 28.0).center().radius(6.0)
                        .child(rune::icon(if s.automation_runtime == "full-access" { &crate::central_icons::CI_SHIELD } else { &crate::central_icons::CI_BRAIN }, 14.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_runtime_menu_open = !s.automation_runtime_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child(el().key("automation-dialog-footer-spacer").grow(1.0))
                .child(
                    el().key("automation-dialog-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("Cancel".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_dialog_open = false;
                        }),
                )
                .child(
                    el().key("automation-dialog-create")
                        .role("button")
                        .label("Create")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                        .child(text("Create".to_string()).font(type_::body()).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })))
                        .on_press(|s: &mut ShellState| {
                            let name = s.automation_name_input.text.clone();
                            let prompt = s.automation_prompt_input.text.clone();
                            let project = if s.automation_project_id.is_empty() {
                                s.projects.first().map(|p| p.id.clone()).unwrap_or_default()
                            } else {
                                s.automation_project_id.clone()
                            };
                            if !name.trim().is_empty() && !project.is_empty() {
                                crate::commands::send(crate::commands::ShellCommand::CreateAutomation(project, name, prompt, s.automation_schedule_kind.clone(), s.automation_worktree_mode.clone(), s.automation_mode.clone(), s.automation_runtime.clone(), s.automation_iterations.clone(), s.automation_model.clone(), s.automation_day_of_week, s.automation_interval, s.automation_cron_input.text.clone(), s.automation_once_input.text.clone()));
                            }
                        }),
                ),
        );
    // upstream modal: dim backdrop + centered card. the 1200x800 offsets are the
    // reference layout; extra window space is split equally on both sides.
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    let mut root = el().key("automation-dialog-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("automation-dialog-pos")
                .pin(Some(216.0 + x_shift), Some(110.0 + y_shift), None, None)
                .child(card),
        );
    if s.automation_schedule_menu_open {
        let kinds: [(&str, &str); 8] = [
            ("manual", "Manual"),
            ("once", "Once"),
            ("hourly", "Hourly"),
            ("daily", "Daily"),
            ("weekdays", "Weekdays"),
            ("weekly", "Weekly"),
            ("custom", "Custom"),
            ("cron", "Cron"),
        ];
        let mut menu = col().key("automation-schedule-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in kinds {
            let selected = s.automation_schedule_kind == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-schedule-{value}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-schedule-label-{value}")).grow(1.0).child(
                            text(label.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-schedule-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_schedule_kind = v.clone();
                        s.automation_schedule_menu_open = false;
                    }),
            );
        }
        // the schedule chip sits in the dialog footer; card is pinned at (216,110) and
        // the footer row lands near y 690, so the menu opens just above it.
        root = root.child(
            el().key("automation-schedule-menu-pos")
                .pin(Some(420.0 + x_shift), Some(266.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_worktree_menu_open {
        let mut menu = col().key("automation-worktree-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for value in ["auto", "worktree", "local"] {
            let selected = s.automation_worktree_mode == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-worktree-{value}"))
                    .role("button")
                    .label(value)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-worktree-label-{value}")).grow(1.0).child(
                            text(value.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-worktree-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_worktree_mode = v.clone();
                        s.automation_worktree_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-worktree-menu-pos")
                .pin(Some(232.0 + x_shift), Some(392.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_project_menu_open {
        let mut menu = col().key("automation-project-menu")
            .w(220.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for proj in &s.projects {
            let selected = s.automation_project_id == proj.id
                || (s.automation_project_id.is_empty() && s.projects.first().map(|p| p.id.clone()) == Some(proj.id.clone()));
            let pid = proj.id.clone();
            let pname = proj.name.clone();
            menu = menu.child(
                row().key(format!("automation-project-{}", proj.id))
                    .role("button")
                    .label(&proj.name)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-project-label-{}", proj.id)).grow(1.0).child(
                            text(pname).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-project-no-{}", proj.id)).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_project_id = pid.clone();
                        s.automation_project_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-project-menu-pos")
                .pin(Some(310.0 + x_shift), Some(392.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_mode_menu_open {
        let mut menu = col().key("automation-mode-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in [("standalone", "Standalone"), ("dedicated", "Dedicated"), ("heartbeat", "Heartbeat")] {
            let selected = s.automation_mode == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-mode-{value}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-mode-label-{value}")).grow(1.0).child(
                            text(label.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-mode-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_mode = v.clone();
                        s.automation_mode_menu_open = false;
                    }),
            );
        }
        menu = menu
            .child(el().key("automation-mode-menu-sep").w_full().h(1.0).my(3.0).fill(k.c.border_base))
            .child(
                text("Max iterations".to_string())
                    .font(type_::mono_caption())
                    .color(k.c.text_faint)
                    .px(10.0)
                    .py(3.0),
            );
        for (value, label) in [("", "Unlimited"), ("10", "10 runs"), ("25", "25 runs"), ("50", "50 runs"), ("100", "100 runs"), ("250", "250 runs")] {
            let selected = s.automation_iterations == value;
            let v = value.to_string();
            let key = if value.is_empty() { "unlimited".to_string() } else { value.to_string() };
            menu = menu.child(
                row().key(format!("automation-iterations-{key}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-iterations-label-{key}")).grow(1.0).child(
                            text(label.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-iterations-no-{key}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_iterations = v.clone();
                        s.automation_mode_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-mode-menu-pos")
                .pin(Some(520.0 + x_shift), Some(392.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_runtime_menu_open {
        let mut menu = col().key("automation-runtime-menu")
            .w(180.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in [("approval-required", "Approval required"), ("full-access", "Full access")] {
            let selected = s.automation_runtime == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-runtime-{value}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-runtime-label-{value}")).grow(1.0).child(
                            text(label.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-runtime-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_runtime = v.clone();
                        s.automation_runtime_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-runtime-menu-pos")
                .pin(Some(610.0 + x_shift), Some(418.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_day_menu_open {
        let days = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        let mut menu = col().key("automation-day-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (i, day) in days.iter().enumerate() {
            let selected = s.automation_day_of_week == i as i32;
            let idx = i as i32;
            menu = menu.child(
                row().key(format!("automation-day-{i}"))
                    .role("button")
                    .label(day.to_string())
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-day-label-{i}")).grow(1.0).child(
                            text(day.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-day-no-{i}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_day_of_week = idx;
                        s.automation_day_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-day-menu-pos")
                .pin(Some(500.0 + x_shift), Some(290.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_interval_menu_open {
        let presets: [(i64, &str); 6] = [
            (300, "Every 5m"),
            (900, "Every 15m"),
            (1800, "Every 30m"),
            (3600, "Every 1h"),
            (7200, "Every 2h"),
            (21600, "Every 6h"),
        ];
        let mut menu = col().key("automation-interval-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (seconds, label) in presets {
            let selected = s.automation_interval == seconds;
            menu = menu.child(
                row().key(format!("automation-interval-{seconds}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-interval-label-{seconds}")).grow(1.0).child(
                            text(label.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-interval-no-{seconds}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_interval = seconds;
                        s.automation_interval_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-interval-menu-pos")
                .pin(Some(520.0 + x_shift), Some(300.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_template_menu_open {
        // verbatim upstream AUTOMATION_TEMPLATES (en locale).
        let templates: [(&str, &str, &str); 3] = [
            ("triage", "Triage new crashes", "Triage crashes"),
            ("deps", "Update dependencies", "Update dependencies"),
            ("standup", "Daily standup summary", "Daily summary"),
        ];
        let prompts: [(&str, &str); 3] = [
            ("triage", "Look for new crashes in $sentry and open a fix PR for the most impactful one."),
            ("deps", "Check for outdated dependencies, bump the safe minor and patch versions, then run the tests."),
            ("standup", "Summarize what changed on the main branch in the last 24 hours as a short standup update."),
        ];
        let mut menu = col().key("automation-template-menu")
            .w(240.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (key, label, name) in templates {
            let prompt = prompts.iter().find(|(k2, _)| *k2 == key).map(|(_, p)| p.to_string()).unwrap_or_default();
            let name_owned = name.to_string();
            menu = menu.child(
                row().key(format!("automation-template-{key}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| {
                        s.automation_name_input = rune::TextEdit::new(&name_owned);
                        s.automation_prompt_input = rune::TextEdit::new(&prompt);
                        s.automation_template_menu_open = false;
                    }),
            );
        }
        // the Use template button sits in the dialog header at the right; menu opens below it.
        root = root.child(
            el().key("automation-template-menu-pos")
                .pin(Some(730.0 + x_shift), Some(190.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_model_menu_open {
        let mut menu = col().key("automation-model-menu")
            .w(240.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for m in s
            .models
            .iter()
            .filter(|model| provider_enabled(s, &model.provider))
            .take(12)
        {
            let selected = s.automation_model == m.slug;
            let slug = m.slug.clone();
            let label = if m.name.is_empty() { m.slug.clone() } else { m.name.clone() };
            menu = menu.child(
                row().key(format!("automation-model-{}", m.slug.replace('/', "-")))
                    .role("button")
                    .label(&label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-model-label-{}", m.slug.replace('/', "-"))).grow(1.0).child(
                            text(label.clone()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-model-no-{}", m.slug.replace('/', "-"))).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_model = slug.clone();
                        s.automation_model_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-model-menu-pos")
                .pin(Some(460.0 + x_shift), Some(170.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_iterations_menu_open {
        let mut menu = col().key("automation-iterations-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in [("", "Unlimited"), ("10", "10 runs"), ("25", "25 runs"), ("50", "50 runs"), ("100", "100 runs"), ("250", "250 runs")] {
            let selected = s.automation_iterations == value;
            let v = value.to_string();
            let key = if value.is_empty() { "unlimited".to_string() } else { value.to_string() };
            menu = menu.child(
                row().key(format!("automation-iterations-{key}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-iterations-label-{key}")).grow(1.0).child(
                            text(label.to_string()).font(type_::body()).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::body()).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-iterations-no-{key}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_iterations = v.clone();
                        s.automation_iterations_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-iterations-menu-pos")
                .pin(Some(760.0 + x_shift), Some(314.0 + y_shift), None, None)
                .child(menu),
        );
    }
    root.into()
}

pub(super) fn automation_delete_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let Some(id) = &s.automation_delete_confirm else {
        return el().key("automation-delete-none").w(0.0).h(0.0).into();
    };
    let dark = s.ui_dark_theme();
    let name = s.automations.iter().find(|a| a.id == *id).map(|a| a.name.clone()).unwrap_or_default();
    let delete_id = id.clone();
    let card = motion::dialog_pop_motion(
        col().key("automation-delete-card")
            .w(400.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(16.0),
    )
        .child(text(format!("Delete \u{201c}{name}\u{201d}?")).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(
            row().key("automation-delete-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("automation-delete-spacer").grow(1.0))
                .child(
                    el().key("automation-delete-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("Cancel".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_delete_confirm = None;
                        }),
                )
                .child(
                    el().key("automation-delete-confirm")
                        .role("button")
                        .label("Delete")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(crate::theme::c("#e5484d"))
                        .child(text("Delete".to_string()).font(type_::body()).color(crate::theme::c("#ffffff")))
                        .on_press(move |s: &mut ShellState| {
                            s.automation_delete_confirm = None;
                            crate::commands::send(crate::commands::ShellCommand::DeleteAutomation(delete_id.clone()));
                        }),
                ),
        );
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    el().key("automation-delete-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("automation-delete-pos")
                .pin(Some(400.0 + x_shift), Some(320.0 + y_shift), None, None)
                .child(card),
        )
        .into()
}
