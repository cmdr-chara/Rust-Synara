use crate::{El, Kit, ShellState, TextEdit, col, el, row, text, type_};
use crate::settings::setting_row_anchor_id;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaudeTextSetting {
    BinaryPath,
    HomePath,
}

fn claude_text_input(s: &ShellState, setting: ClaudeTextSetting) -> &TextEdit {
    match setting {
        ClaudeTextSetting::BinaryPath => &s.claude_binary_path_input,
        ClaudeTextSetting::HomePath => &s.claude_home_path_input,
    }
}

fn claude_text_input_mut(s: &mut ShellState, setting: ClaudeTextSetting) -> &mut TextEdit {
    match setting {
        ClaudeTextSetting::BinaryPath => &mut s.claude_binary_path_input,
        ClaudeTextSetting::HomePath => &mut s.claude_home_path_input,
    }
}

fn claude_text_committed(s: &ShellState, setting: ClaudeTextSetting) -> &str {
    match setting {
        ClaudeTextSetting::BinaryPath => &s.claude_binary_path_committed,
        ClaudeTextSetting::HomePath => &s.claude_home_path_committed,
    }
}

fn claude_text_due_clock_mut(s: &mut ShellState, setting: ClaudeTextSetting) -> &mut f64 {
    match setting {
        ClaudeTextSetting::BinaryPath => &mut s.claude_binary_path_due_clock,
        ClaudeTextSetting::HomePath => &mut s.claude_home_path_due_clock,
    }
}

fn claude_text_was_focused_mut(s: &mut ShellState, setting: ClaudeTextSetting) -> &mut bool {
    match setting {
        ClaudeTextSetting::BinaryPath => &mut s.claude_binary_path_was_focused,
        ClaudeTextSetting::HomePath => &mut s.claude_home_path_was_focused,
    }
}

fn schedule_claude_text_commit(s: &mut ShellState, setting: ClaudeTextSetting, tx: &mut rune::Tx) {
    // upstream DebouncedSettingTextInput commits 200ms after the trailing
    // keystroke, then immediately on blur/unmount.
    *claude_text_due_clock_mut(s, setting) = tx.clock() + 0.2;
    tx.wake_after(std::time::Duration::from_millis(200));
}

pub(super) fn commit_claude_text_setting(s: &mut ShellState, setting: ClaudeTextSetting) -> bool {
    let value = claude_text_input_mut(s, setting).text.clone();
    let rollback = claude_text_committed(s, setting).to_string();
    if value == rollback {
        return false;
    }
    match setting {
        ClaudeTextSetting::BinaryPath => {
            s.claude_binary_path_committed = value.clone();
            crate::commands::send(crate::commands::ShellCommand::SetClaudeBinaryPath(
                value, rollback,
            ));
        }
        ClaudeTextSetting::HomePath => {
            s.claude_home_path_committed = value.clone();
            crate::commands::send(crate::commands::ShellCommand::SetClaudeHomePath(
                value, rollback,
            ));
        }
    }
    true
}

pub(super) fn claude_settings_text_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    for setting in [ClaudeTextSetting::BinaryPath, ClaudeTextSetting::HomePath] {
        let focused = claude_text_input_mut(s, setting).focused;
        let was_focused = *claude_text_was_focused_mut(s, setting);
        let due = *claude_text_due_clock_mut(s, setting);
        let unmounted = s.surface != "settings" || s.settings_section != "providers";
        let blur_flush = was_focused && !focused;
        let unmount_flush = unmounted && due > 0.0;
        let due_flush = due > 0.0 && due <= clock;
        if due > clock && !unmounted {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
        if blur_flush || unmount_flush || due_flush {
            *claude_text_due_clock_mut(s, setting) = 0.0;
            changed |= commit_claude_text_setting(s, setting);
        }
        if was_focused != focused {
            *claude_text_was_focused_mut(s, setting) = focused;
            changed = true;
        }
    }
    changed
}

fn claude_provider_toggle_setting_row(
    key_prefix: &str,
    label: &str,
    description: &str,
    on: bool,
    command_for: fn(bool) -> crate::commands::ShellCommand,
    state_value: impl Fn(&ShellState) -> bool + Copy + 'static,
    set_state: impl Fn(&mut ShellState, bool) + Copy + 'static,
    k: &Kit,
) -> El {
    col().key(setting_row_anchor_id(label))
        .w_full()
        .py(6.0)
        .gap(4.0)
        .child(
            row().key(format!("{key_prefix}-row"))
                .w_full()
                .items_center()
                .child(
                    el().key(format!("{key_prefix}-label"))
                        .grow(1.0)
                        .child(
                            text(label.to_string())
                                .font(type_::body())
                                .color(k.c.text_base),
                        ),
                )
                .child(
                    rune_kit::Switch::new(on).hide_label()
                        .on_toggle(move |s: &mut ShellState| {
                            let next = !state_value(s);
                            set_state(s, next);
                            crate::commands::send(command_for(next));
                        })
                        .build(k),
                ),
        )
        .child(
            text(description.to_string())
                .w(480.0)
                .wrap()
                .font(type_::mono_caption())
                .color(k.c.text_muted),
        )
        .into()
}

pub(super) fn claude_cache_resume_setting_row(s: &ShellState, k: &Kit) -> El {
    claude_provider_toggle_setting_row(
        "claude-cache-resume",
        "Ask before resuming a long idle session",
        "On by default. After 70 minutes without a response in a session of 100k tokens or more, hold your message and offer to resume from a summary. Messages from agents and automations are never held.",
        s.claude_confirm_cold_cache_resume,
        crate::commands::ShellCommand::SetClaudeConfirmColdCacheResume,
        |s| s.claude_confirm_cold_cache_resume,
        |s, value| s.claude_confirm_cold_cache_resume = value,
        k,
    )
}

pub(super) fn claude_artifacts_setting_row(s: &ShellState, k: &Kit) -> El {
    claude_provider_toggle_setting_row(
        "claude-artifacts",
        "Artifacts and /slides",
        "Claude Code keeps Artifacts off in embedded sessions. Turn this on so /slides publishes to claude.ai; /design opens Synara Design instead. Needs a claude.ai login on a Pro, Max, Team or Enterprise plan, and applies to new sessions.",
        s.claude_enable_artifacts,
        crate::commands::ShellCommand::SetClaudeEnableArtifacts,
        |s| s.claude_enable_artifacts,
        |s, value| s.claude_enable_artifacts = value,
        k,
    )
}

fn claude_text_setting_row(
    setting: ClaudeTextSetting,
    key_prefix: &str,
    label: &str,
    placeholder: &str,
    description: &str,
    s: &ShellState,
    k: &Kit,
) -> El {
    let input_state = claude_text_input(s, setting);
    let input = rune::text_input(input_state, type_::ui_sm())
        .key(format!("{key_prefix}-input"))
        .single_line()
        .label(label.to_string())
        .placeholder(placeholder.to_string(), k.c.text_faint)
        .grow(1.0)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .on_edit(move |s: &mut ShellState| claude_text_input_mut(s, setting))
        .on_input_change(move |s: &mut ShellState, tx: &mut rune::Tx| {
            schedule_claude_text_commit(s, setting, tx);
        });
    col().key(setting_row_anchor_id(label))
        .w_full()
        .py(6.0)
        .gap(4.0)
        .child(
            text(label.to_string())
                .key(format!("{key_prefix}-label"))
                .font(type_::body())
                .color(k.c.text_base),
        )
        .child(
            el().key(format!("{key_prefix}-input-shell"))
                .w_full()
                .h(28.0)
                .px(10.0)
                .radius(8.0)
                .fill(k.c.layer_01)
                .border(
                    1.0,
                    if input_state.focused { k.c.border_focus } else { k.c.border_base },
                )
                .child(input),
        )
        .child(
            text(description.to_string())
                .w(480.0)
                .wrap()
                .font(type_::mono_caption())
                .color(k.c.text_muted),
        )
        .into()
}

pub(super) fn claude_binary_path_setting_row(s: &ShellState, k: &Kit) -> El {
    claude_text_setting_row(
        ClaudeTextSetting::BinaryPath,
        "claude-binary-path",
        "Claude binary path",
        "Claude binary path",
        "Leave blank to use claude from your PATH.",
        s,
        k,
    )
}

pub(super) fn claude_home_path_setting_row(s: &ShellState, k: &Kit) -> El {
    claude_text_setting_row(
        ClaudeTextSetting::HomePath,
        "claude-home-path",
        "Claude HOME path",
        "Claude HOME",
        "Optional HOME directory for this Claude account.",
        s,
        k,
    )
}
