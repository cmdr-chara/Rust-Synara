use crate::{Color, El, Kit, ShellState, col, el, motion, row, state, text, type_};

pub(super) fn terminal_close_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let Some((thread_id, terminal_id)) = s.terminal_close_confirm.clone() else {
        return el().key("terminal-close-none").w(0.0).h(0.0).into();
    };
    let workspace = s.terminal_workspace_for(&thread_id);
    let terminal_title = workspace
        .terminal_labels_by_id
        .get(&terminal_id)
        .map(String::as_str)
        .filter(|label| !label.trim().is_empty())
        .unwrap_or("Terminal");
    let will_delete_thread = workspace.entry_point == "terminal"
        && workspace.terminal_ids.len() <= 1
        && s.messages.is_empty();
    let body = if will_delete_thread {
        "This permanently clears the terminal history for this tab and deletes the empty terminal thread."
    } else {
        "This permanently clears the terminal history for this tab."
    };
    let confirm_thread = thread_id.clone();
    let confirm_terminal = terminal_id.clone();
    let dark = s.ui_dark_theme();
    let card = motion::dialog_pop_motion(
        col().key("terminal-close-card")
            .w(400.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(10.0),
    )
        .child(text(format!("Close terminal \"{terminal_title}\"?")).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(text(body.to_string()).font(type_::body()).color(k.c.text_muted))
        .child(
            row().key("terminal-close-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("terminal-close-spacer").grow(1.0))
                .child(
                    el().key("terminal-close-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("Cancel".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.terminal_close_confirm = None;
                        }),
                )
                .child(
                    el().key("terminal-close-confirm")
                        .role("button")
                        .label("Close terminal")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(crate::theme::c("#e5484d"))
                        .child(text("Close".to_string()).font(type_::body()).color(crate::theme::c("#ffffff")))
                        .on_press(move |s: &mut ShellState| {
                            s.terminal_close_confirm = None;
                            crate::commands::send(crate::commands::ShellCommand::TerminalCloseTarget(
                                true,
                                confirm_thread.clone(),
                                confirm_terminal.clone(),
                            ));
                        }),
                ),
        );
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    el().key("terminal-close-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("terminal-close-pos")
                .pin(Some(400.0 + x_shift), Some(320.0 + y_shift), None, None)
                .child(card),
        )
        .into()
}

pub(super) fn terminal_thread_target_project(s: &ShellState) -> Option<String> {
    s.selected_thread
        .as_deref()
        .and_then(|selected| s.threads.iter().find(|thread| thread.id == selected))
        .map(|thread| thread.project_id.clone())
        .filter(|project_id| s.projects.iter().any(|project| &project.id == project_id))
        .or_else(|| s.projects.iter().find(|p| s.project_in_space(p)).map(|p| p.id.clone()))
}

fn terminal_workspaces_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("terminal-workspaces.json")
}

fn normalize_terminal_workspace_state(workspace: &mut state::TerminalWorkspaceState) {
    if workspace.entry_point != "terminal" {
        workspace.entry_point = "chat".into();
    }
    if workspace.workspace_layout != "terminal-only" {
        workspace.workspace_layout = "both".into();
    }
    if workspace.workspace_active_tab != "chat" {
        workspace.workspace_active_tab = "terminal".into();
    }
    if workspace.terminal_ids.is_empty() {
        workspace.terminal_ids.push("default".into());
    }
    if !workspace.terminal_ids.iter().any(|id| id == &workspace.active_terminal_id) {
        workspace.active_terminal_id = workspace.terminal_ids[0].clone();
    }
    workspace
        .terminal_labels_by_id
        .retain(|id, _| workspace.terminal_ids.iter().any(|terminal_id| terminal_id == id));
    for (index, terminal_id) in workspace.terminal_ids.iter().enumerate() {
        workspace
            .terminal_labels_by_id
            .entry(terminal_id.clone())
            .or_insert_with(|| format!("Terminal {}", index + 1));
    }
}

pub(super) fn load_terminal_workspaces() -> std::collections::HashMap<String, state::TerminalWorkspaceState> {
    let Ok(text) = std::fs::read_to_string(terminal_workspaces_path()) else {
        return std::collections::HashMap::new();
    };
    let Ok(mut workspaces) = serde_json::from_str::<
        std::collections::HashMap<String, state::TerminalWorkspaceState>,
    >(&text) else {
        return std::collections::HashMap::new();
    };
    workspaces.retain(|_, workspace| {
        normalize_terminal_workspace_state(workspace);
        workspace != &state::TerminalWorkspaceState::default()
    });
    workspaces
}

fn save_terminal_workspaces(
    workspaces: &std::collections::HashMap<String, state::TerminalWorkspaceState>,
) {
    let persisted: std::collections::HashMap<_, _> = workspaces
        .iter()
        .filter(|(_, workspace)| *workspace != &state::TerminalWorkspaceState::default())
        .collect();
    let path = terminal_workspaces_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if persisted.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(&persisted) {
        let _ = std::fs::write(path, json);
    }
}

pub(super) fn persist_terminal_workspaces(s: &ShellState) {
    save_terminal_workspaces(&s.terminal_workspaces);
}

pub(super) fn send_terminal_target_data(thread_id: &str, terminal_id: &str, data: String) {
    crate::commands::send(crate::commands::ShellCommand::TerminalWriteTarget(
        thread_id.to_string(),
        terminal_id.to_string(),
        data,
    ));
}

fn schedule_terminal_backend_resize(s: &mut ShellState, key: &str, cols: u16, rows: u16) {
    let generation = {
        let emulator = s.terminal_emulator_mut(key);
        if emulator.pending_backend_size == Some((cols, rows))
            || emulator.sent_backend_size == Some((cols, rows))
        {
            return;
        }
        emulator.resize_generation = emulator.resize_generation.wrapping_add(1).max(1);
        emulator.pending_backend_size = Some((cols, rows));
        emulator.resize_generation
    };
    let key = key.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(
            crate::terminal_emulator::TERMINAL_RESIZE_DEBOUNCE_MS,
        ));
        crate::commands::send(crate::commands::ShellCommand::TerminalResize(
            key, cols, rows, generation,
        ));
    });
}

pub(super) fn apply_terminal_font_metrics(s: &mut ShellState) -> bool {
    if !s
        .terminal_emulators
        .values()
        .any(|emulator| emulator.layout_pixels.is_some())
    {
        return false;
    }
    let family_stack = crate::terminal_emulator::effective_terminal_family_stack(
        &s.terminal_font_family_input.text,
    );
    let font = rune::TextStyle::new(
        crate::terminal_emulator::normalize_terminal_font_size(Some(s.terminal_font_size_px)) as f32,
        crate::terminal_emulator::TERMINAL_FONT_WEIGHT,
    )
    .family(rune::Family::SystemMono);
    let metrics = crate::terminal_emulator::measure_terminal_metrics(font, Some(&family_stack));
    let running_keys = &s.terminal_running;
    let mut resized = Vec::new();
    for (key, emulator) in s.terminal_emulators.iter_mut() {
        let Some((width, height)) = emulator.layout_pixels else {
            continue;
        };
        let fitted = emulator.note_layout(width, height, metrics);
        let reconcile_running = running_keys.contains(key)
            && emulator.sent_backend_size != emulator.layout_size;
        if fitted.is_some() || reconcile_running {
            if let Some((cols, rows)) = emulator.layout_size {
                resized.push((key.clone(), cols, rows));
            }
        }
    }
    let changed = !resized.is_empty();
    for (key, cols, rows) in resized {
        schedule_terminal_backend_resize(s, &key, cols, rows);
    }
    changed
}

fn terminal_viewport_top(emulator: &crate::terminal_emulator::TerminalEmulator) -> usize {
    emulator
        .screen()
        .scrollback_len()
        .saturating_sub(emulator.scrollback_offset)
}

fn choose_terminal_match(
    matches: &[crate::terminal_emulator::TerminalSearchMatch],
    viewport_top: usize,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    Some(
        matches
            .iter()
            .position(|found| found.end_row >= viewport_top)
            .unwrap_or(0),
    )
}

fn refresh_terminal_search(s: &mut ShellState, key: &str, force: bool) -> bool {
    let (open, query, case_sensitive, cache_query, cache_case, cache_rev, previous_active) = {
        let Some(search) = s.terminal_searches.get(key) else {
            return false;
        };
        (
            search.open,
            search.input.text.clone(),
            search.case_sensitive,
            search.cache_query.clone(),
            search.cache_case_sensitive,
            search.cache_output_rev,
            search.active_match,
        )
    };
    if !open {
        return false;
    }
    let output_rev = s.terminal_output_rev;
    if !force
        && query == cache_query
        && case_sensitive == cache_case
        && output_rev == cache_rev
    {
        return false;
    }
    let search_criteria_changed = query != cache_query || case_sensitive != cache_case;
    if query.is_empty() {
        let search = s.terminal_searches.entry(key.to_string()).or_default();
        let changed = !search.matches.is_empty()
            || search.active_match.is_some()
            || search.cache_output_rev != output_rev
            || !search.cache_query.is_empty();
        search.matches.clear();
        search.active_match = None;
        search.cache_query.clear();
        search.cache_case_sensitive = case_sensitive;
        search.cache_output_rev = output_rev;
        search.pending_due_clock = 0.0;
        return changed;
    }
    let (rows, viewport_top) = s
        .terminal_emulators
        .get(key)
        .map(|emulator| {
            (
                crate::terminal_emulator::terminal_logical_rows(emulator),
                terminal_viewport_top(emulator),
            )
        })
        .unwrap_or_else(|| (Vec::new(), 0));
    let matches = crate::terminal_emulator::search_terminal_logical_rows(
        &rows,
        &query,
        case_sensitive,
    );
    let active = if search_criteria_changed {
        choose_terminal_match(&matches, viewport_top)
    } else {
        previous_active.filter(|index| *index < matches.len())
    };
    let search = s.terminal_searches.entry(key.to_string()).or_default();
    let changed = search.matches != matches
        || search.active_match != active
        || search.cache_query != query
        || search.cache_case_sensitive != case_sensitive
        || search.cache_output_rev != output_rev
        || search.pending_due_clock != 0.0;
    search.matches = matches;
    search.active_match = active;
    search.cache_query = query;
    search.cache_case_sensitive = case_sensitive;
    search.cache_output_rev = output_rev;
    search.pending_due_clock = 0.0;
    if search_criteria_changed {
        if let Some(index) = active {
            let row = search.matches[index].start_row;
            if let Some(emulator) = s.terminal_emulators.get_mut(key) {
                reveal_terminal_match(emulator, row);
            }
        }
    }
    changed
}

fn schedule_terminal_search_refresh(s: &mut ShellState, key: &str, tx: &mut rune::Tx) {
    let due = tx.clock() + 0.09;
    s.terminal_searches
        .entry(key.to_string())
        .or_default()
        .pending_due_clock = due;
    tx.wake_after(std::time::Duration::from_millis(90));
}

pub(super) fn terminal_search_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let keys: Vec<String> = s.terminal_searches.keys().cloned().collect();
    let mut changed = false;
    let mut next_due: Option<f64> = None;
    for key in keys {
        let due = s
            .terminal_searches
            .get(&key)
            .map(|search| search.pending_due_clock)
            .unwrap_or(0.0);
        if due > 0.0 {
            if due <= clock {
                changed |= refresh_terminal_search(s, &key, false);
            } else {
                next_due = Some(next_due.map_or(due, |current| current.min(due)));
            }
            continue;
        }
        let needs_output_refresh = s
            .terminal_searches
            .get(&key)
            .map(|search| {
                search.open
                    && !search.input.text.is_empty()
                    && search.cache_output_rev != s.terminal_output_rev
            })
            .unwrap_or(false);
        if needs_output_refresh {
            changed |= refresh_terminal_search(s, &key, false);
        }
    }
    if let Some(due) = next_due {
        tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
    }
    changed
}

fn reveal_terminal_match(
    emulator: &mut crate::terminal_emulator::TerminalEmulator,
    row: usize,
) {
    let scrollback = emulator.screen().scrollback_len();
    let (rows, _) = emulator.size();
    let rows = rows as usize;
    let top = scrollback.saturating_sub(emulator.scrollback_offset);
    if row < top {
        emulator.scrollback_offset = scrollback.saturating_sub(row);
    } else if row >= top + rows {
        emulator.scrollback_offset = scrollback.saturating_sub(row + 1 - rows);
    }
    emulator.scrollback_offset = emulator.scrollback_offset.min(scrollback);
}

fn terminal_search_activate(s: &mut ShellState, key: &str, next: bool) {
    refresh_terminal_search(s, key, true);
    let Some((new_active, row)) = ({
        let Some(search) = s.terminal_searches.get(key) else {
            return;
        };
        if search.matches.is_empty() {
            None
        } else {
            let len = search.matches.len();
            let current = search.active_match.unwrap_or(if next { len - 1 } else { 0 });
            let new_active = if next {
                (current + 1) % len
            } else {
                (current + len - 1) % len
            };
            Some((new_active, search.matches[new_active].start_row))
        }
    }) else {
        return;
    };
    if let Some(search) = s.terminal_searches.get_mut(key) {
        search.active_match = Some(new_active);
    }
    if let Some(emulator) = s.terminal_emulators.get_mut(key) {
        reveal_terminal_match(emulator, row);
    }
}

fn open_terminal_search(s: &mut ShellState, key: &str, input_key: &str, tx: &mut rune::Tx) {
    let search = s.terminal_searches.entry(key.to_string()).or_default();
    search.open = true;
    tx.focus(input_key, false);
    tx.select_all_text(input_key);
}

fn close_terminal_search(s: &mut ShellState, key: &str) {
    let search = s.terminal_searches.entry(key.to_string()).or_default();
    search.open = false;
    search.input.amend_text("");
    search.matches.clear();
    search.active_match = None;
    search.cache_query.clear();
    search.pending_due_clock = 0.0;
}

static TERMINAL_CHEVRON_UP_ICON: rune::Icon = rune::Icon {
    name: "terminal-chevron-up",
    view: 16.0,
    body: r#"<path d="M4.5 9.5L8 6.5L11.5 9.5" stroke-linecap="round" stroke-linejoin="round" stroke="currentColor"/>"#,
};

fn terminal_search_overlay(
    k: &Kit,
    s: &ShellState,
    terminal_input_key: &str,
    storage_key: &str,
) -> El {
    let search_input_key = format!("{terminal_input_key}-search-input");
    let Some(search) = s.terminal_searches.get(storage_key).filter(|search| search.open) else {
        return el().key(format!("{terminal_input_key}-search-hidden")).w(0.0).h(0.0);
    };
    let edit_key = storage_key.to_string();
    let change_key = storage_key.to_string();
    let submit_key = storage_key.to_string();
    let escape_key = storage_key.to_string();
    let escape_focus_key = terminal_input_key.to_string();
    let case_key = storage_key.to_string();
    let previous_key = storage_key.to_string();
    let next_key = storage_key.to_string();
    let close_key = storage_key.to_string();
    let close_focus_key = terminal_input_key.to_string();
    let input = rune::text_input(&search.input, type_::body())
        .key(search_input_key.clone())
        .single_line()
        .w(112.0)
        .h(24.0)
        .label("Find in terminal")
        .placeholder("Find", k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .on_edit(move |s: &mut ShellState| {
            &mut s.terminal_searches.entry(edit_key.clone()).or_default().input
        })
        .on_input_change(move |s: &mut ShellState, tx: &mut rune::Tx| {
            schedule_terminal_search_refresh(s, &change_key, tx);
        })
        .on_submit(move |s: &mut ShellState, tx: &mut rune::Tx| {
            terminal_search_activate(s, &submit_key, !tx.mods().shift);
        })
        // Focused text inputs bypass the ordinary `on_key` path in Rune; input-specific
        // keys must be intercepted here for Escape and Shift+Enter to reach the search bar.
        .on_input_key(move |s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx| {
            if ev.key == rune::Key::Escape {
                close_terminal_search(s, &escape_key);
                tx.focus(&escape_focus_key, false);
                return true;
            }
            if ev.key == rune::Key::Enter && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.logo {
                terminal_search_activate(s, &escape_key, !ev.mods.shift);
                return true;
            }
            false
        });
    let mut bar = row().key(format!("{terminal_input_key}-search"))
        .pin(None, Some(4.0), Some(4.0), None)
        .items_center()
        .pl(8.0)
        .pr(2.0)
        .radius(8.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(1.0, 3.0, Color::BLACK.alpha(0.16))
        .child(input);
    if !search.input.text.is_empty()
        && search.cache_query == search.input.text
        && search.pending_due_clock == 0.0
        && search.matches.is_empty()
    {
        bar = bar.child(
            text("No results".to_string())
                .font(type_::ui_xs())
                .color(k.c.text_muted)
                .px(4.0),
        );
    }
    bar = bar.child(
        row().key(format!("{terminal_input_key}-search-case"))
            .role("button")
            .label("Toggle case sensitivity")
            .checked(search.case_sensitive)
            .keeps_text_selection()
            .w(24.0)
            .h(24.0)
            .items_center()
            .justify_center()
            .radius(5.0)
            .fill(if search.case_sensitive { k.c.layer_02 } else { Color::TRANSPARENT })
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                let search = s.terminal_searches.entry(case_key.clone()).or_default();
                search.case_sensitive = !search.case_sensitive;
                schedule_terminal_search_refresh(s, &case_key, tx);
            })
            .child(text("Aa".to_string()).font(rune::TextStyle::new(11.0, 700.0)).color(if search.case_sensitive { k.c.text_base } else { k.c.text_muted })),
    );
    for (suffix, label, previous, icon) in [
        ("previous", "Previous match (Shift+Enter)", true, &TERMINAL_CHEVRON_UP_ICON),
        ("next", "Next match (Enter)", false, &rune_theme_opencode::icons::CHEVRON_DOWN),
    ] {
        let action_key = if previous { previous_key.clone() } else { next_key.clone() };
        bar = bar.child(
            row().key(format!("{terminal_input_key}-search-{suffix}"))
                .role("button")
                .label(label)
                .keeps_text_selection()
                .w(24.0)
                .h(24.0)
                .items_center()
                .justify_center()
                .radius(5.0)
                .on_press(move |s: &mut ShellState| {
                    terminal_search_activate(s, &action_key, !previous);
                })
                .child(rune::icon(icon, 14.0).color(k.c.text_muted)),
        );
    }
    bar.child(
        row().key(format!("{terminal_input_key}-search-close"))
            .role("button")
            .label("Close search (Escape)")
            .w(24.0)
            .h(24.0)
            .items_center()
            .justify_center()
            .radius(5.0)
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                close_terminal_search(s, &close_key);
                tx.focus(&close_focus_key, false);
            })
            .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 13.0).color(k.c.text_muted)),
    )
    .into()
}

fn terminal_search_highlight_layers(
    s: &ShellState,
    storage_key: &str,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Vec<El> {
    let Some(search) = s.terminal_searches.get(storage_key).filter(|search| search.open) else {
        return Vec::new();
    };
    if search.matches.is_empty() {
        return Vec::new();
    }
    let Some(emulator) = s.terminal_emulators.get(storage_key) else {
        return Vec::new();
    };
    let (rows, cols) = emulator.size();
    let rows = rows as usize;
    let cols = cols as usize;
    let scrollback = emulator.screen().scrollback_len();
    let top = scrollback.saturating_sub(emulator.scrollback_offset);
    let bottom = top + rows;
    let match_bg = crate::terminal_emulator::rgb((0x51, 0x5c, 0x6a));
    let match_border = crate::terminal_emulator::rgb((0x74, 0x87, 0x9f));
    let active_border = crate::terminal_emulator::rgb((0xff, 0xd3, 0x3d));
    let mut layers = Vec::new();
    for (index, found) in search.matches.iter().enumerate() {
        let first = found.start_row.max(top);
        let last = found.end_row.min(bottom.saturating_sub(1));
        if found.end_row < top || found.start_row >= bottom || first > last {
            continue;
        }
        let active = search.active_match == Some(index);
        for logical_row in first..=last {
            let start_col = if logical_row == found.start_row {
                found.start_col
            } else {
                0
            };
            let end_col = if logical_row == found.end_row {
                found.end_col
            } else {
                cols
            };
            if end_col <= start_col {
                continue;
            }
            let visual_row = logical_row.saturating_sub(top);
            let x = 10.0 + start_col as f32 * metrics.cell_width;
            let y = 8.0 + visual_row as f32 * metrics.cell_height;
            let width = (end_col - start_col) as f32 * metrics.cell_width;
            layers.push(
                el().key(format!(
                    "{storage_key}-search-match-{index}-{logical_row}"
                ))
                .pin(Some(x), Some(y), None, None)
                .w(width.max(1.0))
                .h(metrics.cell_height)
                .fill(match_bg)
                .border(1.0, if active { active_border } else { match_border }),
            );
        }
    }
    layers
}

#[cfg(test)]
fn terminal_link_activation_at(
    s: &ShellState,
    key: &str,
    x: f32,
    y: f32,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Option<crate::terminal_emulator::TerminalLinkMatch> {
    if x < 10.0 || y < 8.0 {
        return None;
    }
    let emulator = s.terminal_emulators.get(key)?;
    let col = ((x - 10.0) / metrics.cell_width).floor() as usize;
    let visual_row = ((y - 8.0) / metrics.cell_height).floor() as usize;
    let row = terminal_viewport_top(emulator) + visual_row;
    let rows = crate::terminal_emulator::terminal_logical_rows(emulator);
    crate::terminal_emulator::extract_terminal_logical_links(&rows)
        .into_iter()
        .find(|link| crate::terminal_emulator::terminal_link_hit(link, row, col))
}

fn terminal_link_activation_modifier(tx: &rune::Tx) -> bool {
    let mods = tx.mods();
    if cfg!(target_os = "macos") {
        mods.logo && !mods.ctrl
    } else {
        mods.ctrl && !mods.logo
    }
}

fn terminal_link_matches_cached(
    s: &mut ShellState,
    key: &str,
) -> Vec<crate::terminal_emulator::TerminalLinkMatch> {
    let Some(emulator) = s.terminal_emulators.get(key) else {
        return Vec::new();
    };
    let (rows, cols) = emulator.size();
    let output_seq = s.terminal_output_seqs.get(key).copied().unwrap_or(0);
    let output_rev = s.terminal_output_rev;
    if let Some((cached_seq, cached_rev, cached_rows, cached_cols, cached)) =
        s.terminal_link_cache.get(key)
    {
        if *cached_seq == output_seq
            && *cached_rev == output_rev
            && *cached_rows == rows
            && *cached_cols == cols
        {
            return cached.clone();
        }
    }
    let logical_rows = crate::terminal_emulator::terminal_logical_rows(emulator);
    let matches = crate::terminal_emulator::extract_terminal_logical_links(&logical_rows);
    if s.terminal_link_cache.len() >= 512 {
        s.terminal_link_cache.clear();
    }
    s.terminal_link_cache.insert(
        key.to_string(),
        (output_seq, output_rev, rows, cols, matches.clone()),
    );
    matches
}

fn terminal_link_activation_at_cached(
    s: &mut ShellState,
    key: &str,
    x: f32,
    y: f32,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Option<crate::terminal_emulator::TerminalLinkMatch> {
    if x < 10.0 || y < 8.0 {
        return None;
    }
    let row_base = terminal_viewport_top(s.terminal_emulators.get(key)?);
    let col = ((x - 10.0) / metrics.cell_width).floor() as usize;
    let visual_row = ((y - 8.0) / metrics.cell_height).floor() as usize;
    let row = row_base + visual_row;
    terminal_link_matches_cached(s, key)
        .into_iter()
        .find(|link| crate::terminal_emulator::terminal_link_hit(link, row, col))
}

fn terminal_link_hover_layers(
    s: &ShellState,
    storage_key: &str,
    metrics: crate::terminal_emulator::TerminalMetrics,
    underline_color: Color,
) -> Vec<El> {
    let Some(link) = s.terminal_link_hovers.get(storage_key) else {
        return Vec::new();
    };
    let Some(emulator) = s.terminal_emulators.get(storage_key) else {
        return Vec::new();
    };
    let (rows, cols) = emulator.size();
    let rows = rows as usize;
    let cols = cols as usize;
    let top = terminal_viewport_top(emulator);
    let bottom = top + rows;
    if link.end_row < top || link.start_row >= bottom {
        return Vec::new();
    }
    let first = link.start_row.max(top);
    let last = link.end_row.min(bottom.saturating_sub(1));
    let mut layers = Vec::new();
    for logical_row in first..=last {
        let start_col = if logical_row == link.start_row { link.start_col } else { 0 };
        let end_col = if logical_row == link.end_row { link.end_col } else { cols };
        if end_col <= start_col {
            continue;
        }
        let visual_row = logical_row.saturating_sub(top);
        layers.push(
            el().key(format!(
                "{storage_key}-link-hover-{}-{}-{logical_row}",
                link.start_row, link.start_col
            ))
            .pin(
                Some(10.0 + start_col as f32 * metrics.cell_width),
                Some(8.0 + (visual_row + 1) as f32 * metrics.cell_height - 2.0),
                None,
                None,
            )
            .w(((end_col - start_col) as f32 * metrics.cell_width).max(1.0))
            .h(1.0)
            .fill(underline_color),
        );
    }
    layers
}

fn terminal_mouse_cell(
    x: f32,
    y: f32,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> (u16, u16) {
    (
        ((x - 10.0).max(0.0) / metrics.cell_width).floor() as u16 + 1,
        ((y - 8.0).max(0.0) / metrics.cell_height).floor() as u16 + 1,
    )
}

fn terminal_mouse_wheel_data(
    x: f32,
    y: f32,
    dy: f32,
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Option<String> {
    let (col, row) = terminal_mouse_cell(x, y, metrics);
    // Positive Rune wheel deltas move content downward, which is the terminal's
    // wheel-up direction; xterm encodes wheel up as button 64 and down as 65.
    let button = if dy > 0.0 { 64u8 } else { 65u8 };
    crate::terminal_emulator::terminal_mouse_report(
        mode,
        encoding,
        crate::terminal_emulator::TerminalMousePhase::Press,
        button,
        col,
        row,
        0,
    )
}

pub(super) fn dock_terminal(
    output: &str,
    k: &Kit,
    s: &ShellState,
    key_scope: &str,
    thread_id: &str,
    terminal_id: &str,
) -> El {
    let (input_key, shell_key, lines_key) = match key_scope {
        "workspace" => ("workspace-terminal-input", "workspace-terminal", "workspace-terminal-lines"),
        "signin" => ("signin-terminal-input", "signin-terminal", "signin-terminal-lines"),
        _ => ("terminal-input", "dock-terminal", "dock-terminal-lines"),
    };
    let key_scope = key_scope.to_string();
    let palette = crate::terminal_emulator::terminal_palette(s.ui_dark_theme());
    let terminal_family_stack = crate::terminal_emulator::effective_terminal_family_stack(
        &s.terminal_font_family_input.text,
    );
    let terminal_font_size = crate::terminal_emulator::normalize_terminal_font_size(Some(
        s.terminal_font_size_px,
    )) as f32;
    let measured_font = rune::TextStyle::new(
        terminal_font_size,
        crate::terminal_emulator::TERMINAL_FONT_WEIGHT,
    )
    .family(rune::Family::SystemMono);
    let metrics = crate::terminal_emulator::measure_terminal_metrics(
        measured_font,
        Some(&terminal_family_stack),
    );
    let font = measured_font.lh(metrics.cell_height);
    let mut view = col().key(lines_key)
        .px(10.0)
        .py(8.0)
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .selection_group(true);
    let mut visible_cursor = None;
    let mut mouse_reporting = false;
    if let Some(emulator) = s.terminal_emulator_for(thread_id, terminal_id) {
        mouse_reporting = emulator.mouse_reporting();
        let rendered_rows = if emulator.scrollback_offset == 0 {
            visible_cursor = crate::terminal_emulator::visible_terminal_cursor(emulator.screen());
            let cursor_visible = !crate::terminal_emulator::terminal_cursor_blinks(emulator.screen())
                || s.terminal_cursor_blink_on;
            crate::terminal_emulator::render_terminal_rows_with_cursor_visibility(
                emulator.screen(),
                &palette,
                cursor_visible,
            )
        } else {
            let screen = emulator.screen_at_scrollback();
            crate::terminal_emulator::render_terminal_rows(&screen, &palette)
        };
        for (i, line) in rendered_rows.into_iter().enumerate() {
            let text_len = line.text.len();
            let line_view = text(line.text)
                .font(font)
                .color(palette.foreground)
                .spans(line.spans)
                .selectable(!mouse_reporting)
                .key(format!("{lines_key}-line-{i}"));
            let line_view = line_view.span_family(0..text_len, terminal_family_stack.clone());
            view = view.child(line_view);
        }
    } else if output.is_empty() {
        let placeholder = text("$ ".to_string()).font(font).color(k.c.text_muted);
        let placeholder = placeholder.span_family(0..2, terminal_family_stack.clone());
        view = view.child(placeholder);
    }

    let cursor_layer = visible_cursor
        .filter(|_| {
            s.terminal_emulator_for(thread_id, terminal_id)
                .map(|emulator| {
                    emulator.scrollback_offset == 0
                        && (!crate::terminal_emulator::terminal_cursor_blinks(emulator.screen())
                            || s.terminal_cursor_blink_on)
                })
                .unwrap_or(false)
        })
        .map(|(row, col, shape)| {
            let cell_x = 10.0 + col as f32 * metrics.cell_width;
            let cell_y = 8.0 + row as f32 * metrics.cell_height;
            match shape {
                crate::terminal_emulator::TerminalCursorShape::Bar => el()
                    .key(format!("{input_key}-cursor-bar"))
                    .pin(Some(cell_x), Some(cell_y), None, None)
                    .w(1.0)
                    .h(metrics.cell_height)
                    .fill(palette.cursor),
                crate::terminal_emulator::TerminalCursorShape::Underline => el()
                    .key(format!("{input_key}-cursor-underline"))
                    .pin(
                        Some(cell_x),
                        Some(cell_y + metrics.cell_height - 2.0),
                        None,
                        None,
                    )
                    .w(metrics.cell_width)
                    .h(2.0)
                    .fill(palette.cursor),
                crate::terminal_emulator::TerminalCursorShape::Block => el()
                    .key(format!("{input_key}-cursor-inline"))
                    .w(0.0)
                    .h(0.0),
            }
        })
        .unwrap_or_else(|| el().key(format!("{input_key}-cursor-none")).w(0.0).h(0.0));

    let storage_key = ShellState::terminal_storage_key(thread_id, terminal_id);
    let layout_key = storage_key.clone();
    let key_thread = thread_id.to_string();
    let key_terminal = terminal_id.to_string();
    let wheel_thread = thread_id.to_string();
    let wheel_terminal = terminal_id.to_string();
    let wheel_key = storage_key.clone();
    let paste_thread = thread_id.to_string();
    let paste_terminal = terminal_id.to_string();
    let paste_key = storage_key.clone();
    let search_input_key = format!("{input_key}-search-input");
    let search_open_key = storage_key.clone();
    let search_open_input_key = search_input_key.clone();
    let drag_key = storage_key.clone();
    let drag_thread = thread_id.to_string();
    let drag_terminal = terminal_id.to_string();
    let move_key = storage_key.clone();
    let move_thread = thread_id.to_string();
    let move_terminal = terminal_id.to_string();
    let press_key = storage_key.clone();
    let hover_key = storage_key.clone();
    let hover_clear_key = storage_key.clone();

    let mut terminal_el = el().key(input_key)
        .role("application")
        .label("Terminal")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .focusable(true)
        .focus_on_press()
        .on_focus_change(move |s: &mut ShellState, focused, _tx| {
            if key_scope == "workspace" {
                s.workspace_terminal_input.focused = focused;
            } else if key_scope != "signin" {
                s.terminal_input.focused = focused;
            }
        })
        .on_layout_tx(move |s: &mut ShellState, rect, _tx| {
            let width = (rect[2] - 20.0).max(0.0);
            let height = (rect[3] - 16.0).max(0.0);
            let fitted = s
                .terminal_emulator_mut(&layout_key)
                .note_layout(width, height, metrics);
            if let Some((cols, rows)) = fitted {
                schedule_terminal_backend_resize(s, &layout_key, cols, rows);
            }
        })
        .on_key(move |s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx| {
            let key = paste_key.clone();
            if ev.is_command('f') && !ev.mods.alt && !ev.mods.shift {
                open_terminal_search(s, &search_open_key, &search_open_input_key, tx);
                return true;
            }
            if (ev.is_command('v') || (ev.key == rune::Key::Insert && ev.mods.shift))
                && !ev.mods.alt
            {
                let thread = paste_thread.clone();
                let terminal = paste_terminal.clone();
                let key_for_mode = key.clone();
                tx.read_clipboard(move |s: &mut ShellState, content, _tx| {
                    let pasted = content.text();
                    if pasted.is_empty() {
                        return;
                    }
                    let bracketed = s
                        .terminal_emulators
                        .get(&key_for_mode)
                        .map(|emulator| emulator.bracketed_paste())
                        .unwrap_or(false);
                    send_terminal_target_data(
                        &thread,
                        &terminal,
                        crate::terminal_emulator::terminal_paste_data(pasted, bracketed),
                    );
                });
                return true;
            }
            if ev.mods.shift && (ev.key == rune::Key::PageUp || ev.key == rune::Key::PageDown) {
                let emulator = s.terminal_emulator_mut(&key);
                let (rows, _) = emulator.size();
                let amount = rows.saturating_sub(1).max(1) as isize;
                emulator.scroll_lines(if ev.key == rune::Key::PageUp { amount } else { -amount });
                return true;
            }
            let application_cursor = s
                .terminal_emulators
                .get(&key)
                .map(|emulator| emulator.application_cursor())
                .unwrap_or(false);
            if let Some(data) = crate::terminal_emulator::terminal_key_data(ev, application_cursor) {
                if let Some(emulator) = s.terminal_emulators.get_mut(&key) {
                    emulator.scrollback_offset = 0;
                }
                send_terminal_target_data(&key_thread, &key_terminal, data);
                return true;
            }
            false
        })
        .on_wheel(move |s: &mut ShellState, wheel, _tx| {
            let emulator = s.terminal_emulator_mut(&wheel_key);
            if emulator.mouse_reporting() {
                let mode = emulator.screen().mouse_protocol_mode();
                let encoding = emulator.screen().mouse_protocol_encoding();
                if let Some(data) = terminal_mouse_wheel_data(
                    wheel.x, wheel.y, wheel.dy, mode, encoding, metrics,
                ) {
                    send_terminal_target_data(&wheel_thread, &wheel_terminal, data);
                }
                return true;
            }
            let lines = if let Some(ticks) = wheel.ticks {
                (ticks.abs().ceil() as isize).max(1) * 3
            } else {
                (wheel.dy.abs() / metrics.cell_height).ceil() as isize
            };
            emulator.scroll_lines(if wheel.dy > 0.0 { lines } else { -lines });
            true
        })
        .on_pointer_move_local(move |s: &mut ShellState, point, tx| {
            if mouse_reporting || !terminal_link_activation_modifier(tx) {
                s.terminal_link_hovers.remove(&hover_key);
                return;
            }
            let next = terminal_link_activation_at_cached(
                s,
                &hover_key,
                point.x,
                point.y,
                metrics,
            );
            match next {
                Some(link) => {
                    s.terminal_link_hovers.insert(hover_key.clone(), link);
                }
                None => {
                    s.terminal_link_hovers.remove(&hover_key);
                }
            }
        })
        .on_hover_change(move |s: &mut ShellState, inside, _tx| {
            if !inside {
                s.terminal_link_hovers.remove(&hover_clear_key);
            }
        })
        .on_any_press(move |s: &mut ShellState, button, point, tx| {
            if button != rune::PointerButton::Primary || !terminal_link_activation_modifier(tx) {
                return;
            }
            let Some(link) = terminal_link_activation_at_cached(s, &press_key, point.x, point.y, metrics)
            else {
                return;
            };
            match link.kind {
                crate::terminal_emulator::TerminalLinkKind::Url => {
                    let _ = tx.open_url(&link.text);
                }
                crate::terminal_emulator::TerminalLinkKind::Path => {
                    let cwd = s
                        .terminal_cwds
                        .get(&press_key)
                        .cloned()
                        .unwrap_or_default();
                    let target = crate::terminal_emulator::resolve_terminal_path_link_target(
                        &link.text,
                        &cwd,
                    );
                    crate::commands::send(crate::commands::ShellCommand::OpenPathInEditor(target));
                }
            }
        });

    if s.terminal_link_hovers.contains_key(&storage_key) {
        terminal_el = terminal_el.cursor(rune::Cursor::Pointer);
    }

    if mouse_reporting {
        terminal_el = terminal_el
            .pointer_buttons([rune::PointerButton::Secondary, rune::PointerButton::Middle])
            .on_drag(move |s: &mut ShellState, drag, tx| {
                let Some((mode, encoding)) = s
                    .terminal_emulators
                    .get(&drag_key)
                    .map(|emulator| {
                        (
                            emulator.screen().mouse_protocol_mode(),
                            emulator.screen().mouse_protocol_encoding(),
                        )
                    })
                else {
                    return;
                };
                let phase = match drag.phase {
                    rune::Phase::Down => crate::terminal_emulator::TerminalMousePhase::Press,
                    rune::Phase::Move => crate::terminal_emulator::TerminalMousePhase::Motion,
                    rune::Phase::Up => crate::terminal_emulator::TerminalMousePhase::Release,
                };
                let button = match tx.button() {
                    rune::PointerButton::Primary => 0,
                    rune::PointerButton::Middle => 1,
                    rune::PointerButton::Secondary => 2,
                    _ => return,
                };
                let mods = tx.mods();
                let modifiers = crate::terminal_emulator::terminal_mouse_modifier_bits(
                    mods.ctrl,
                    mods.alt,
                    mods.shift,
                );
                let (col, row) = terminal_mouse_cell(drag.x, drag.y, metrics);
                if let Some(data) = crate::terminal_emulator::terminal_mouse_report(
                    mode, encoding, phase, button, col, row, modifiers,
                ) {
                    send_terminal_target_data(&drag_thread, &drag_terminal, data);
                }
            })
            .on_pointer_move_local(move |s: &mut ShellState, pointer, tx| {
                if tx.pressing() {
                    return;
                }
                let Some((mode, encoding)) = s
                    .terminal_emulators
                    .get(&move_key)
                    .map(|emulator| {
                        (
                            emulator.screen().mouse_protocol_mode(),
                            emulator.screen().mouse_protocol_encoding(),
                        )
                    })
                else {
                    return;
                };
                if mode != vt100::MouseProtocolMode::AnyMotion {
                    return;
                }
                let (col, row) = terminal_mouse_cell(pointer.x, pointer.y, metrics);
                let mods = tx.mods();
                let modifiers = crate::terminal_emulator::terminal_mouse_modifier_bits(
                    mods.ctrl,
                    mods.alt,
                    mods.shift,
                );
                if let Some(data) = crate::terminal_emulator::terminal_mouse_report(
                    mode,
                    encoding,
                    crate::terminal_emulator::TerminalMousePhase::Motion,
                    3,
                    col,
                    row,
                    modifiers,
                ) {
                    send_terminal_target_data(&move_thread, &move_terminal, data);
                }
            });
    }

    let search_highlights = terminal_search_highlight_layers(s, &storage_key, metrics);
    let link_hovers = terminal_link_hover_layers(s, &storage_key, metrics, palette.foreground);
    let mut terminal_shell = col().key(shell_key)
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .fill(palette.background);
    for highlight in search_highlights {
        terminal_shell = terminal_shell.child(highlight);
    }
    terminal_shell = terminal_shell.child(view);
    for hover in link_hovers {
        terminal_shell = terminal_shell.child(hover);
    }
    terminal_shell = terminal_shell
        .child(cursor_layer)
        .child(terminal_search_overlay(k, s, input_key, &storage_key));

    terminal_el.child(terminal_shell).into()
}

pub(super) fn workspace_surface_tabs(s: &ShellState, k: &Kit) -> El {
    // upstream workspace surface tabs: chat and terminal share one workspace, and the
    // active surface is a segmented switch rather than a mode the user cannot leave.
    let workspace = selected_terminal_workspace(s);
    let terminal_active = workspace.workspace_layout == "terminal-only"
        || workspace.workspace_active_tab == "terminal";
    let chat_active = !terminal_active;
    let chat_fill = if chat_active { k.c.layer_02 } else { rune::Color::TRANSPARENT };
    let terminal_fill = if terminal_active { k.c.layer_02 } else { rune::Color::TRANSPARENT };
    let chat_color = if chat_active { k.c.text_base } else { k.c.text_muted };
    let terminal_color = if terminal_active { k.c.text_base } else { k.c.text_muted };
    row().key("workspace-surface-tabs")
        .items_center()
        .gap(2.0)
        .px(2.0)
        .py(2.0)
        .radius(8.0)
        .border(1.0, k.c.border_base)
        .child(
            el().key("workspace-surface-tab-chat")
                .role("button")
                .label("Chat")
                .px(10.0)
                .py(2.0)
                .center()
                .radius(6.0)
                .fill(chat_fill)
                .child(
                    text("Chat".to_string()).font(type_::mono_caption()).color(chat_color),
                )
                .on_press(move |s: &mut ShellState| {
                    set_terminal_workspace_tab(s, "chat");
                }),
        )
        .child(
            el().key("workspace-surface-tab-terminal")
                .role("button")
                .label("Terminal")
                .px(10.0)
                .py(2.0)
                .center()
                .radius(6.0)
                .fill(terminal_fill)
                .child(
                    text("Terminal".to_string()).font(type_::mono_caption()).color(terminal_color),
                )
                .on_press(move |s: &mut ShellState| {
                    set_terminal_workspace_tab(s, "terminal");
                }),
        )
        .into()
}

pub(super) fn terminal_workspace_overlay(s: &ShellState, k: &Kit) -> El {
    let (thread_id, terminal_id) = s.workspace_terminal_key();
    let output = s.terminal_output_for(&thread_id, &terminal_id);
    let workspace = selected_terminal_workspace(s);
    let dark = s.ui_dark_theme();
    let strip_fill = crate::theme::c(if dark { "#111111" } else { "#f5f5f5" });
    let mut strip = row().key("workspace-terminal-strip")
        .w_full()
        .h(34.0)
        .items_center()
        .px(6.0)
        .gap(4.0)
        .fill(strip_fill);
    if workspace.workspace_layout != "terminal-only" {
        strip = strip.child(workspace_surface_tabs(s, k));
    }
    for id in workspace.terminal_ids.iter() {
        let active = id == &workspace.active_terminal_id;
        let label = workspace
            .terminal_labels_by_id
            .get(id)
            .cloned()
            .unwrap_or_else(|| "Terminal".to_string());
        let select_id = id.clone();
        let close_id = id.clone();
        let close_thread = thread_id.clone();
        let tab_key = format!("workspace-terminal-tab-{id}");
        let close_key = format!("workspace-terminal-tab-close-{id}");
        let text_color = if active { k.c.text_base } else { k.c.text_muted };
        let storage_key = ShellState::terminal_storage_key(&thread_id, id);
        let has_running_activity = s.terminal_activity_running.contains(&storage_key);
        let agent_attention = s
            .terminal_activity_agent
            .get(&storage_key)
            .cloned()
            .unwrap_or_default();
        let mut tab = row().key(tab_key)
            .items_center()
            .gap(2.0)
            .pl(10.0)
            .pr(4.0)
            .py(4.0)
            .radius(7.0);
        if active {
            tab = tab.fill(k.c.layer_02);
        }
        if has_running_activity {
            // upstream TerminalActivityIndicator: a live subprocess shows a small dot on the tab.
            tab = tab.child(
                el().key(format!("workspace-terminal-tab-activity-{id}"))
                    .w(6.0)
                    .h(6.0)
                    .radius(3.0)
                    .fill(crate::theme::c("#10b981")),
            );
        } else if !agent_attention.is_empty() {
            tab = tab.child(
                el().key(format!("workspace-terminal-tab-agent-{id}"))
                    .w(6.0)
                    .h(6.0)
                    .radius(3.0)
                    .fill(k.c.text_accent),
            );
        }
        tab = tab
            .child(
                el().key(format!("workspace-terminal-tab-label-{id}"))
                    .role("button")
                    .label(label.clone())
                    .child(
                        text(label).font(type_::mono_caption()).color(text_color),
                    )
                    .on_press(move |_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::WorkspaceSelectTerminal(
                            select_id.clone(),
                        ));
                    }),
            )
            .child(
                el().key(close_key)
                    .role("button")
                    .label("Close terminal")
                    .px(3.0)
                    .py(1.0)
                    .center()
                    .radius(5.0)
                    .child(
                        text("\u{00d7}".to_string()).font(type_::mono_caption()).color(k.c.text_muted),
                    )
                    .on_press(move |s: &mut ShellState| {
                        request_close_terminal_tab(s, close_thread.clone(), close_id.clone());
                    }),
            );
        strip = strip.child(tab);
    }
    strip = strip.child(
        el().key("workspace-terminal-add")
            .role("button")
            .label("New terminal")
            .px(6.0)
            .py(3.0)
            .center()
            .radius(6.0)
            .child(
                text("+".to_string()).font(type_::body()).color(k.c.text_muted),
            )
            .on_press(move |_s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::WorkspaceNewTerminal);
            }),
    );
    col().key("terminal-workspace-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c("#0d0d0d"))
        .child(strip)
        .child(
            el().key("workspace-terminal-strip-sep").w_full().h(1.0).fill(crate::theme::c(if dark { "#232323" } else { "#e2e2e2" })),
        )
        .child(
            el().key("workspace-terminal-body").grow(1.0).min_h(0.0).child(
                dock_terminal(output, k, s, "workspace", &thread_id, &terminal_id),
            ),
        )
        .into()
}

fn request_close_terminal_tab(s: &mut ShellState, thread_id: String, terminal_id: String) {
    // upstream closeTerminal: running tabs confirm first, then dispose through the backend.
    if should_prompt_for_terminal_close(s, &thread_id, &terminal_id) {
        s.terminal_close_confirm = Some((thread_id, terminal_id));
        return;
    }
    crate::commands::send(crate::commands::ShellCommand::TerminalCloseTarget(
        true,
        thread_id,
        terminal_id,
    ));
}

fn selected_terminal_workspace(s: &ShellState) -> state::TerminalWorkspaceState {
    let thread_id = s.terminal_thread_key();
    s.terminal_workspace_for(&thread_id)
}

fn terminal_cursor_visible_surface(s: &ShellState) -> bool {
    s.window_focused
        && (terminal_workspace_terminal_tab_active(s)
            || (s.terminal_active && s.dock_active == "terminal")
            || s.provider_sign_in.is_some())
}

pub(super) fn start_terminal_font_metric_watch(handle: rune::AppHandle<ShellState>) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            // Installed families named only by a terminal span can finish loading
            // after the first grid measurement. `font_epoch` does not cover every
            // asynchronous system-font arrival, so remeasure periodically; the
            // update is cheap and redraws only when the measured metrics changed.
            handle.update_if(|s, _tx| apply_terminal_font_metrics(s));
        }
    });
}

pub(super) fn start_terminal_cursor_blink(handle: rune::AppHandle<ShellState>) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(530));
            let handle = handle.clone();
            handle.update_if(|s, _tx| {
                if !terminal_cursor_visible_surface(s) {
                    let restore = !s.terminal_cursor_blink_on;
                    s.terminal_cursor_blink_on = true;
                    return restore;
                }
                s.terminal_cursor_blink_on = !s.terminal_cursor_blink_on;
                true
            });
        }
    });
}

pub(super) fn terminal_workspace_open(s: &ShellState) -> bool {
    selected_terminal_workspace(s).terminal_open
}

pub(super) fn terminal_workspace_terminal_tab_active(s: &ShellState) -> bool {
    let workspace = selected_terminal_workspace(s);
    workspace.terminal_open
        && (workspace.workspace_layout == "terminal-only" || workspace.workspace_active_tab == "terminal")
}

pub(super) fn terminal_workspace_chat_tab_active(s: &ShellState) -> bool {
    let workspace = selected_terminal_workspace(s);
    workspace.terminal_open && workspace.workspace_layout == "both" && workspace.workspace_active_tab == "chat"
}

pub(super) fn open_thread_chat_page_state(workspace: &mut state::TerminalWorkspaceState) {
    let open_in_workspace = workspace.terminal_open;
    workspace.entry_point = "chat".into();
    if open_in_workspace {
        workspace.workspace_layout = "both".into();
        workspace.workspace_active_tab = "chat".into();
    }
    normalize_terminal_workspace_state(workspace);
}

pub(super) fn open_thread_terminal_page_state(
    workspace: &mut state::TerminalWorkspaceState,
    terminal_only: Option<bool>,
) {
    let terminal_only = terminal_only.unwrap_or_else(|| {
        if workspace.entry_point == "terminal" {
            workspace.workspace_layout == "terminal-only"
        } else {
            true
        }
    });
    workspace.entry_point = "terminal".into();
    workspace.terminal_open = true;
    workspace.has_session = true;
    if terminal_only {
        workspace.workspace_layout = "terminal-only".into();
    }
    workspace.workspace_active_tab = "terminal".into();
    normalize_terminal_workspace_state(workspace);
}

fn close_workspace_chat_state(workspace: &mut state::TerminalWorkspaceState) {
    if workspace.workspace_layout == "terminal-only" {
        return;
    }
    workspace.workspace_layout = "terminal-only".into();
    workspace.workspace_active_tab = "terminal".into();
}

pub(super) fn open_terminal_workspace(s: &mut ShellState, terminal_only: bool) {
    let thread_id = s.terminal_thread_key();
    {
        let workspace = s.terminal_workspace_mut(&thread_id);
        workspace.terminal_open = true;
        workspace.has_session = true;
        if terminal_only {
            workspace.workspace_layout = "terminal-only".into();
        }
        workspace.workspace_active_tab = "terminal".into();
        normalize_terminal_workspace_state(workspace);
    }
    persist_terminal_workspaces(s);
    crate::commands::send(crate::commands::ShellCommand::TerminalOpen(true));
}

pub(super) fn toggle_terminal_workspace(s: &mut ShellState) {
    if terminal_workspace_terminal_tab_active(s) {
        let thread_id = s.terminal_thread_key();
        s.terminal_workspace_mut(&thread_id).terminal_open = false;
        persist_terminal_workspaces(s);
        return;
    }
    open_terminal_workspace(s, false);
}

pub(super) fn set_terminal_workspace_tab(s: &mut ShellState, tab: &str) {
    if !terminal_workspace_open(s) {
        return;
    }
    let thread_id = s.terminal_thread_key();
    let workspace = s.terminal_workspace_mut(&thread_id);
    if tab == "chat" {
        workspace.workspace_layout = "both".into();
        workspace.workspace_active_tab = "chat".into();
    } else {
        workspace.workspace_active_tab = "terminal".into();
    }
    normalize_terminal_workspace_state(workspace);
    persist_terminal_workspaces(s);
}

pub(crate) fn close_terminal_in_workspace_state(
    workspace: &mut state::TerminalWorkspaceState,
    terminal_id: &str,
) {
    if !workspace.terminal_ids.iter().any(|id| id == terminal_id) {
        return;
    }
    if workspace.terminal_ids.len() > 1 {
        workspace.terminal_ids.retain(|id| id != terminal_id);
        workspace.terminal_labels_by_id.remove(terminal_id);
        if workspace.active_terminal_id == terminal_id {
            workspace.active_terminal_id = workspace
                .terminal_ids
                .first()
                .cloned()
                .unwrap_or_else(|| "default".into());
        }
        return;
    }

    // Late close/output events still belong to the retired PTY, including across
    // renderer reconnects; upstream therefore replaces the final id instead of reusing it.
    let replacement = format!("terminal-{}", uuid::Uuid::new_v4());
    let entry_point = workspace.entry_point.clone();
    let layout = workspace.workspace_layout.clone();
    *workspace = state::TerminalWorkspaceState {
        entry_point,
        terminal_open: false,
        has_session: false,
        workspace_layout: layout,
        workspace_active_tab: "terminal".into(),
        terminal_ids: vec![replacement.clone()],
        terminal_labels_by_id: std::collections::HashMap::from([(
            replacement.clone(),
            "Terminal 1".into(),
        )]),
        active_terminal_id: replacement,
    };
}

fn terminal_close_confirmation_enabled(s: &ShellState) -> bool {
    s.settings_toggles
        .get("chats-confirm-terminal")
        .copied()
        .unwrap_or(true)
}

fn terminal_key_has_running_activity(s: &ShellState, thread_id: &str, terminal_id: &str) -> bool {
    let key = state::ShellState::terminal_storage_key(thread_id, terminal_id);
    s.terminal_activity_running.contains(&key)
}

pub(super) fn should_prompt_for_terminal_close(s: &ShellState, thread_id: &str, terminal_id: &str) -> bool {
    terminal_close_confirmation_enabled(s)
        && terminal_key_has_running_activity(s, thread_id, terminal_id)
}

pub(super) fn request_close_active_terminal(s: &mut ShellState) {
    let (thread_id, terminal_id) = s.workspace_terminal_key();
    if should_prompt_for_terminal_close(s, &thread_id, &terminal_id) {
        s.terminal_close_confirm = Some((thread_id, terminal_id));
        return;
    }
    crate::commands::send(crate::commands::ShellCommand::TerminalClose(true));
}

pub(super) fn close_terminal_workspace_view(s: &mut ShellState) {
    if !terminal_workspace_open(s) {
        return;
    }
    if terminal_workspace_chat_tab_active(s) {
        let thread_id = s.terminal_thread_key();
        {
            let workspace = s.terminal_workspace_mut(&thread_id);
            if workspace.entry_point == "chat" {
                workspace.terminal_open = false;
            } else {
                close_workspace_chat_state(workspace);
            }
        }
        persist_terminal_workspaces(s);
        return;
    }
    request_close_active_terminal(s);
}

#[cfg(test)]
mod terminal_search_tests;

#[cfg(test)]
mod terminal_workspace_state_tests;
