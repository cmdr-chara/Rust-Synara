use crate::{El, Kit, ShellState, col, el, row, text, type_};
use crate::terminal_workspace::{dock_terminal, send_terminal_target_data};

fn provider_sign_in_instructions(provider: &str) -> &'static str {
    match provider {
        "codex" => "Complete the browser sign-in. Synara will check this account afterward.",
        "claudeAgent" => "Choose your login method and complete the browser sign-in, including any Apple or organization prompts.",
        "cursor" => "Complete the Cursor browser sign-in.",
        "devin" => "Choose your Devin or Windsurf login and follow the browser or enterprise sign-in prompts.",
        "antigravity" => "Follow Antigravity's sign-in prompts. Your browser or system credential store may ask for approval.",
        "grok" => "Complete the Grok browser sign-in or the authorization steps shown below.",
        "droid" => "Follow Droid's startup and browser sign-in prompts.",
        "opencode" => "Choose a model provider, then complete its OAuth or API-key setup.",
        "pi" | "omp" => "Complete any startup prompts, then choose Sign-in options to select a model provider and authenticate.",
        _ => "Follow the sign-in prompts.",
    }
}

pub(super) fn provider_sign_in_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let dark = s.ui_dark_theme();
    let Some(d) = s.provider_sign_in.clone() else {
        return el().key("provider-signin-none").into();
    };
    let instructions = provider_sign_in_instructions(&d.provider);
    let browser_flow = matches!(d.provider.as_str(), "codex" | "claudeAgent" | "cursor" | "grok");
    let auth_label = s
        .provider_rows
        .iter()
        .find(|r| r.instance_id == d.instance_id)
        .or_else(|| s.provider_rows.iter().find(|r| r.provider == d.provider))
        .map(|r| r.auth_label.clone())
        .unwrap_or_default();
    let status_line = if d.connected {
        if auth_label.is_empty() {
            "Connected.".to_string()
        } else {
            format!("Connected as {auth_label}.")
        }
    } else if d.failed {
        if d.error.is_empty() {
            "The sign-in process could not start.".to_string()
        } else {
            d.error.clone()
        }
    } else if d.exited {
        "The sign-in process ended. If the account did not connect, try again.".to_string()
    } else if d.opening {
        "Starting the sign-in process\u{2026}".to_string()
    } else if browser_flow && d.elapsed_seconds >= 120 {
        // upstream: a browser login that has not come back after two minutes is stuck.
        "Nothing came back yet. Finish the sign-in in the browser, or close and try again.".to_string()
    } else {
        format!(
            "Waiting for sign-in\u{2026} {}:{:02}",
            d.elapsed_seconds / 60,
            d.elapsed_seconds % 60
        )
    };
    let interactive_command = matches!(d.provider.as_str(), "pi" | "omp");
    let term_thread = d.thread_id.clone();
    let term_terminal = d.terminal_id.clone();
    let mut card = col().key("provider-signin-card")
        .w(680.0)
        .px(20.0)
        .py(16.0)
        .gap(10.0)
        .radius(14.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            row().key("provider-signin-head")
                .w_full()
                .items_center()
                .child(
                    el().key("provider-signin-title").grow(1.0).child(
                        text(format!("Sign in to {}", d.label)).font(type_::title()).color(k.c.text_base),
                    ),
                )
                .child(
                    el().key("provider-signin-close-x")
                        .role("button")
                        .label("Close")
                        .size(22.0, 22.0)
                        .center()
                        .radius(6.0)
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CLOSE, 11.0)
                                .color(k.c.text_muted),
                        )
                        .on_press(|_s: &mut ShellState| {
                            crate::commands::send(crate::commands::ShellCommand::CloseProviderSignIn);
                        }),
                ),
        )
        .child(
            text(instructions.to_string()).font(type_::body()).color(k.c.text_muted),
        );
    if !d.url.is_empty() {
        let url_copy = d.url.clone();
        let url_open = d.url.clone();
        card = card.child(
            row().key("provider-signin-url-row")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    el().key("provider-signin-url-text").grow(1.0).child(
                        text(d.url.clone()).font(type_::mono_caption()).color(k.c.text_accent),
                    ),
                )
                .child(
                    el().key("provider-signin-url-copy")
                        .role("button")
                        .label("Copy link")
                        .px(8.0)
                        .py(3.0)
                        .center()
                        .radius(6.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_02)
                        .child(
                            text("Copy".to_string()).font(type_::mono_caption()).color(k.c.text_base),
                        )
                        .on_press(move |_s: &mut ShellState| {
                            crate::commands::send(crate::commands::ShellCommand::CopyText(url_copy.clone()));
                        }),
                )
                .child(
                    el().key("provider-signin-url-open")
                        .role("button")
                        .label("Open in browser")
                        .px(8.0)
                        .py(3.0)
                        .center()
                        .radius(6.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_02)
                        .child(
                            text("Open in browser".to_string()).font(type_::mono_caption()).color(k.c.text_base),
                        )
                        .on_press(move |_s: &mut ShellState| {
                            crate::commands::send(crate::commands::ShellCommand::OpenExternalUrl(url_open.clone()));
                        }),
                ),
        );
    }
    if d.asks_for_code && !d.exited && !d.failed && !d.connected {
        let code_thread = d.thread_id.clone();
        let code_terminal = d.terminal_id.clone();
        card = card.child(
            row().key("provider-signin-code-row")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    rune::text_input(&s.provider_sign_in_code_input, type_::body())
                        .key("provider-signin-code-input")
                        .grow(1.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("Paste the code", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.provider_sign_in_code_input),
                )
                .child(
                    el().key("provider-signin-code-submit")
                        .role("button")
                        .label("Submit code")
                        .px(10.0)
                        .py(4.0)
                        .center()
                        .radius(7.0)
                        .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                        .child(
                            text("Submit".to_string()).font(type_::body()).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })),
                        )
                        .on_press(move |s: &mut ShellState| {
                            let code = s.provider_sign_in_code_input.text.trim().to_string();
                            if code.is_empty() {
                                return;
                            }
                            s.provider_sign_in_code_input = rune::TextEdit::new("");
                            send_terminal_target_data(&code_thread, &code_terminal, format!("{code}\r"));
                        }),
                ),
        );
    }
    if !status_line.is_empty() {
        card = card.child(
            text(status_line).font(type_::mono_caption()).color(if d.failed {
                k.c.text_accent
            } else if d.connected {
                crate::theme::c("#10b981")
            } else {
                k.c.text_muted
            }),
        );
    }
    card = card.child(
        el().key("provider-signin-terminal")
            .w_full()
            .h(320.0)
            .radius(8.0)
            .border(1.0, k.c.border_base)
            .fill(crate::theme::c("#0d0d0d"))
            .child(dock_terminal("", k, s, "signin", &term_thread, &term_terminal)),
    );
    let mut footer = row().key("provider-signin-footer")
        .w_full()
        .items_center()
        .gap(8.0);
    if interactive_command && !d.exited && !d.failed {
        let opt_thread = d.thread_id.clone();
        let opt_terminal = d.terminal_id.clone();
        footer = footer.child(
            el().key("provider-signin-options")
                .role("button")
                .label("Show sign-in options")
                .px(10.0)
                .py(5.0)
                .center()
                .radius(7.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .child(
                    text("Show sign-in options".to_string()).font(type_::mono_caption()).color(k.c.text_base),
                )
                .on_press(move |s: &mut ShellState| {
                    if let Some(dialog) = s.provider_sign_in.as_mut() {
                        if dialog.options_sent {
                            return;
                        }
                        dialog.options_sent = true;
                    }
                    send_terminal_target_data(&opt_thread, &opt_terminal, "/login\r".to_string());
                }),
        );
    }
    footer = footer.child(el().key("provider-signin-footsp").grow(1.0));
    if d.exited || d.failed {
        footer = footer.child(
            el().key("provider-signin-retry")
                .role("button")
                .label("Try again")
                .px(12.0)
                .py(5.0)
                .center()
                .radius(7.0)
                .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                .child(
                    text("Try again".to_string()).font(type_::body()).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })),
                )
                .on_press(|_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::RetryProviderSignIn);
                }),
        );
    }
    footer = footer.child(
        el().key("provider-signin-close")
            .role("button")
            .label("Close")
            .px(12.0)
            .py(5.0)
            .center()
            .radius(7.0)
            .border(1.0, k.c.border_base)
            .fill(k.c.layer_02)
            .child(
                text("Close".to_string()).font(type_::body()).color(k.c.text_base),
            )
            .on_press(|_s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::CloseProviderSignIn);
            }),
    );
    card = card.child(footer);
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    el().key("provider-signin-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("provider-signin-pos")
                .pin(Some(260.0 + x_shift), Some(150.0 + y_shift), None, None)
                .child(card),
        )
        .into()
}

pub(super) fn provider_sign_in_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    // The account probe result arrives through the provider rows snapshot; derive the
    // check phase first so the mutable pass below does not alias the rows borrow.
    let derived_check = {
        let Some(d) = s.provider_sign_in.as_ref() else {
            return false;
        };
        let prow = s
            .provider_rows
            .iter()
            .find(|r| r.instance_id == d.instance_id)
            .or_else(|| s.provider_rows.iter().find(|r| r.provider == d.provider));
        match prow {
            Some(r) if !r.auth_status.is_empty() => r.auth_status.clone(),
            _ => "unknown".to_string(),
        }
    };
    let mut changed = false;
    let Some(d) = s.provider_sign_in.as_mut() else {
        return false;
    };
    if d.auth_check != derived_check {
        d.auth_check = derived_check.clone();
        changed = true;
    }
    if d.opened_clock == 0.0 {
        d.opened_clock = clock;
        d.next_poll_clock = clock;
        changed = true;
    }
    if derived_check == "authenticated" && !d.connected {
        d.connected = true;
        d.connected_clock = clock;
        changed = true;
    }
    if d.connected {
        // upstream CONNECTED_CLOSE_MS: the dialog confirms briefly, then closes itself.
        if clock - d.connected_clock >= 2.5 {
            crate::commands::send(crate::commands::ShellCommand::CloseProviderSignIn);
            return true;
        }
        tx.wake_after(std::time::Duration::from_millis(500));
        return changed;
    }
    // upstream: read the login output as it streams, keep the first link through
    // repaints but extend it when another chunk completes it, and latch the code ask.
    let key = ShellState::terminal_storage_key(&d.thread_id, &d.terminal_id);
    let raw = s.terminal_outputs.get(&key).cloned().unwrap_or_default();
    let tail = if raw.len() > 64 * 1024 {
        let mut start = raw.len() - 64 * 1024;
        while start < raw.len() && !raw.is_char_boundary(start) {
            start += 1;
        }
        raw[start..].to_string()
    } else {
        raw
    };
    let (next_url, next_asks) = crate::sign_in_output::parse_provider_sign_in_output(&tail);
    let merged_url = if d.url.is_empty() {
        next_url.clone().unwrap_or_default()
    } else if next_url
        .as_deref()
        .map(|next| next.starts_with(&d.url))
        .unwrap_or(false)
    {
        next_url.clone().unwrap_or_else(|| d.url.clone())
    } else {
        d.url.clone()
    };
    if merged_url != d.url {
        d.url = merged_url;
        changed = true;
    }
    if next_asks && !d.asks_for_code {
        d.asks_for_code = true;
        changed = true;
    }
    if !d.exited && !d.failed && !d.connected {
        // upstream polls the account every six seconds beside the login's own exit.
        if clock >= d.next_poll_clock {
            d.next_poll_clock = clock + 6.0;
            crate::commands::send(crate::commands::ShellCommand::RefreshProviders);
        }
        let elapsed = (clock - d.opened_clock).max(0.0) as u64;
        if elapsed != d.elapsed_seconds {
            d.elapsed_seconds = elapsed;
            changed = true;
        }
        tx.wake_after(std::time::Duration::from_millis(1000));
    }
    changed
}
