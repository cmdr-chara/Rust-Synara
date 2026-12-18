use crate::{El, Kit, ShellState, col, el, motion, row, state, text, type_};
use crate::transcript_view::user_bubble_fill;

pub(super) fn dock_width(s: &ShellState, body_width: f32) -> f32 {
    if !matches!(s.surface.as_str(), "chat" | "synbot")
        || (!s.dock_chooser_open && s.dock_panes.is_empty())
    {
        return 0.0;
    }
    let sidebar = if !s.sidebar_hidden { crate::SIDEBAR_WIDTH } else { 0.0 };
    let available = (body_width - sidebar - crate::FRAME_INSET).max(0.0);
    if s.dock_active == "device" {
        (38.0_f32 * 16.0).min((available - 320.0).max(available * 0.5))
    } else {
        (available * 0.5).ceil()
    }
}

pub(super) fn dock_panel(s: &ShellState, k: &Kit, dock_w: f32) -> El {
    if s.dock_panes.is_empty() {
        return dock_chooser(s, k, dock_w);
    }
    // upstream right dock: a tab strip of open panes over the active pane body.
    let (dock_thread, dock_terminal) = s.dock_terminal_key();
    let dock_output = s.terminal_output_for(&dock_thread, &dock_terminal);
    let dock_terminal_running = s.terminal_key_running(&dock_thread, &dock_terminal);
    let mut tabs = row().key("dock-tabs")
        .w_full()
        .px(8.0)
        .h(crate::HEADER_HEIGHT)
        .gap(4.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base);
    for pane in &s.dock_panes {
        let active = s.dock_active == *pane;
        let pname = pane.clone();
        let label = dock_pane_label(pane);
        let mut tab_row = row().key(format!("dock-tab-{pane}"))
            .role("button")
            .label(label)
            .px(8.0)
            .py(4.0)
            .gap(5.0)
            .items_center()
            .justify_center()
            .radius(6.0);
        if pane == "terminal" && dock_terminal_running {
            tab_row = tab_row.child(motion::terminal_pulse(
                el().key("dock-term-running-dot")
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(crate::theme::c("#22c55e")),
            ));
        }
        let mut tab = motion::interactive_row(
            tab_row.child(
                text(label.to_string())
                    .font(type_::body())
                    .color(if active { k.c.text_base } else { k.c.text_muted }),
            ),
            k.c.layer_02,
        );
        if active {
            tab = tab.fill(k.c.layer_02);
        }
        tabs = tabs.child(tab.on_press(move |s: &mut ShellState| {
            s.dock_active = pname.clone();
            if pname == "terminal" {
                let (thread_id, terminal_id) = s.dock_terminal_key();
                if !s.terminal_key_running(&thread_id, &terminal_id) {
                    crate::commands::send(crate::commands::ShellCommand::TerminalOpen(false));
                }
            }
            if pname == "sidechat" {
                open_latest_sidechat_for_thread(s);
            }
        }));
    }
    tabs = tabs.child(el().key("dock-tabs-spacer").grow(1.0)).child(
        el().key("dock-add")
            .role("button")
            .label("Add panel")
            .px(6.0)
            .py(3.0)
            .radius(5.0)
            .child(text("+".to_string()).font(type_::body()).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| {
                // cycle through panes not yet open, matching upstream add-panel order.
                for cand in ["terminal", "browser", "mods", "explorer", "sidechat", "device"] {
                    if !s.dock_panes.iter().any(|p| p == cand) {
                        s.dock_panes.push(cand.to_string());
                        s.dock_active = cand.to_string();
                        if cand == "terminal" {
                            let (thread_id, terminal_id) = s.dock_terminal_key();
                            if !s.terminal_key_running(&thread_id, &terminal_id) {
                                crate::commands::send(crate::commands::ShellCommand::TerminalOpen(false));
                            }
                        }
                        if cand == "sidechat" {
                            open_latest_sidechat_for_thread(s);
                        }
                        break;
                    }
                }
            }),
    ).child(
        el().key("dock-close")
            .role("button")
            .label("Close panel")
            .px(6.0)
            .py(3.0)
            .radius(5.0)
            .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| {
                let active = s.dock_active.clone();
                s.dock_panes.retain(|p| p != &active);
                s.dock_active = s.dock_panes.last().cloned().unwrap_or_default();
            }),
    );
    let dock_bg = crate::theme::of(s.ui_dark_theme()).chrome;
    col().key("dock")
        .w(dock_w)
        .h_full()
        .fill(dock_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(tabs)
        .child(if crate::design_canvas::chrome::docked(s) {
            crate::design_canvas::chrome::dock(s, k, dock_w)
        } else {
            dock_pane_body(&s.dock_active, k, dock_terminal_running, dock_output, s, &dock_thread, &dock_terminal)
        })
        .into()
}

fn dock_chooser(s: &ShellState, k: &Kit, width: f32) -> El {
    use crate::central_icons::*;
    let mut choices = col().key("dock-choices")
        .w((width - 32.0).clamp(1.0, 384.0))
        .gap(6.0);
    for (pane, icon) in [
        ("terminal", &rune_theme_opencode::icons::TERMINAL),
        ("browser", &CI_GLOBE),
        ("explorer", &rune_theme_opencode::icons::FOLDER),
        ("diff", &CI_BRANCH_SIMPLE),
        ("sidechat", &CI_CHAT_BUBBLES),
        ("device", &CI_COMPUTER_USE),
        ("canvas", &CI_COLOR_PALETTE),
    ] {
        if pane == "canvas" && !crate::design_canvas::chrome::linked_chat(s) {
            continue;
        }
        let label = dock_pane_label(pane);
        choices = choices.child(
            row().key(format!("dock-open-{pane}"))
                .role("button")
                .label(format!("Open {label}"))
                .w_full()
                .h(40.0)
                .items_center()
                .px(16.0)
                .gap(12.0)
                .radius(14.0)
                .fill(k.c.layer_01)
                .hover_fill(k.c.layer_02)
                .child(rune::icon(icon, 16.0).color(k.c.text_muted))
                .child(text(label).font(type_::ui_lg_regular()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| toggle_dock_pane(s, pane)),
        );
    }
    col().key("dock")
        .w(width)
        .h_full()
        .fill(k.c.bg_base)
        .pl(1.0)
        .center()
        .child(choices)
        .into()
}

fn dock_pane_label(kind: &str) -> &'static str {
    match kind {
        "canvas" => "Synara Design",
        "terminal" => "Terminal",
        "browser" => "Browser",
        "mods" => "Mods",
        "diff" => "Changes",
        "explorer" => "Files",
        "sidechat" => "Side chats",
        "device" => "iOS Simulator",
        _ => "Panel",
    }
}

fn open_latest_sidechat_for_thread(s: &mut ShellState) {
    let Some(selected) = s.selected_thread.clone() else {
        return;
    };
    if !s.sidechat_thread_id.is_empty()
        && s.threads.iter().any(|t| {
            t.id == s.sidechat_thread_id
                && t.sidechat_source_thread_id == selected
                && t.sidechat_expired_at.is_empty()
        })
    {
        return;
    }
    let next = s
        .threads
        .iter()
        .rev()
        .find(|t| t.sidechat_source_thread_id == selected && t.sidechat_expired_at.is_empty())
        .map(|t| t.id.clone());
    if let Some(tid) = next {
        s.sidechat_thread_id = tid.clone();
        crate::commands::send(crate::commands::ShellCommand::OpenSidechat(tid));
    } else if !s.sidechat_creating {
        crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
    }
}

pub(super) fn toggle_dock_pane(s: &mut ShellState, pane: &str) {
    s.dock_chooser_open = false;
    if let Some(at) = s.dock_panes.iter().position(|open| open == pane) {
        s.dock_panes.remove(at);
        if s.dock_active == pane {
            s.dock_active = s.dock_panes.last().cloned().unwrap_or_default();
        }
        return;
    }
    s.dock_panes.push(pane.to_string());
    s.dock_active = pane.to_string();
    if pane == "terminal" {
        let (thread_id, terminal_id) = s.dock_terminal_key();
        if !s.terminal_key_running(&thread_id, &terminal_id) {
            crate::commands::send(crate::commands::ShellCommand::TerminalOpen(false));
        }
    }
    if pane == "sidechat" {
        open_latest_sidechat_for_thread(s);
    }
}

pub(super) fn compact_message(s: &ShellState, k: &Kit, m: &crate::state::MessageRow, key: String) -> El {
    if m.role == "user" {
            col().key(key.clone())
                .w_full()
                .items_end()
                .child(
                    el().key(format!("{key}-bubble"))
                        .max_w(330.0)
                        .min_w(0.0)
                        .fill(user_bubble_fill(s.ui_dark_theme()))
                        .radius(if m.body.contains('\n') || m.body.chars().count() > 48 { 16.0 } else { 20.0 })
                        .px(12.0)
                        .py(8.0)
                        .child(text(m.body.clone()).font(type_::body()).color(k.c.text_base).wrap().max_w(310.0)),
                )
    } else {
            col().key(key.clone())
                .w_full()
                .min_w(0.0)
                .child(crate::visuals::render_assistant_content(&m.body, &s.visuals, &key, s, k))
    }
}

fn dock_sidechat(s: &ShellState, k: &Kit) -> El {
    let Some(selected) = s.selected_thread.clone() else {
        return dock_empty(
            "sidechat",
            "No thread open",
            "Open a thread before starting a side chat.",
            k,
        );
    };
    let sidechats: Vec<state::ThreadRowLite> = s
        .threads
        .iter()
        .filter(|t| t.sidechat_source_thread_id == selected)
        .map(|t| state::ThreadRowLite {
            id: t.id.clone(),
            title: t.title.clone(),
            preview: t.preview.clone(),
            expired: !t.sidechat_expired_at.is_empty(),
            running: matches!(t.turn_status.as_str(), "running" | "in-progress" | "inProgress" | "streaming" | "started"),
        })
        .collect();
    let active = s
        .threads
        .iter()
        .find(|t| t.id == s.sidechat_thread_id)
        .map(|t| state::ThreadRowLite {
            id: t.id.clone(),
            title: t.title.clone(),
            preview: t.preview.clone(),
            expired: !t.sidechat_expired_at.is_empty(),
            running: matches!(t.turn_status.as_str(), "running" | "in-progress" | "inProgress" | "streaming" | "started"),
        });

    let new_label = if s.sidechat_creating { "Starting…" } else { "New" };
    let header = row().key("sidechat-header")
        .w_full()
        .h(36.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(if s.sidechat_thread_id.is_empty() {
            el().key("sidechat-back-empty").w(0.0).into()
        } else {
            el().key("sidechat-back")
                .role("button")
                .label("Back to side chats")
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(text("‹".to_string()).font(type_::title()).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    s.sidechat_thread_id.clear();
                    crate::commands::sync_thread_streams(s);
                    s.sidechat_messages.clear();
                    s.sidechat_loading = false;
                })
                .into()
        })
        .child(
            el().key("sidechat-title-wrap").grow(1.0).min_w(0.0).child(
                text(if let Some(active) = &active { active.title.clone() } else { "Side chats".to_string() })
                    .font(type_::body())
                    .color(k.c.text_base)
                    .truncate(),
            ),
        )
        .child(
            el().key("sidechat-new")
                .role("button")
                .label("Start side chat")
                .px(8.0)
                .py(4.0)
                .radius(6.0)
                .fill(k.c.layer_02)
                .hover_fill(k.c.layer_03)
                .child(text(new_label.to_string()).font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    if !s.sidechat_creating {
                        crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
                    }
                }),
        );

    if s.sidechat_thread_id.is_empty() {
        let mut body = col().key("sidechat-list").w_full().py(6.0).px(6.0).gap(4.0);
        if sidechats.is_empty() {
            body = body.child(
                col().key("sidechat-empty-copy")
                    .w_full()
                    .center()
                    .gap(6.0)
                    .py(34.0)
                    .child(text("No side chats yet").font(type_::title()).color(k.c.text_base))
                    .child(
                        text("Ask quick questions alongside this thread without losing its main conversation.")
                            .font(type_::body())
                            .color(k.c.text_muted)
                            .wrap()
                            .max_w(300.0),
                    )
                    .child(
                        el().key("sidechat-empty-start")
                            .role("button")
                            .label("Start side chat")
                            .px(12.0)
                            .py(6.0)
                            .radius(8.0)
                            .fill(k.c.layer_02)
                            .hover_fill(k.c.layer_03)
                            .child(text("Start side chat".to_string()).font(type_::body()).color(k.c.text_base))
                            .on_press(|_s: &mut ShellState| {
                                crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
                            }),
                    ),
            );
        } else {
            for sc in sidechats {
                let tid = sc.id.clone();
                let status = if sc.expired { "Expired" } else if sc.running { "Running" } else { "" };
                body = body.child(
                    crate::motion::interactive_row(
                        row().key(format!("sidechat-row-{}", sc.id))
                            .role("button")
                            .label(format!("Open {}", sc.title))
                            .w_full()
                            .px(8.0)
                            .py(7.0)
                            .gap(8.0)
                            .items_center()
                            .radius(8.0)
                            .child(
                                col().key(format!("sidechat-row-copy-{}", sc.id))
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(1.0)
                                    .child(text(sc.title.clone()).font(type_::body()).color(k.c.text_base).truncate())
                                    .child(text(if sc.preview.is_empty() { "No replies yet".to_string() } else { sc.preview.clone() }).font(type_::mono_caption()).color(k.c.text_muted).truncate()),
                            )
                            .child(text(status.to_string()).font(type_::mono_caption()).color(if sc.expired { k.c.text_faint } else { crate::theme::c("#0ea5e9") })),
                        k.c.layer_02,
                    )
                    .on_press(move |s: &mut ShellState| {
                        s.sidechat_thread_id = tid.clone();
                        crate::commands::send(crate::commands::ShellCommand::OpenSidechat(tid.clone()));
                    }),
                );
            }
        }
        return col().key("dock-sidechat")
            .w_full()
            .h_full()
            .child(header)
            .child(
                el().key("sidechat-list-scroll")
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(rune::ScrollSpec::default())
                    .child(body),
            )
            .into();
    }

    let mut messages = col().key("sidechat-messages").w_full().px(10.0).py(10.0).gap(14.0);
    if s.sidechat_loading && s.sidechat_messages.is_empty() {
        messages = messages.child(
            text("Loading side chat…".to_string()).font(type_::body()).color(k.c.text_muted),
        );
    } else if s.sidechat_messages.is_empty() {
        messages = messages.child(
            text("Ask a quick question about this thread.")
                .font(type_::body())
                .color(k.c.text_muted)
                .wrap(),
        );
    }
    for (i, m) in s.sidechat_messages.iter().enumerate() {
        messages = messages.child(compact_message(s, k, m, format!("sidechat-msg-{i}")));
    }
    if active.as_ref().is_some_and(|a| a.running) {
        messages = messages.child(
            crate::motion::thinking_shimmer(
                text("Thinking").font(type_::body()).color(k.c.text_muted),
            ),
        );
    }

    let expired = active.as_ref().is_some_and(|a| a.expired);
    let composer = if expired {
        col().key("sidechat-expired-composer")
            .w_full()
            .px(10.0)
            .py(10.0)
            .gap(8.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
            .child(
                text("This side chat expired after a period of inactivity.")
                    .font(type_::body())
                    .color(k.c.text_muted)
                    .wrap(),
            )
            .child(
                el().key("sidechat-expired-new")
                    .role("button")
                    .label("Start a new side chat")
                    .px(10.0)
                    .py(5.0)
                    .radius(7.0)
                    .fill(k.c.layer_02)
                    .hover_fill(k.c.layer_03)
                    .child(text("Start a new side chat".to_string()).font(type_::body()).color(k.c.text_base))
                    .on_press(|_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
                    }),
            )
            .into()
    } else {
        row().key("sidechat-composer")
            .w_full()
            .px(8.0)
            .py(8.0)
            .gap(6.0)
            .items_end()
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
            .child(
                rune::auto_grow(
                    rune::text_input(&s.sidechat_input, type_::body())
                        .key("sidechat-input")
                        .label("Side chat composer")
                        .w_full()
                        .placeholder("Ask about this thread…", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.sidechat_input)
                        .on_submit(|s: &mut ShellState, _tx| {
                            let text = s.sidechat_input.text.clone();
                            if !text.trim().is_empty() {
                                s.sidechat_input = rune::TextEdit::new("");
                                crate::commands::send(crate::commands::ShellCommand::SendSidechatMessage(text));
                            }
                        }),
                    1,
                    5,
                ).grow(1.0),
            )
            .child(
                el().key("sidechat-send")
                    .role("button")
                    .label("Send side chat message")
                    .size(28.0, 28.0)
                    .radius(999.0)
                    .center()
                    .fill(if s.sidechat_input.text.trim().is_empty() { k.c.layer_02 } else { k.c.text_base })
                    .child(
                        rune::icon(&rune_theme_opencode::icons::ARROW_UP, 13.0)
                            .color(if s.sidechat_input.text.trim().is_empty() { k.c.text_faint } else { k.c.bg_base }),
                    )
                    .on_press(|s: &mut ShellState| {
                        let text = s.sidechat_input.text.clone();
                        if !text.trim().is_empty() {
                            s.sidechat_input = rune::TextEdit::new("");
                            crate::commands::send(crate::commands::ShellCommand::SendSidechatMessage(text));
                        }
                    }),
            )
            .into()
    };

    col().key("dock-sidechat")
        .w_full()
        .h_full()
        .child(header)
        .child(
            el().key("sidechat-transcript")
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec::stick_bottom())
                .child(messages),
        )
        .child(composer)
        .into()
}

fn dock_pane_body(kind: &str, k: &Kit, active: bool, output: &str, s: &ShellState, thread_id: &str, terminal_id: &str) -> El {
    match kind {
        "mods" => crate::mods_ui::render_mods_dock_pane(s, k),
        "canvas" if s.canvas.unlocked_local || s.billing_access == "granted" => {
            col().key("dock-canvas-library").grow(1.).center().child(
                crate::design_canvas::chrome::library_button(k)
                    .child(text("Synara Design").font(type_::body()).color(k.c.text_base))
            )
        }
        "canvas" => col().key("dock-canvas")
            .grow(1.0)
            .center()
            .child(
                col().key("dock-canvas-inner")
                    .items_center()
                    .gap(6.0)
                    .max_w(300.0)
                    .child(
                        text("Synara Design is part of Synara Alto (Pro)")
                            .font(type_::title())
                            .color(k.c.text_base),
                    )
                    .child(
                        text("Upgrade to create design pages and visual documents in your workspace.")
                            .font(type_::body())
                            .color(k.c.text_muted),
                    )
                    .child(el().key("dock-canvas-gap").h(6.0))
                    .child(
                        el().key("dock-canvas-upgrade")
                            .role("button")
                            .label("Upgrade to Alto (Pro)")
                            .px(12.0)
                            .py(5.0)
                            .radius(7.0)
                            .fill(crate::theme::c("#f5f5f5"))
                            .child(
                                text("Upgrade to Alto (Pro)".to_string())
                                    .font(type_::body())
                                    .color(crate::theme::c("#0e0e0e")),
                            )
                            .on_press(|s: &mut ShellState| {
                                s.surface = "settings".into();
                                s.settings_section = "alto".into();
                                crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                            }),
                    ),
            )
            .into(),
        "terminal" => {
            if !active {
                dock_empty("terminal", "No terminal yet", "Start a terminal from a thread to see it here.", k)
            } else {
                crate::dock_terminal(output, k, s, "dock", thread_id, terminal_id)
            }
        }
        "browser" => dock_browser(s, k),
        "diff" => crate::diff::panel(s,k),
        "explorer" => dock_explorer(s, k),
        "sidechat" => dock_sidechat(s, k),
        "device" => dock_device(s, k),
        other => dock_empty(other, "Panel", "", k),
    }
}

fn normalize_browser_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed.to_string())
    } else if trimmed.starts_with("localhost") || trimmed.starts_with("127.0.0.1") {
        Some(format!("http://{trimmed}"))
    } else if trimmed.contains('.') && !trimmed.contains(' ') {
        Some(format!("https://{trimmed}"))
    } else {
        None
    }
}

fn browser_page_point(x: f32, y: f32, w: f32, h: f32, frame: &rune::Pixels) -> Option<(f64, f64)> {
    let (fw, fh) = frame.size();
    if fw == 0 || fh == 0 || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (w / fw as f32).min(h / fh as f32);
    if scale <= 0.0 {
        return None;
    }
    let drawn_w = fw as f32 * scale;
    let drawn_h = fh as f32 * scale;
    let ox = (w - drawn_w) / 2.0;
    let oy = (h - drawn_h) / 2.0;
    let px = (x - ox) / scale;
    let py = (y - oy) / scale;
    if px < 0.0 || py < 0.0 || px > fw as f32 || py > fh as f32 {
        None
    } else {
        Some((px as f64, py as f64))
    }
}

fn browser_key_command(ev: &rune::KeyEvent) -> Option<crate::commands::ShellCommand> {
    use crate::commands::ShellCommand;
    match &ev.key {
        rune::Key::Text(text) if !ev.is_command_chord() => Some(ShellCommand::BrowserInputText(text.clone())),
        rune::Key::Enter if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Enter")),
        rune::Key::Backspace if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Backspace")),
        rune::Key::Delete if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Delete")),
        rune::Key::Left if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Left")),
        rune::Key::Right if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Right")),
        rune::Key::Up if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Up")),
        rune::Key::Down if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Down")),
        rune::Key::Home if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Home")),
        rune::Key::End if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("End")),
        rune::Key::PageUp if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("PageUp")),
        rune::Key::PageDown if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("PageDown")),
        rune::Key::Tab if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Tab")),
        _ => None,
    }
}

fn dock_browser(s: &ShellState, k: &Kit) -> El {
    let can_back = s.browser_history_idx > 0;
    let can_fwd = !s.browser_history.is_empty() && s.browser_history_idx + 1 < s.browser_history.len();
    let cur_url = s.browser_current_url.clone();
    let cur_url_open = s.browser_current_url.clone();

    let toolbar = row().key("dock-browser-bar")
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(5.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(
            el().key("dock-browser-back")
                .role("button")
                .label("Back")
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("←").font(type_::body()).color(if can_back { k.c.text_base } else { k.c.text_faint }))
                .on_press(|s: &mut ShellState| {
                    if s.browser_history_idx > 0 {
                        s.browser_history_idx -= 1;
                        if let Some(u) = s.browser_history.get(s.browser_history_idx).cloned() {
                            s.browser_current_url = u.clone();
                            s.browser_url_input = rune::TextEdit::new(u.clone());
                            s.browser_status = "Loading…".into();
                            crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(u));
                        }
                    }
                }),
        )
        .child(
            el().key("dock-browser-fwd")
                .role("button")
                .label("Forward")
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("→").font(type_::body()).color(if can_fwd { k.c.text_base } else { k.c.text_faint }))
                .on_press(|s: &mut ShellState| {
                    if s.browser_history_idx + 1 < s.browser_history.len() {
                        s.browser_history_idx += 1;
                        if let Some(u) = s.browser_history.get(s.browser_history_idx).cloned() {
                            s.browser_current_url = u.clone();
                            s.browser_url_input = rune::TextEdit::new(u.clone());
                            s.browser_status = "Loading…".into();
                            crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(u));
                        }
                    }
                }),
        )
        .child(
            el().key("dock-browser-reload")
                .role("button")
                .label("Reload")
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("↻").font(type_::body()).color(k.c.text_muted))
                .on_press(move |s: &mut ShellState| {
                    if !cur_url.is_empty() {
                        s.browser_status = "Loading…".into();
                        crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(cur_url.clone()));
                    }
                }),
        )
        .child(
            row().key("dock-browser-url-wrap")
                .grow(1.0)
                .px(8.0)
                .py(3.0)
                .radius(7.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .items_center()
                .child(
                    rune::text_input(&s.browser_url_input, type_::mono_caption())
                        .key("dock-browser-url-input")
                        .grow(1.0)
                        .placeholder("http://localhost:3000", k.c.text_faint)
                        .color(k.c.text_base)
                        .on_edit(|s: &mut ShellState| &mut s.browser_url_input)
                        .on_submit(|s: &mut ShellState, _tx| {
                            if let Some(url) = normalize_browser_url(&s.browser_url_input.text) {
                                s.browser_current_url = url.clone();
                                s.browser_url_input = rune::TextEdit::new(url.clone());
                                if s.browser_history_idx + 1 < s.browser_history.len() {
                                    s.browser_history.truncate(s.browser_history_idx + 1);
                                }
                                s.browser_history.push(url.clone());
                                s.browser_history_idx = s.browser_history.len().saturating_sub(1);
                                s.browser_status = "Loading…".into();
                                crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(url));
                            }
                        }),
                ),
        )
        .child(
            el().key("dock-browser-open-ext")
                .role("button")
                .label("Open in external browser")
                .px(7.0)
                .py(3.0)
                .radius(6.0)
                .fill(k.c.layer_02)
                .child(text("↗").font(type_::body()).color(k.c.text_base))
                .on_press(move |_s: &mut ShellState| {
                    if !cur_url_open.is_empty() {
                        crate::commands::send(crate::commands::ShellCommand::BrowserOpenNative(cur_url_open.clone()));
                    }
                }),
        );

    let cdp_ok = browserhost_rs::cdp::cdp_available();
    let active_engine_label = if cdp_ok { "Ego Lite" } else { "WKWebView fallback" };
    let engine_bar = row().key("dock-browser-engines")
        .w_full()
        .px(8.0)
        .py(5.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(
            el().key("dock-br-ego-lite")
                .px(8.0)
                .py(2.0)
                .radius(6.0)
                .fill(crate::theme::c("#0169cc").alpha(if s.ui_dark_theme() { 0.20 } else { 0.12 }))
                .border(1.0, crate::theme::c("#0169cc").alpha(0.55))
                .child(
                    text(active_engine_label)
                        .font(type_::mono_caption())
                        .color(k.c.text_base),
                ),
        )
        .child(el().key("dock-br-eng-sp").grow(1.0))
        .child(
            row().key("dock-br-cdp-dot")
                .gap(4.0)
                .items_center()
                .child(
                    el().key("dock-br-cdp-led")
                        .size(6.0, 6.0)
                        .radius(9999.0)
                        .fill(if cdp_ok { crate::theme::c("#22c55e") } else { crate::theme::c("#737373") }),
                )
                .child(
                    text(if cdp_ok { "Obscura headless ready" } else { "WKWebView fallback" })
                        .font(type_::mono_caption())
                        .color(k.c.text_faint),
                ),
        );

    let body: El = if s.browser_current_url.is_empty() {
        let mut presets = row().key("dock-browser-presets").gap(6.0).items_center();
        for preset in ["http://localhost:3000", "http://localhost:5173", "http://localhost:8080"] {
            let u = preset.to_string();
            presets = presets.child(
                el().key(format!("dock-br-pre-{preset}"))
                    .role("button")
                    .label(preset)
                    .px(8.0)
                    .py(4.0)
                    .radius(7.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base)
                    .hover_fill(k.c.layer_02)
                    .child(text(preset.trim_start_matches("http://")).font(type_::mono_caption()).color(k.c.text_muted))
                    .on_press(move |s: &mut ShellState| {
                        s.browser_current_url = u.clone();
                        s.browser_url_input = rune::TextEdit::new(u.clone());
                        s.browser_history.push(u.clone());
                        s.browser_history_idx = s.browser_history.len().saturating_sub(1);
                        s.browser_status = "Loading…".into();
                        crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(u.clone()));
                    }),
            );
        }
        let engine_hint = if cdp_ok {
            "Ego Lite renders interactive pages via Chrome CDP; Obscura runs headless for background agents."
        } else {
            "Chrome CDP unavailable — using WKWebView fallback for page preview."
        };
        col().key("dock-browser-empty")
            .grow(1.0)
            .w_full()
            .center()
            .gap(8.0)
            .px(18.0)
            .child(text("Preview local dev servers or URLs").font(type_::body()).color(k.c.text_base))
            .child(text(engine_hint).font(type_::mono_caption()).color(k.c.text_muted).wrap())
            .child(presets)
            .into()
    } else {
        let viewport: El = if let Some(frame) = s.browser_frame.as_ref() {
            let frame_for_input = frame.clone();
            let frame_for_wheel = frame.clone();
            el().key("dock-browser-cdp-frame")
                .role("application")
                .label("Embedded browser viewport")
                .grow(1.0)
                .w_full()
                .radius(8.0)
                .border(1.0, k.c.border_base)
                .pixels_fit(frame, rune::SurfaceFit::Fit)
                .focusable(true)
                .focus_on_press()
                .on_press(|_s: &mut ShellState| {})
                .on_any_press(move |_s: &mut ShellState, button, p, _tx| {
                    if button != rune::PointerButton::Primary {
                        return;
                    }
                    if let Some((x, y)) = browser_page_point(p.x, p.y, p.w, p.h, &frame_for_input) {
                        crate::commands::send(crate::commands::ShellCommand::BrowserInputClick(x, y));
                    }
                })
                .on_pointer_move_local(|s: &mut ShellState, p, _tx| {
                    s.browser_viewport_size = [p.w, p.h];
                })
                .on_wheel(move |s: &mut ShellState, wheel, _tx| {
                    let [w, h] = s.browser_viewport_size;
                    if w <= 0.0 || h <= 0.0 {
                        return false;
                    }
                    let Some((x, y)) = browser_page_point(wheel.x, wheel.y, w, h, &frame_for_wheel) else {
                        return false;
                    };
                    crate::commands::send(crate::commands::ShellCommand::BrowserInputWheel(x, y, -wheel.dx as f64, -wheel.dy as f64));
                    true
                })
                .on_key(|_s: &mut ShellState, ev, _tx| {
                    if let Some(command) = browser_key_command(ev) {
                        crate::commands::send(command);
                        true
                    } else {
                        false
                    }
                })
                .into()
        } else {
            col().key("dock-browser-preview")
                .grow(1.0)
                .w_full()
                .px(10.0)
                .py(10.0)
                .radius(8.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .scroll(rune::ScrollSpec::default())
                .child(
                    text(if s.browser_preview_text.is_empty() {
                        "Waiting for response…".to_string()
                    } else {
                        s.browser_preview_text.clone()
                    })
                    .font(type_::mono_caption())
                    .color(k.c.text_muted)
                    .wrap(),
                )
                .into()
        };
        col().key("dock-browser-content")
            .grow(1.0)
            .w_full()
            .px(12.0)
            .py(12.0)
            .gap(8.0)
            .child(
                row().key("dock-browser-meta")
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .child(
                        text(if s.browser_title.is_empty() { s.browser_current_url.clone() } else { s.browser_title.clone() })
                            .font(rune::TextStyle::new(13.0, 600.0))
                            .color(k.c.text_base),
                    )
                    .child(el().key("dock-br-sp").grow(1.0))
                    .child(text(s.browser_status.clone()).font(type_::mono_caption()).color(k.c.text_faint)),
            )
            .child(viewport)
            .into()
    };

    col().key("dock-browser")
        .grow(1.0)
        .w_full()
        .h_full()
        .child(toolbar)
        .child(engine_bar)
        .child(body)
        .into()
}

fn explorer_rows(dir: &std::path::Path, depth: usize, expanded: &[String], k: &Kit, rows: &mut Vec<El>, budget: &mut usize) {
    if depth > 4 || *budget == 0 {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|e| (e.file_type().map(|t| t.is_file()).unwrap_or(false), e.file_name()));
    for entry in entries {
        if *budget == 0 {
            return;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        *budget -= 1;
        let path = entry.path();
        let path_key = path.to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let is_open = expanded.iter().any(|p| p == &path_key);
        let indent = 8.0 + depth as f32 * 12.0;
        let key = format!("fx-{path_key}");
        let row = row().key(key)
            .w_full()
            .pl(indent)
            .pr(8.0)
            .py(2.5)
            .gap(5.0)
            .items_center()
            .child(
                rune::icon(
                    if is_dir { &rune_theme_opencode::icons::CHEVRON_DOWN } else { &rune_theme_opencode::icons::FILE_DOCUMENT },
                    if is_dir { 8.0 } else { 10.0 },
                )
                .color(k.c.text_faint),
            )
            .child(
                el().key(format!("fxl-{path_key}")).shrink().child(
                    text(name.clone()).font(type_::mono_caption()).color(k.c.text_base).truncate(),
                ),
            );
        if is_dir {
            let pk = path_key.clone();
            rows.push(
                row.role("button").label(name).on_press(move |s: &mut ShellState| {
                    if let Some(pos) = s.explorer_expanded.iter().position(|p| p == &pk) {
                        s.explorer_expanded.remove(pos);
                    } else {
                        s.explorer_expanded.push(pk.clone());
                    }
                }).into(),
            );
            if is_open {
                explorer_rows(&path, depth + 1, expanded, k, rows, budget);
            }
        } else {
            let pk = path_key.clone();
            rows.push(
                row.role("button")
                    .label(format!("Open {name}"))
                    .hover_fill(k.c.layer_02)
                    .on_press(move |_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::OpenExplorerFile(pk.clone()));
                    })
                    .into(),
            );
        }
    }
}

pub(super) fn explorer_root(s: &ShellState) -> Option<String> {
    let selected = s.threads.iter().find(|t| Some(&t.id) == s.selected_thread.as_ref());
    if let Some(thread) = selected.filter(|t| !t.worktree_path.is_empty()) {
        return Some(thread.worktree_path.clone());
    }
    let project = match selected {
        Some(t) => s.projects.iter().find(|p| p.id == t.project_id),
        None => s.draft_project(),
    };
    project.filter(|p| !p.root.is_empty()).map(|p| p.root.clone())
}

fn dock_explorer_file(s: &ShellState, k: &Kit) -> El {
    let name = std::path::Path::new(&s.explorer_file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(s.explorer_file_path.as_str())
        .to_string();
    let dirty = s.explorer_file_input.text != s.explorer_file_original;
    let save_enabled = dirty && !s.explorer_file_saving && !s.explorer_file_truncated;
    let mut save = el().key("explorer-file-save")
        .role("button")
        .label("Save file").disabled(!save_enabled)
        .px(8.0)
        .py(4.0)
        .radius(6.0)
        .fill(if save_enabled { k.c.text_base } else { k.c.layer_02 })
        .child(
            text(if s.explorer_file_saving { "Saving…" } else { "Save" }.to_string())
                .font(type_::body())
                .color(if save_enabled { k.c.bg_base } else { k.c.text_faint }),
        );
    if save_enabled {
        save = save.on_press(|_s: &mut ShellState| {
            crate::commands::send(crate::commands::ShellCommand::SaveExplorerFile);
        });
    }

    let header = row().key("explorer-file-header")
        .w_full()
        .h(36.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(
            el().key("explorer-file-back")
                .role("button")
                .label("Back to files")
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(text("‹".to_string()).font(type_::title()).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    s.explorer_file_path.clear();
                    s.explorer_file_root.clear();
                    s.explorer_file_input = rune::TextEdit::new("");
                    s.explorer_file_original.clear();
                    s.explorer_file_version.clear();
                    s.explorer_file_loading = false;
                    s.explorer_file_saving = false;
                }),
        )
        .child(
            el().key("explorer-file-title-wrap").grow(1.0).min_w(0.0).child(
                text(name).font(type_::body()).color(k.c.text_base).truncate(),
            ),
        )
        .child(el().key("explorer-commands").role("button").label("Editor commands")
            .px(6.).py(4.).radius(6.).hover_fill(k.c.layer_02)
            .child(text("…").font(type_::body()).color(k.c.text_muted))
            .on_press_tx(|s: &mut ShellState, tx| {
                crate::palette::workspace::command(s,"editor.commands",tx);
            }))
        .child(save);

    let body: El = if s.explorer_file_loading {
        col().key("explorer-file-loading")
            .grow(1.0)
            .center()
            .child(text("Loading file…".to_string()).font(type_::body()).color(k.c.text_muted))
            .into()
    } else {
        let input = rune::text_input(&s.explorer_file_input, type_::mono_caption())
            .key("explorer-file-input")
            .label("File editor")
            .w_full()
            .on_edit(|s: &mut ShellState| &mut s.explorer_file_input)
            .on_submit(|s: &mut ShellState, _tx| {
                s.explorer_file_input.insert("\n");
            });
        col().key("explorer-file-body")
            .grow(1.0)
            .min_h(0.0)
            .child(if s.explorer_file_truncated {
                row().key("explorer-file-truncated")
                    .w_full()
                    .px(10.0)
                    .py(6.0)
                    .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                    .child(
                        text("Large file truncated; saving is disabled.".to_string())
                            .font(type_::mono_caption())
                            .color(k.c.text_muted),
                    )
                    .into()
            } else {
                el().key("explorer-file-no-banner").h(0.0).into()
            })
            .child(
                el().key("explorer-editor-scroll")
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(rune::ScrollSpec::default())
                    .child(
                        col().key("explorer-editor-padding")
                            .w_full()
                            .px(10.0)
                            .py(8.0)
                            .child(input),
                    ),
            )
            .into()
    };

    col().key("explorer-file")
        .w_full()
        .h_full()
        .child(header)
        .children(crate::editor_debug::panel(s,k))
        .child(body)
        .into()
}

fn dock_explorer(s: &ShellState, k: &Kit) -> El {
    if !s.explorer_file_path.is_empty() {
        return dock_explorer_file(s, k);
    }
    let root = explorer_root(s);
    let Some(root) = root else {
        return dock_empty("explorer", "No files open", "Open the file explorer from a thread to browse its files.", k);
    };
    let mut rows: Vec<El> = Vec::new();
    let mut budget = 200usize;
    explorer_rows(std::path::Path::new(&root), 0, &s.explorer_expanded, k, &mut rows, &mut budget);
    if rows.is_empty() {
        return dock_empty("explorer", "No files open", "Open the file explorer from a thread to browse its files.", k);
    }
    let mut list = col().key("explorer-list").w_full().py(4.0);
    for r in rows {
        list = list.child(r);
    }
    col().key("explorer-scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .child(list)
        .into()
}

fn dock_device(s: &ShellState, k: &Kit) -> El {
    let screen_bg = crate::theme::c(if s.ui_dark_theme() { "#000000" } else { "#111114" });
    let bezel_border = crate::theme::c(if s.ui_dark_theme() { "#8e8e93" } else { "#636366" });
    let muted = crate::theme::c("#7a7a80");
    let ctrl_icon = crate::theme::c("#5c5c62");
    col().key("dock-device")
        .grow(1.0)
        .h_full()
        .child(
            row().key("dock-device-bar")
                .w_full()
                .px(14.0)
                .py(9.0)
                .gap(6.0)
                .items_center()
                .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                .child(
                    row().key("dock-device-select")
                        .gap(5.0)
                        .items_center()
                        .child(text("Choose a simulator").font(type_::body()).color(k.c.text_muted))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 10.0).color(k.c.text_muted)),
                )
                .child(el().key("dock-device-spacer").grow(1.0))
                .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0).color(k.c.text_muted)),
        )
        .child(
            col().key("dock-device-stage")
                .grow(1.0)
                .w_full()
                .center()
                .gap(22.0)
                .py(16.0)
                .child(
                    row().key("dock-device-chassis")
                        .items_center()
                        .child(
                            col().key("dock-device-left-btns")
                                .w(3.0)
                                .h(526.0)
                                .pt(96.0)
                                .gap(12.0)
                                .child(el().key("btn-silent").w(3.0).h(22.0).radius(1.5).fill(bezel_border))
                                .child(el().key("btn-vol-up").w(3.0).h(44.0).radius(1.5).fill(bezel_border))
                                .child(el().key("btn-vol-dn").w(3.0).h(44.0).radius(1.5).fill(bezel_border)),
                        )
                        .child(
                            col().key("dock-device-bezel")
                                .w(252.0)
                                .h(526.0)
                                .radius(44.0)
                                .fill(screen_bg)
                                .border(2.0, bezel_border)
                                .center()
                                .px(28.0)
                                .child(
                                    col().key("dock-device-empty-copy")
                                        .items_center()
                                        .gap(2.0)
                                        .child(text("Choose a simulator to").font(type_::mono_caption()).color(muted))
                                        .child(text("start streaming it here.").font(type_::mono_caption()).color(muted)),
                                ),
                        )
                        .child(
                            col().key("dock-device-right-btns")
                                .w(3.0)
                                .h(526.0)
                                .pt(142.0)
                                .child(el().key("btn-power").w(3.0).h(62.0).radius(1.5).fill(bezel_border)),
                        ),
                )
                .child(
                    row().key("dock-device-controls")
                        .gap(16.0)
                        .items_center()
                        .child(rune::icon(&crate::central_icons::CI_SIDEBAR_LEFT, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_FILE_READ, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_LOADER, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_UNDO, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_CIRCLE_X, 12.0).color(ctrl_icon)),
                ),
        )
        .into()
}

fn dock_empty(kind: &str, title: &str, body: &str, k: &Kit) -> El {
    col().key(format!("dock-empty-{kind}"))
        .grow(1.0)
        .center()
        .child(
            col().key(format!("dock-empty-{kind}-inner"))
                .items_center()
                .gap(5.0)
                .child(text(title.to_string()).font(type_::title()).color(k.c.text_muted))
                .child(text(body.to_string()).font(type_::body()).color(k.c.text_faint)),
        )
        .into()
}
