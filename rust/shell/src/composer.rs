//! The composer, structured 1:1 with upstream Electron: a centered 736px
//! column, the surface card (radius 19.2, card fill, hairline border), the
//! editor area, and the footer row with the model chip capsule on the left
//! and the round send button on the right.

use crate::state::ShellState;
use crate::theme::Synara;
use crate::type_scale::type_;
use rune::{Color, El, col, el, row, text, text_input};
use rune_theme_opencode::icons::{ARROW_UP, CHEVRON_DOWN};

pub const CHAT_COLUMN_MAX: f32 = 736.0;
pub const CHAT_COLUMN_WIDE: f32 = 1152.0;
pub const CHAT_COLUMN_FULL: f32 = 100_000.0;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ComposerModelChipSummary {
    pub(crate) provider: String,
    pub(crate) instance_id: String,
    pub(crate) model_label: String,
    pub(crate) account_name: Option<String>,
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
        let options = crate::model_options::current_model_options(s);
        let explicit = crate::model_options::option_string(options, "autoCompactWindow")
            .or_else(|| crate::model_options::option_string(options, "contextWindow"))
            .map(str::to_string);
        let selected_context = crate::model_traits::context_window_trait_for_model(
            &provider, &slug, descriptor,
        )
        .and_then(|trait_| {
            explicit
                .or(trait_.runtime_current.clone())
                .or_else(|| crate::model_traits::select_trait_default(&trait_))
        });
        let runtime = s.context_window_runtime.as_ref().filter(|_| {
            s.selected_thread.as_deref().is_some_and(|thread_id| {
                thread_id == s.context_window_runtime_thread_id
            })
        });
        crate::context_window::composer_label(
            &provider,
            &slug,
            runtime,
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
        account_accent_color,
        status_label,
        context_window_label,
        shows_fast_badge,
        shows_ultrafast_badge,
    }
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
    let Some((at_byte, query)) = active_mention_query(&s.prompt.text) else {
        return el().key("composer-mentions-none");
    };
    let items = mention_candidates(s, query);
    if items.is_empty() {
        return el().key("composer-mentions-empty");
    }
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
    for (idx, (label, insert)) in items.into_iter().enumerate() {
        let ins = insert.clone();
        list = list.child(
            crate::motion::interactive_row(
                row()
                    .key(format!("composer-mention-{idx}"))
                    .role("button")
                    .label(format!("Mention {label}"))
                    .w_full()
                    .px(8.0)
                    .py(5.0)
                    .gap(6.0)
                    .radius(6.0)
                    .items_center()
                    .child(text("@").font(type_::MONO_CAPTION).color(t.accent_orange))
                    .child(text(label).font(type_::LABEL).color(t.foreground)),
                t.chip_fill,
            )
            .on_press(move |s: &mut ShellState| {
                let next = apply_mention_completion(&s.prompt.text, at_byte, &ins);
                s.prompt = rune::TextEdit::new(next);
                let tag = format!("@{ins}");
                if !s.attachments.contains(&tag) {
                    s.attachments.push(tag);
                }
            }),
        );
    }
    list.into()
}

fn effort_bars(s: &ShellState, t: &Synara) -> El {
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
                .child(text(ladder_row.label).font(type_::UI_SM).color(foreground)),
        );
    }
    rune_kit::popover::anchored(
        k,
        rune_kit::popover::raised(k, panel, 14.0),
        "composer-effort-bars",
        rune_kit::Placement::Top,
        6.0,
    )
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
                        .font(type_::UI_SM)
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
                .font(type_::UI_SM)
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
}

fn model_chip(s: &ShellState, t: &Synara) -> El {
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
    let label_key = if s.model_explicit {
        format!("model-label-{model_label}")
    } else {
        "model-label-adaptive".to_string()
    };
    let status_label = if s.model_explicit {
        if let Some(label) = frozen_label {
            label.status_label.clone()
        } else {
            summary.status_label.clone()
        }
    } else {
        None
    };
    let context_window_label = if s.model_explicit {
        if let Some(label) = frozen_label {
            label.context_window_label.clone()
        } else {
            summary.context_window_label.clone()
        }
    } else {
        None
    };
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
        .items_center();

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
        if let Some(account_name) = summary.account_name.as_ref() {
            label_content = label_content.child(
                el().key("model-chip-account-name")
                    .max_w(96.0)
                    .child(
                        text(account_name.clone())
                            .font(type_::UI_SM)
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            );
        }
    }

    label_content = label_content.child(
        crate::motion::composer_label_enter(
            el().key(label_key).child(
                text(model_label)
                    .font(type_::UI_SM)
                    .color(t.foreground)
                    .truncate(),
            ),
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
                        .font(type_::UI_SM)
                        .color(t.muted_foreground),
                ),
        );
    }
    if let Some(context_label) = context_window_label {
        label_content = label_content.child(
            el().key("model-chip-context")
                .child(
                    text(context_label)
                        .font(type_::UI_SM)
                        .color(t.muted_foreground),
                ),
        );
    }

    if frozen_label.is_some() {
        label_content = label_content.opacity(0.0).a11y_hidden();
    }
    let mut label_wrap = row().key("model-chip-label-wrap")
        .items_center()
        .child(label_content);

    if frozen_label.is_some() {
        label_wrap = label_wrap.child(
            crate::motion::composer_label_enter(
                el().key("model-chip-open-placeholder")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .center()
                    .child(
                        text("Select effort".to_string())
                            .font(type_::UI_SM)
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            ),
        );
    }

    let content = row().key("model-chip")
        .role("button")
        .label("Change model and reasoning")
        .h(CAPSULE_H)
        .pl(10.0)
        .pr(if composer_effort_bars_summary(s).is_some() { 4.0 } else { 10.0 })
        .radius(9999.0)
        .items_center()
        .child(label_wrap);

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

fn send_button(s: &ShellState, t: &Synara) -> El {
    let has_text = !s.prompt.text.trim().is_empty();
    if s.working {
        // upstream: while a turn runs the send circle becomes a stop control —
        // prominent fill with a small filled square glyph inside
        return el().key("send-button")
            .role("button")
            .label("Stop turn")
            .size(28.0, 28.0)
            .radius(9999.0)
            .center()
            .fill(t.foreground)
            .press_scale(0.94)
            .press_motion(crate::motion::press_in(), crate::motion::press_out())
            .child(
                el().size(9.0, 9.0).radius(1.5).fill(t.background),
            )
            .on_press(|_s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::StopTurn);
            });
    }
    el().key("send-button")
        .role("button")
        .label("Send message")
        .size(28.0, 28.0)
        .radius(9999.0)
        .center()
        .fill(if has_text {
            t.foreground
        } else {
            // measured upstream disabled prominent circle: #3a3a3a dark / #cdcdcd light
            crate::theme::c(if s.ui_dark_theme() { "#3a3a3a" } else { "#cdcdcd" })
        })
        .press_scale(0.94)
        .press_motion(crate::motion::press_in(), crate::motion::press_out())
        .child(
            rune::icon(&ARROW_UP, 14.0).color(if has_text {
                t.background
            } else {
                crate::theme::c(if s.ui_dark_theme() { "#141414" } else { "#ffffff" })
            }),
        )
        .on_press(|s: &mut ShellState| {
            let text = s.prompt.text.clone();
            if !text.trim().is_empty() {
                let attachments = s.attachments.clone();
                s.prompt = rune::TextEdit::new("");
                s.attachments.clear();
                crate::commands::send(crate::commands::ShellCommand::SendMessage(text, attachments));
            }
        })
}

/// upstream context meter: a small ring beside the model chip showing context
/// window usage; empty state is a plain ring outline.
fn context_meter(t: &Synara) -> El {
    el().key("context-meter")
        .role("button")
        .label("Context usage")
        .size(13.0, 13.0)
        .radius(9999.0)
        .border(1.5, t.muted_foreground)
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
    let field = text_input(&s.prompt, type_::BODY)
        .key("prompt")
        .label("Message composer")
        .w_full()
        .placeholder(placeholder, placeholder_color)
        .on_edit(|s: &mut ShellState| &mut s.prompt)
        .on_submit(|s: &mut ShellState, _tx| {
            let text = s.prompt.text.clone();
            if !text.trim().is_empty() {
                let attachments = s.attachments.clone();
                s.prompt = rune::TextEdit::new("");
                s.attachments.clear();
                crate::commands::send(crate::commands::ShellCommand::SendMessage(text, attachments));
            }
        });
    rune::auto_grow(field, min_lines, max_lines).grow(1.0)
}

fn pill_composer(s: &ShellState, t: &Synara) -> El {
    // upstream in-thread composer: ONE card contains both the input pill row and
    // the strip below (runtime mode accent left, model chip right).
    let pill = row().key("composer-pill")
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
        .child(input_editor(s, t, if s.working { "Ask for follow-up changes" } else { "Do anything in Synara" }, 1, 6))
        .child(send_button(s, t));
    let strip = row().key("composer-strip")
        .w_full()
        .px(10.0)
        .py(6.0)
        .items_center()
        .child(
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
                    .child(text(if s.runtime_mode == "approval-required" { "Approval required".to_string() } else { "Full access".to_string() }).font(type_::LABEL).color(t.accent_orange))
                    .child(rune::icon(&CHEVRON_DOWN, 10.0).color(t.accent_orange)),
                t.chip_fill,
            )
            .on_press(|s: &mut ShellState| {
                s.runtime_menu_open = !s.runtime_menu_open;
            }),
        )
        .child(el().key("strip-spacer").grow(1.0))
        .child(
            row().key("strip-right").gap(8.0).items_center()
                .child(model_chip(s, t))
                .child(if s.surface == "chat" && s.selected_thread.is_some() { context_meter(t) } else { el().key("context-meter-empty").into() }),
        );
    // upstream: the pill and the strip both live inside one outer surface card
    // (near-white fill, hairline border, large radius); the pill itself is a
    // lighter inset.
    col().key("composer-column")
        .w_full()
        .child(mentions_popover(s, t))
        .child(
            col().key("composer-outer")
                .w_full()
                .fill(t.composer_outer_fill(s.ui_dark_theme()))
                .border(1.0, t.border)
                .radius(22.0)
                .px(6.0)
                .py(6.0)
                .child(row().key("pill-row").child(pill))
                .child(strip),
        )
}

fn block_composer(s: &ShellState, t: &Synara) -> El {
    // upstream home/empty-state composer: three rows inside the card —
    // project/branch + workspace row, editor row with change-model hint,
    // footer row with + / full-access / model chip / send.
    let mut chips = row().key("composer-attachments").px(12.0).pb(2.0).gap(6.0).items_center();
    let mut has_chips = false;
    for (i, name) in s.attachments.iter().enumerate() {
        has_chips = true;
        let nm = name.clone();
        chips = chips.child(
            crate::motion::chip_motion(
                crate::motion::interactive_button(
                    row().key(format!("composer-attach-{i}"))
                        .px(8.0)
                        .py(3.0)
                        .gap(5.0)
                        .items_center()
                        .radius(9999.0)
                        .border(1.0, t.border)
                        .fill(t.chip_fill)
                        .child(rune::icon(&rune_theme_opencode::icons::FILE_DOCUMENT, 10.0).color(t.muted_foreground))
                        .child(text(nm.clone()).font(type_::LABEL).color(t.foreground))
                        .child(
                            text("\u{00d7}".to_string())
                                .font(type_::LABEL)
                                .color(t.muted_foreground),
                        ),
                    t.button_secondary_hover,
                ),
            )
            .on_press(move |s: &mut ShellState| {
                if let Some(pos) = s.attachments.iter().position(|a| a == &nm) {
                    s.attachments.remove(pos);
                }
            }),
        );
    }
    let attach_row: El = if has_chips { chips.into() } else { el().key("composer-attachments-none").into() };

    // upstream: the editor row is only the input; "Change model" is the chip's
    // accessibility label, never visible text.
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    let editor = row().key("composer-editor")
        .px(14.0 * density_scale)
        .pt(12.0 * density_scale)
        .pb(6.0 * density_scale)
        .min_h(74.0 * density_scale)
        .items_start()
        .child(input_editor(s, t, "Do anything in Synara", 2, 8));

    let runtime_color = if s.ui_dark_theme() {
        crate::theme::c("#e07b42")
    } else {
        t.accent_orange
    };
    let footer = row().key("composer-footer")
        .px(12.0 * density_scale)
        .pt(4.0 * density_scale)
        .pb(10.0 * density_scale)
        .gap(10.0)
        .items_center()
        .child(
            crate::motion::interactive_button(
                el().key("composer-plus")
                    .role("button")
                    .label("Add attachment")
                    .size(28.0, 28.0)
                    .center()
                    .fill(if s.ui_dark_theme() { crate::theme::c("#242424") } else { t.chip_fill })
                    .radius(9999.0)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::PLUS, 13.0)
                            .color(if s.ui_dark_theme() { crate::theme::c("#d4d4d4") } else { t.muted_foreground }),
                    ),
                t.button_secondary_hover,
            )
            .on_press(|s: &mut ShellState| {
                s.extras_menu_open = !s.extras_menu_open;
            }),
        )
        .child(
            crate::motion::interactive_button(
                row().key("runtime-mode-chip")
                    .role("button")
                    .label("Runtime mode")
                    .h(CAPSULE_H)
                    .px(10.0)
                    .radius(9999.0)
                    .gap(5.0)
                    .items_center()
                    .child(rune::icon(&crate::central_icons::CI_SHIELD_ALERT, 13.0).color(runtime_color))
                    .child(
                        text(if s.runtime_mode == "approval-required" {
                            "Approval required".to_string()
                        } else {
                            "Full access".to_string()
                        })
                        .font(type_::LABEL)
                        .color(runtime_color),
                    )
                    .child(
                        rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(runtime_color),
                    ),
                t.chip_fill,
            )
            .on_press(|s: &mut ShellState| {
                s.runtime_menu_open = !s.runtime_menu_open;
            }),
        )
        .child(el().key("footer-spacer").grow(1.0))
        .child(
            row().key("footer-right").gap(8.0).items_center()
                .child(
                    row().key("composer-model-control")
                        .items_center()
                        .child(model_chip(s, t))
                        .child(effort_bars(s, t)),
                )
                .child(if s.surface == "chat" && s.selected_thread.is_some() { context_meter(t) } else { el().key("context-meter-empty").into() }),
        )
        .child(send_button(s, t));

    // upstream home composer: a slim project-chip card sits above the input
    // card — folder icon plus "Work in a project" or the picked project and path.
    // upstream: the composer chip targets the active workspace project —
    // pseudo-projects (kind chat/group) never qualify.
    let proj0 = s.projects.iter().find(|p| p.kind == "project").map(|p| (p.name.clone(), p.root.clone()));
    let (pname, _proot) = proj0.clone().unwrap_or_default();
    let mode_label = match s.composer_thread_mode.as_str() {
        "local" => "Local",
        "temporary" => "Temporary",
        _ => "Worktree",
    };
    // Electron COMPOSER_TOOLBAR_CHIP_TRIGGER_CLASS_NAME: borderless capsule triggers
    // (h-7 px-2.5 rounded-full hover:bg-button-secondary-hover, primary foreground text).
    let proj_chip = row().key("composer-projchip")
        .w_full()
        .h(38.0)
        .px(10.0)
        .gap(4.0)
        .items_center()
        .child(
            row().key("projchip-host")
                .h(CAPSULE_H)
                .px(10.0)
                .radius(9999.0)
                .gap(5.0)
                .items_center()
                .hover_fill(t.button_secondary_hover)
                .child(text("This computer").font(type_::LABEL).color(t.foreground))
                .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(t.muted_foreground)),
        )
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
                        .font(type_::LABEL)
                        .color(if pname.is_empty() { t.muted_foreground } else { t.foreground }),
                )
                .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(t.muted_foreground)),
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
                .child(text("Rune").font(type_::MONO_CAPTION).color(t.foreground))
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
                .child(text(mode_label.to_string()).font(type_::LABEL).color(t.foreground))
                .on_press(|s: &mut ShellState| {
                    s.composer_thread_mode = match s.composer_thread_mode.as_str() {
                        "worktree" => "local".into(),
                        "local" => "temporary".into(),
                        _ => "worktree".into(),
                    };
                })
                .into()
        });
    let outer_fill = if s.ui_dark_theme() {
        crate::theme::c("#151515")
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
    // Electron two-layer concentric home composer: outer #151515 shell (radius 20)
    // holding the project header + inner elevated #171717 editor card (radius 15, inset 5px).
    col().key("composer-column")
        .w_full()
        .child(mentions_popover(s, t))
        .child(
            col().key("composer-outer")
                .w_full()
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
                        .child(attach_row)
                        .child(editor)
                        .child(footer),
                ),
        )
}

pub fn composer(s: &ShellState, t: &Synara) -> El {
    if s.selected_thread.is_some() {
        pill_composer(s, t)
    } else {
        block_composer(s, t)
    }
}

/// Centered wrapper: the composer column fills the available chat pane up to
/// `CHAT_COLUMN_MAX` so split-view docks never clip the composer or right pane.
pub fn composer_wrap(s: &ShellState, t: &Synara) -> El {
    let stack = col()
        .key("composer-wrap-stack")
        .grow(1.0)
        .max_w(chat_column_max(s.appearance_chat_width))
        .min_w(0.0)
        .child(crate::mods_ui::render_composer_bands(s, t))
        .child(composer(s, t));
    row().key("composer-wrap")
        .w_full()
        .px(20.0 * crate::type_scale::ui_density_scale(s.appearance_density))
        .py(12.0)
        .center()
        .child(stack)
}

/// Frosted-glass `/` slash-command popover anchored above the composer surface,
/// matching upstream `composerPickerStyles.ts` (`bg-popover/70` + `backdrop-blur-2xl`).
pub fn slash_overlay(s: &ShellState, t: &Synara, k: &rune_kit::Kit) -> El {
    let trimmed = s.prompt.text.trim_start();
    if !trimmed.starts_with('/') || trimmed.contains(' ') || trimmed.contains('\n') {
        return el().key("slash-popover-none");
    }
    let query = trimmed[1..].to_lowercase();
    const BUILTIN: &[(&str, &str, &str)] = &[
        ("Fork", "Fork this thread into local or a new worktree", "/fork"),
        ("Sidechat", "Open a guarded Side from this thread", "/side"),
        ("Export", "Download this thread as a ZIP archive (thread.json + transcript.md)", "/export"),
        ("Goal", "Set, edit, pause, resume, or clear this thread's persistent goal", "/goal"),
        ("Debug Mode", "Switch this thread into evidence-first debug mode", "/debug"),
        ("Default Mode", "Switch this thread back to normal chat mode", "/default"),
        ("Feedback Synara", "Send feedback to the Synara team", "/feedback"),
        ("Automation", "Create a scheduled automation from this prompt", "/automation"),
    ];
    let matches: Vec<(&str, &str, &str)> = BUILTIN
        .iter()
        .copied()
        .filter(|(name, _, cmd)| {
            query.is_empty()
                || name.to_lowercase().contains(&query)
                || cmd.to_lowercase().contains(&query)
        })
        .collect();
    if matches.is_empty() {
        return el().key("slash-popover-empty");
    }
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
        .border(1.0, crate::theme::c(if s.ui_dark_theme() { "#ffffff1a" } else { "#00000018" }))
        .child(
            el().key("slash-section-hdr")
                .px(8.0)
                .pt(3.0)
                .pb(5.0)
                .child(text("Built-in").font(type_::MONO_CAPTION).color(t.muted_foreground)),
        );
    for (idx, (name, desc, cmd)) in matches.into_iter().enumerate() {
        let cmd_str = cmd.to_string();
        let active_bg = if cmd == "/goal" {
            crate::theme::c(if s.ui_dark_theme() { "#ffffff" } else { "#000000" }).alpha(0.08)
        } else {
            Color::TRANSPARENT
        };
        let ic = icons[idx % icons.len()];
        panel = panel.child(
            crate::motion::interactive_row(
                row()
                    .key(format!("slash-cmd-{idx}"))
                    .role("button")
                    .label(name)
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .gap(7.0)
                    .radius(7.0)
                    .fill(active_bg)
                    .items_center()
                    .child(rune::icon(ic, 12.0).color(t.muted_foreground))
                    .child(text(name).font(type_::LABEL).color(t.foreground))
                    .child(
                        el().key(format!("slash-cmd-{idx}-desc"))
                            .grow(1.0)
                            .min_w(0.0)
                            .child(text(desc).font(type_::MONO_CAPTION).color(t.muted_foreground).truncate()),
                    )
                    .child(text(cmd).font(type_::MONO_CAPTION).color(t.muted_foreground)),
                t.chip_fill,
            )
            .on_press(move |s: &mut ShellState| {
                s.prompt = rune::TextEdit::new(format!("{cmd_str} "));
            }),
        );
    }
    panel = panel
        .child(el().key("slash-sep").w_full().h(1.0).mt(3.0).mb(2.0).fill(t.border))
        .child(
            el().key("slash-provider-hdr")
                .px(8.0)
                .py(3.0)
                .child(text("Provider").font(type_::MONO_CAPTION).color(t.muted_foreground.alpha(0.55))),
        );
    let floating = crate::motion::popover_motion(panel);
    rune_kit::popover::anchored(k, floating, "composer-column", rune_kit::Placement::TopStart, 8.0)
}

/// Silence unused-import warnings during scaffolding.
#[allow(dead_code)]
fn _unused(t: &Synara) -> Color {
    t.input_border
}
