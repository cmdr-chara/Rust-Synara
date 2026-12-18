use crate::{El, Kit, ShellState, col, el, motion, platform_shortcut_label, row, text, type_};
use crate::settings::setting_row_anchor_id;

fn encode_when_text(when_ast: Option<&serde_json::Value>) -> Option<String> {
    let when_ast = when_ast?;
    match keybindingrules_rs::port::encode_keybinding_when(when_ast.clone()) {
        Ok(serde_json::Value::String(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

fn shortcut_assessment(
    s: &ShellState,
    recorder: &crate::state::ShortcutRecorderState,
) -> crate::keybindings::RecorderAssessment {
    let Some(shortcut) = recorder.recorded.as_ref() else {
        return crate::keybindings::RecorderAssessment::default();
    };
    #[cfg(target_os = "macos")]
    if recorder.command == "quickChat.toggle" && crate::quick_chat::accelerator(shortcut).is_none() {
        return crate::keybindings::RecorderAssessment {
            problem: Some("Choose a shortcut with ⌘ or ⌃ that macOS does not reserve.".into()),
            ..Default::default()
        };
    }
    // Once a save starts the dialog keeps judging against the bindings it
    // started from, exactly like the upstream frozen view: the edit itself
    // changes the live source underneath it.
    let keybindings = recorder
        .frozen_keybindings
        .as_ref()
        .unwrap_or(&s.keybindings);
    let default_keybindings = recorder
        .frozen_default_keybindings
        .as_ref()
        .unwrap_or(&s.default_keybindings);
    if recorder.numbered {
        crate::keybindings::evaluate_numbered_recorder_shortcut(
            keybindings,
            default_keybindings,
            shortcut,
            &recorder.commands,
            recorder.when_ast.as_ref(),
            &recorder.replacing_rules,
        )
    } else {
        crate::keybindings::evaluate_recorder_shortcut(
            keybindings,
            default_keybindings,
            shortcut,
            &recorder.command,
            recorder.when_ast.as_ref(),
            recorder.replacing_rule.as_ref(),
        )
    }
}

fn same_live_resolved_rule(rule: &serde_json::Value, bindings: &[serde_json::Value]) -> bool {
    let Some(identity) = crate::keybindings::resolved_rule_identity(rule) else {
        return false;
    };
    bindings.iter().any(|candidate| {
        crate::keybindings::resolved_rule_identity(candidate).as_deref() == Some(identity.as_str())
    })
}

/// Whether the row/binding that opened the recorder still exists in the live
/// editor model. Saving is deliberately unfrozen: external edits must not be
/// overwritten from a stale snapshot.
pub(super) fn shortcut_recorder_stale(
    s: &ShellState,
    recorder: &crate::state::ShortcutRecorderState,
) -> bool {
    if recorder.frozen_keybindings.is_some() {
        return false;
    }
    if recorder.numbered {
        let commands = recorder
            .commands
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        // Exploding a numbered family removes the grouped row that opened the
        // dialog, even when every member command still exists.
        return crate::keybindings::numbered_family_rule_groups(&s.keybindings, &commands).is_none();
    }
    if let Some(replacing) = recorder.replacing_rule.as_ref() {
        return !same_live_resolved_rule(replacing, &s.keybindings);
    }
    false
}

fn freeze_shortcut_recorder_for_save(s: &mut ShellState) {
    if let Some(recorder) = &mut s.shortcut_recorder {
        if recorder.frozen_keybindings.is_none() {
            recorder.frozen_keybindings = Some(s.keybindings.clone());
            recorder.frozen_default_keybindings = Some(s.default_keybindings.clone());
        }
        recorder.saving = true;
        recorder.error.clear();
    }
}

pub(super) fn submit_shortcut_recorder(s: &mut ShellState) -> bool {
    let Some(recorder) = s.shortcut_recorder.clone() else {
        return false;
    };
    let Some(shortcut) = recorder.recorded.clone() else {
        return false;
    };
    let assessment = shortcut_assessment(s, &recorder);
    if !assessment.ready() || recorder.unsupported_key || shortcut_recorder_stale(s, &recorder) {
        return false;
    }

    let mut candidates = Vec::new();
    if recorder.numbered {
        for (index, command) in recorder.commands.iter().enumerate() {
            let mut member_shortcut = shortcut.clone();
            if let Some(object) = member_shortcut.as_object_mut() {
                object.insert("key".into(), serde_json::json!((index + 1).to_string()));
            }
            let Some(key) = crate::keybindings::keybinding_value_from_shortcut(&member_shortcut) else {
                if let Some(recorder) = &mut s.shortcut_recorder {
                    recorder.error = "That key cannot be saved as a shortcut.".into();
                }
                return true;
            };
            candidates.push((command.clone(), key, recorder.replacing_rules.get(index).cloned()));
        }
    } else {
        let Some(key) = crate::keybindings::keybinding_value_from_shortcut(&shortcut) else {
            if let Some(recorder) = &mut s.shortcut_recorder {
                recorder.error = "That key cannot be saved as a shortcut.".into();
            }
            return true;
        };
        candidates.push((recorder.command.clone(), key, recorder.replacing_rule.clone()));
    }

    let mut edits = Vec::new();
    for conflict in assessment.conflicts {
        if let Some(encoded) = crate::keybindings::encode_keybinding_rule(&conflict) {
            edits.push(serde_json::json!({ "type": "remove", "rule": encoded }));
        }
    }
    for (command, key, replacing_rule) in candidates {
        let mut rule = serde_json::json!({
            "command": command,
            "key": key,
        });
        if let Some(when) = encode_when_text(recorder.when_ast.as_ref()) {
            rule.as_object_mut().map(|object| object.insert("when".into(), serde_json::json!(when)));
        }
        let mut set = serde_json::json!({ "type": "set", "rule": rule });
        if let Some(replacing) = replacing_rule.as_ref().and_then(crate::keybindings::encode_keybinding_rule) {
            set.as_object_mut().map(|object| object.insert("replacing".into(), replacing));
        }
        edits.push(set);
    }
    freeze_shortcut_recorder_for_save(s);
    crate::commands::send(crate::commands::ShellCommand::EditKeybindings(edits));
    true
}

fn shortcut_commands_customized(s: &ShellState, commands: &[String]) -> bool {
    commands.iter().any(|command| {
        !crate::keybindings::command_matches_defaults(
            &s.keybindings,
            &s.default_keybindings,
            command,
        )
    })
}

fn shortcut_reset_takeovers_for_commands(
    s: &ShellState,
    commands: &[String],
) -> Vec<serde_json::Value> {
    let mut takeovers = Vec::new();
    for command in commands {
        for rule in crate::keybindings::reset_takeover_rules(
            &s.keybindings,
            &s.default_keybindings,
            command,
        ) {
            if !takeovers.iter().any(|existing| {
                crate::keybindings::resolved_rule_identity(existing)
                    == crate::keybindings::resolved_rule_identity(&rule)
            }) {
                takeovers.push(rule);
            }
        }
    }
    takeovers
}

fn shortcut_rule_when(rule: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    rule.and_then(|rule| rule.get("whenAst").cloned())
        .filter(|when| !when.is_null())
}

fn open_shortcut_recorder_with_when(
    s: &mut ShellState,
    command: &str,
    label: &str,
    caption: &str,
    replacing_rule: Option<serde_json::Value>,
    inherited_when: Option<serde_json::Value>,
) {
    // Upstream `defaultWhenFor`: prefer the command's shipped scope so moved
    // shortcuts keep yielding to focused surfaces, then fall back to the
    // command's existing customized scope.
    let fallback_when = crate::keybindings::visible_rules_for_command(&s.default_keybindings, command)
        .first()
        .copied()
        .or_else(|| crate::keybindings::visible_rules_for_command(&s.keybindings, command).first().copied());
    let when_ast = shortcut_rule_when(replacing_rule.as_ref())
        .or(inherited_when)
        .or_else(|| shortcut_rule_when(fallback_when));
    s.shortcut_reset_all_confirm = false;
    s.shortcut_reset_focus_pending = false;
    let initial_recorded = replacing_rule
        .as_ref()
        .and_then(|rule| rule.get("shortcut"))
        .cloned();
    let replacing_rules = replacing_rule.clone().into_iter().collect();
    s.shortcut_recorder = Some(crate::state::ShortcutRecorderState {
        command: command.to_string(),
        commands: vec![command.to_string()],
        numbered: false,
        label: label.to_string(),
        caption: caption.to_string(),
        replacing_rule,
        replacing_rules,
        when_ast,
        recorded: initial_recorded,
        error: String::new(),
        saving: false,
        reset_confirm: false,
        held_modifiers: rune::Mods::default(),
        captured_since_modifiers: false,
        typed_character: None,
        unsupported_key: false,
        pressed_until: None,
        focus_pending: true,
        frozen_keybindings: None,
        frozen_default_keybindings: None,
    });
}

fn open_numbered_shortcut_recorder_with_when(
    s: &mut ShellState,
    commands: Vec<String>,
    label: &str,
    caption: &str,
    replacing_rules: Vec<serde_json::Value>,
    inherited_when: Option<serde_json::Value>,
) {
    let lead_command = commands.first().cloned().unwrap_or_default();
    let lead_replacing = replacing_rules.first().cloned();
    let fallback_when = crate::keybindings::visible_rules_for_command(&s.default_keybindings, &lead_command)
        .first()
        .copied()
        .or_else(|| crate::keybindings::visible_rules_for_command(&s.keybindings, &lead_command).first().copied());
    let when_ast = shortcut_rule_when(lead_replacing.as_ref())
        .or(inherited_when)
        .or_else(|| shortcut_rule_when(fallback_when));
    s.shortcut_reset_all_confirm = false;
    s.shortcut_reset_focus_pending = false;
    let initial_recorded = lead_replacing
        .as_ref()
        .and_then(|rule| rule.get("shortcut"))
        .cloned();
    s.shortcut_recorder = Some(crate::state::ShortcutRecorderState {
        command: lead_command,
        commands,
        numbered: true,
        label: label.to_string(),
        caption: caption.to_string(),
        replacing_rule: lead_replacing,
        replacing_rules,
        when_ast,
        recorded: initial_recorded,
        error: String::new(),
        saving: false,
        reset_confirm: false,
        held_modifiers: rune::Mods::default(),
        captured_since_modifiers: false,
        typed_character: None,
        unsupported_key: false,
        pressed_until: None,
        focus_pending: true,
        frozen_keybindings: None,
        frozen_default_keybindings: None,
    });
}

pub(super) fn open_shortcut_recorder(
    s: &mut ShellState,
    command: &str,
    label: &str,
    caption: &str,
    replacing_rule: Option<serde_json::Value>,
) {
    open_shortcut_recorder_with_when(s, command, label, caption, replacing_rule, None);
}

fn remove_shortcut_rules(rules: &[serde_json::Value]) {
    let edits: Vec<serde_json::Value> = rules
        .iter()
        .filter_map(crate::keybindings::encode_keybinding_rule)
        .map(|encoded| serde_json::json!({ "type": "remove", "rule": encoded }))
        .collect();
    if !edits.is_empty() {
        crate::commands::send(crate::commands::ShellCommand::EditKeybindings(edits));
    }
}

pub(super) fn set_row_shortcut(
    label: &str,
    caption: &str,
    row_key: &str,
    commands: Vec<String>,
    numbered: bool,
    bindings: Vec<(String, Vec<serde_json::Value>)>,
    k: &Kit,
) -> El {
    // Upstream keyboard-shortcuts row: bold label + caption, one keycap per
    // binding, then edit/add/remove controls. In the Electron UI add is a
    // hover-only plus on the last binding; Rune keeps it visible for native
    // discoverability while preserving the same actions.
    let mut keys_col = col().key(format!("skc-{row_key}-bindings"))
        .gap(4.0);
    if bindings.is_empty() {
        let commands_open = commands.clone();
        let command_open = commands.first().cloned().unwrap_or_default();
        let label_open = label.to_string();
        let caption_open = caption.to_string();
        keys_col = keys_col.child(
            row().key(format!("skc-{row_key}-unassigned"))
                .gap(6.0)
                .items_center()
                .child(
                    row().key(format!("skc-{row_key}-empty-cap"))
                        .px(10.0)
                        .py(4.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_01)
                        .child(text("Unassigned".to_string()).font(type_::mono_caption()).color(k.c.text_muted)),
                )
                .child(
                    el().key(format!("skc-{row_key}-assign"))
                        .role("button")
                        .label(format!("Set shortcut for {label}"))
                        .w(22.0).h(22.0).center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PENCIL_LINE, 11.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            if numbered {
                                open_numbered_shortcut_recorder_with_when(
                                    s,
                                    commands_open.clone(),
                                    &label_open,
                                    &caption_open,
                                    Vec::new(),
                                    None,
                                );
                            } else {
                                open_shortcut_recorder(s, &command_open, &label_open, &caption_open, None);
                            }
                        }),
                ),
        );
    } else {
        let binding_count = bindings.len();
        for (index, (keys, rules)) in bindings.into_iter().enumerate() {
            let edit_commands = commands.clone();
            let edit_command = commands.first().cloned().unwrap_or_default();
            let edit_label = label.to_string();
            let edit_caption = caption.to_string();
            let edit_rules = rules.clone();
            let remove_rules = rules.clone();
            let mut binding_row = row().key(format!("skc-{row_key}-{index}"))
                .gap(5.0)
                .items_center()
                .child(
                    row().key(format!("skc-{row_key}-{index}-cap"))
                        .px(10.0)
                        .py(4.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_01)
                        .child(text(keys).font(type_::mono_caption()).color(k.c.text_base)),
                )
                .child(
                    el().key(format!("skc-{row_key}-{index}-edit"))
                        .role("button")
                        .label(format!("Edit shortcut for {label}"))
                        .w(22.0).h(22.0).center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PENCIL_LINE, 11.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            if numbered {
                                open_numbered_shortcut_recorder_with_when(
                                    s,
                                    edit_commands.clone(),
                                    &edit_label,
                                    &edit_caption,
                                    edit_rules.clone(),
                                    None,
                                );
                            } else {
                                open_shortcut_recorder(
                                    s,
                                    &edit_command,
                                    &edit_label,
                                    &edit_caption,
                                    edit_rules.first().cloned(),
                                );
                            }
                        }),
                );
            if index + 1 == binding_count {
                let add_commands = commands.clone();
                let add_command = commands.first().cloned().unwrap_or_default();
                let add_label = label.to_string();
                let add_caption = caption.to_string();
                let add_rules = rules.clone();
                binding_row = binding_row.child(
                    el().key(format!("skc-{row_key}-{index}-add"))
                        .role("button")
                        .label(format!("Add shortcut for {label}"))
                        .w(22.0).h(22.0).center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 11.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            // Adding inherits this binding's `when` scope without replacing it,
                            // matching the upstream plus action.
                            let inherited_when = shortcut_rule_when(add_rules.first());
                            if numbered {
                                open_numbered_shortcut_recorder_with_when(
                                    s,
                                    add_commands.clone(),
                                    &add_label,
                                    &add_caption,
                                    Vec::new(),
                                    inherited_when,
                                );
                            } else {
                                open_shortcut_recorder_with_when(
                                    s,
                                    &add_command,
                                    &add_label,
                                    &add_caption,
                                    None,
                                    inherited_when,
                                );
                            }
                        }),
                );
            }
            binding_row = binding_row.child(
                el().key(format!("skc-{row_key}-{index}-remove"))
                    .role("button")
                    .label(format!("Remove shortcut for {label}"))
                    .w(22.0).h(22.0).center()
                    .radius(6.0)
                    .child(rune::icon(&rune_theme_opencode::icons::TRASH, 11.0).color(k.c.text_muted))
                    .on_press(move |_s: &mut ShellState| {
                        remove_shortcut_rules(&remove_rules);
                    }),
            );
            keys_col = keys_col.child(binding_row);
        }
    }

    row().key(setting_row_anchor_id(label))
        .w_full()
        .py(8.0)
        .gap(12.0)
        .items_center()
        .child(
            col().key(format!("skc-{row_key}-l"))
                .grow(1.0)
                .gap(2.0)
                .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
                .child(text(caption.to_string()).w(420.0).wrap().font(type_::mono_caption()).color(k.c.text_muted)),
        )
        .child(keys_col)
        .into()
}

pub(super) fn shortcut_catalog_rows() -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    vec![
        ("sidebar.toggle", "Toggle sidebar", "Collapse or reveal the sidebar shell.", platform_shortcut_label("\u{2318}B", "Ctrl+B")),
        ("sidebar.addProject", "Add project", "Open the Create project dialog to import a local folder.", platform_shortcut_label("\u{21e7}\u{2318}O", "Ctrl+Shift+O")),
        ("sidebar.search", "Search projects and threads", "Open the sidebar search palette from anywhere in the app.", platform_shortcut_label("\u{2318}K", "Ctrl+K")),
        ("sidebar.activity", "Toggle Activity", "Show or hide running tasks, completed work, and items that need attention.", platform_shortcut_label("\u{2325}\u{2318}U", "Ctrl+Alt+U")),
        ("sidebar.importThread", "Import thread", "Bring an existing conversation into the current workspace.", platform_shortcut_label("\u{2318}I", "Ctrl+I")),
        ("space.previous", "Previous space", "Switch to the previous project space and restore its last working context.", platform_shortcut_label("\u{2325}\u{2318}Left", "Ctrl+Alt+Left")),
        ("space.next", "Next space", "Switch to the next project space and restore its last working context.", platform_shortcut_label("\u{2325}\u{2318}Right", "Ctrl+Alt+Right")),
        ("terminal.toggle", "Toggle terminal", "Show or hide the terminal for the current thread.", platform_shortcut_label("\u{2318}J", "Ctrl+J")),
        ("terminal.workspace.newFullWidth", "New full-width terminal", "Open a terminal workspace using the full chat width.", platform_shortcut_label("\u{21e7}\u{2318}J", "Ctrl+Shift+J")),
        ("terminal.close", "Close terminal", "Close the active terminal session.", platform_shortcut_label("\u{2318}W", "Ctrl+W")),
        ("browser.toggle", "Toggle browser", "Show or hide the embedded browser dock.", platform_shortcut_label("\u{21e7}\u{2318}B", "Ctrl+Shift+B")),
        ("sidechat.toggle", "Toggle side chat", "Show or hide the side chat dock.", platform_shortcut_label("\u{2325}\u{2318}S", "Ctrl+Alt+S")),
        ("chat.new", "New thread", "Start a fresh thread in the current project, or the most recent one.", platform_shortcut_label("\u{2318}N", "Ctrl+N")),
        ("chat.newLatestProject", "New thread in latest project", "Jump back into the most recently used project with a new thread.", platform_shortcut_label("\u{21e7}\u{2318}N", "Ctrl+Shift+N")),
        ("chat.newChat", "New chat", "Open the empty chat landing view.", platform_shortcut_label("\u{2325}\u{2318}N", "Ctrl+Alt+N")),
        ("chat.newTerminal", "New terminal thread", "Create a thread that opens directly into terminal mode.", platform_shortcut_label("\u{21e7}\u{2318}T", "Ctrl+Shift+T")),
        ("chat.newClaude", "New Claude thread", "Start a fresh thread with Claude selected.", platform_shortcut_label("\u{2325}\u{2318}C", "Ctrl+Alt+C")),
        ("chat.newCodex", "New Codex thread", "Start a fresh thread with Codex selected.", platform_shortcut_label("\u{2325}\u{2318}X", "Ctrl+Alt+X")),
        ("threadTab.close", "Close tab", "Close the current thread tab.", platform_shortcut_label("\u{2318}W", "Ctrl+W")),
        ("modelPicker.toggle", "Model picker", "Open the composer provider and model picker.", platform_shortcut_label("\u{21e7}\u{2318}M", "Ctrl+Shift+M")),
        ("model.next", "Next model", "Cycle to the next model for the active provider.", platform_shortcut_label("\u{2325}]", "Alt+]")),
        ("model.previous", "Previous model", "Cycle to the previous model for the active provider.", platform_shortcut_label("\u{2325}[", "Alt+[")),
        ("composer.focus.toggle", "Focus composer", "Move keyboard focus to the composer.", platform_shortcut_label("\u{2318}L", "Ctrl+L")),
        ("chat.find", "Find in chat", "Search within the current conversation.", platform_shortcut_label("\u{2318}F", "Ctrl+F")),
        ("settings.usage", "Usage settings", "Open Usage in Settings.", platform_shortcut_label("\u{21e7}\u{2318}U", "Ctrl+Shift+U")),
        ("thread.copyId", "Copy thread ID", "Copy the current thread's identifier.", platform_shortcut_label("\u{21e7}\u{2318}C", "Ctrl+Shift+C")),
        ("thread.archive", "Archive thread", "Archive the current thread.", platform_shortcut_label("\u{2325}\u{21e7}\u{2318}A", "Ctrl+Alt+Shift+A")),
        ("chat.visible.next", "Next visible chat", "Move to the next visible chat.", platform_shortcut_label("\u{21e7}\u{2318}]", "Ctrl+Shift+]")),
        ("chat.visible.previous", "Previous visible chat", "Move to the previous visible chat.", platform_shortcut_label("\u{21e7}\u{2318}[", "Ctrl+Shift+[")),
        ("chat.attention.next", "Next chat needing attention", "Open the next chat that needs input or review.", platform_shortcut_label("\u{2325}\u{2318}A", "Ctrl+Alt+A")),
        ("space.jump.1", "Jump to Void", "Switch straight to the Void tab of the space switcher.", ""),
        ("space.jump.2", "Jump to space 2", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.3", "Jump to space 3", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.4", "Jump to space 4", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.5", "Jump to space 5", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.6", "Jump to space 6", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.7", "Jump to space 7", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.8", "Jump to space 8", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.9", "Jump to space 9", "Switch straight to this tab of the space switcher.", ""),
        ("chat.newCursor", "New Cursor thread", "Start a fresh thread with Cursor selected.", ""),
        ("chat.split", "Split chat", "Open the current conversation in a second pane.", ""),
        ("rightDock.toggle", "Toggle right dock", "Show or hide the right dock.", ""),
        ("rightDock.terminal", "Toggle dock terminal", "Show or hide the terminal in the right dock.", ""),
        #[cfg(target_os = "macos")]
        ("quickChat.toggle", "Quick chat", "Open a new compact chat from any app.", ""),
        ("editor.commands", "Editor commands", "Show the editor command palette.", ""),
        ("editor.rename", "Rename symbol", "Rename the symbol at the cursor.", ""),
        ("editor.findReferences", "Find all references", "Show references to the selected symbol.", ""),
        ("editor.goToDefinition", "Go to definition", "Open the selected symbol's definition.", ""),
        ("editor.goToSymbol", "Go to symbol", "Find a symbol in the current file.", ""),
        ("editor.goToLine", "Go to line", "Jump to a line and column in the editor.", ""),
        ("editor.problems", "Problems", "Show diagnostics for the current file.", ""),
        ("editor.quickFix", "Quick fix", "Show available fixes at the cursor.", ""),
        ("editor.debug.start", "Start debugging", "Start a debugger session.", ""),
        ("editor.debug.stop", "Stop debugging", "Stop the active debugger session.", ""),
        ("editor.debug.toggleBreakpoint", "Toggle breakpoint", "Add or remove a breakpoint at the current line.", ""),
        ("editor.debug.stepOver", "Step over", "Run the next line without entering a function.", ""),
        ("editor.debug.stepInto", "Step into", "Enter the next function call.", ""),
        ("editor.debug.stepOut", "Step out", "Run to the end of the current function.", ""),
        ("view.recent.previous", "Previous recent view", "Cycle backward through recently opened primary views.", ""),
        ("view.recent.next", "Next recent view", "Cycle forward through recently opened primary views.", ""),
        ("model.effort.next", "Next model effort", "Cycle the model's available effort levels and briefly show the selected level.", ""),
        ("traitsPicker.toggle", "Reasoning picker", "Open the composer reasoning and trait controls.", ""),
        ("search.files", "Search files", "Open the workspace file-name search palette.", ""),
        ("search.content", "Search snippets", "Open the workspace content search palette across file snippets.", ""),
        ("terminal.new", "Focus terminal", "Open or focus the terminal panel for this thread.", ""),
        ("terminal.workspace.terminal", "Terminal tab", "Switch the terminal workspace to the terminal tab.", ""),
        ("terminal.workspace.chat", "Chat tab", "Switch the terminal workspace to the chat tab.", ""),
        ("terminal.workspace.closeActive", "Close active terminal", "Close the active terminal workspace tab.", ""),
        ("diff.toggle", "Toggle diff", "Open or close the working tree diff panel.", ""),
        ("diff.change.next", "Next change", "Jump the diff viewport to the next changed file.", ""),
        ("diff.change.previous", "Previous change", "Jump the diff viewport to the previous changed file.", ""),
        ("device.toggle", "Toggle iOS Simulator", "Reveal the iOS Simulator panel for the active thread. macOS servers only.", ""),
        ("thread.snooze", "Snooze thread", "Open the snooze date and time picker for the active chat.", ""),
        ("thread.markUnread", "Mark thread unread", "Mark the active chat unread and restore its dismissed notification.", ""),
        ("threadTab.previous", "Previous tab", "Switch to the open thread tab on the left of the active one.", ""),
        ("threadTab.next", "Next tab", "Switch to the open thread tab on the right of the active one.", ""),
        ("threadTab.jump.1", "Jump to tab 1", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.2", "Jump to tab 2", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.3", "Jump to tab 3", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.4", "Jump to tab 4", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.5", "Jump to tab 5", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.6", "Jump to tab 6", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.7", "Jump to tab 7", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.8", "Jump to tab 8", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.9", "Jump to tab 9", "Switch straight to an open thread tab, counted from the left.", ""),
        ("thread.jump.1", "Jump to visible thread 1", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.2", "Jump to visible thread 2", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.3", "Jump to visible thread 3", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.4", "Jump to visible thread 4", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.5", "Jump to visible thread 5", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.6", "Jump to visible thread 6", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.7", "Jump to visible thread 7", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.8", "Jump to visible thread 8", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.9", "Jump to visible thread 9", "Focus a visible thread directly from the sidebar number row.", ""),
        ("editor.openFavorite", "Open in favorite editor", "Send the current thread or workspace target to your preferred editor.", ""),
        ("git.commitAndPush", "Commit and push", "Commit pending changes and push the active thread's repo.", ""),
        ("editor.file.save", "Save file", "Save the file open in the editor.", platform_shortcut_label("\u{2318}S", "Ctrl+S")),
    ]
}

fn shortcut_command_label(command: &str) -> String {
    for (prefix, noun) in [
        ("threadTab.jump.", "tab"),
        ("thread.jump.", "visible thread"),
        ("space.jump.", "space"),
    ] {
        if let Some(number) = command.strip_prefix(prefix) {
            if number.len() == 1 && number.bytes().all(|byte| (b'1'..=b'9').contains(&byte)) {
                if prefix == "space.jump." && number == "1" {
                    return "Jump to Void".into();
                }
                return format!("Jump to {noun} {number}");
            }
        }
    }
    shortcut_catalog_rows()
        .into_iter()
        .find(|(candidate, _, _, _)| *candidate == command)
        .map(|(_, label, _, _)| label.to_string())
        .unwrap_or_else(|| command.to_string())
}

fn join_recorder_phrases(phrases: &[String]) -> String {
    match phrases.len() {
        0 => String::new(),
        1 => phrases[0].clone(),
        2 => phrases.join(" and "),
        count => format!("{}, {} and {} more", phrases[0], phrases[1], count - 2),
    }
}

fn join_recorder_labels(labels: &[String]) -> String {
    let quoted = labels
        .iter()
        .map(|label| format!("“{label}”"))
        .collect::<Vec<_>>();
    join_recorder_phrases(&quoted)
}

/// Splits a display chord into one label per physical keycap. Windows labels
/// use '+' as a separator, with a trailing '+' meaning the key itself; macOS
/// labels are modifier glyphs followed by the final key.
pub(super) fn split_shortcut_label_for_keycaps(label: &str) -> Vec<String> {
    if cfg!(target_os = "macos") {
        let chars = label.chars().collect::<Vec<_>>();
        let mut parts = Vec::new();
        let mut index = 0;
        while index < chars.len()
            && matches!(chars[index], '\u{2303}' | '\u{2325}' | '\u{21e7}' | '\u{2318}')
        {
            parts.push(chars[index].to_string());
            index += 1;
        }
        let key = chars[index..].iter().collect::<String>();
        if !key.is_empty() {
            parts.push(key);
        }
        return parts;
    }

    // A modifier-only preview ends in the separator because there is no key
    // yet. Strip that dangling separator, while preserving "Ctrl++" (the plus
    // key) and a lone plus key.
    let label = if label.len() > 1 && label.ends_with('+') && !label.ends_with("++") {
        &label[..label.len() - 1]
    } else {
        label
    };
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, character) in label.char_indices() {
        if character == '+' && index + 1 < label.len() {
            if index > start {
                parts.push(label[start..index].to_string());
            }
            start = index + 1;
        }
    }
    if start < label.len() {
        parts.push(label[start..].to_string());
    }
    parts
}

pub(super) fn recorder_mods_have_any(mods: rune::Mods) -> bool {
    mods.shift || mods.alt || mods.ctrl || mods.logo
}

fn shortcut_from_recorder_mods(mods: rune::Mods) -> serde_json::Value {
    let is_mac = cfg!(target_os = "macos");
    serde_json::json!({
        "key": "",
        "modKey": if is_mac { mods.logo } else { mods.ctrl },
        "metaKey": if is_mac { false } else { mods.logo },
        "ctrlKey": if is_mac { mods.ctrl } else { false },
        "altKey": mods.alt,
        "shiftKey": mods.shift,
    })
}

fn recorder_shortcut_label(
    recorder: &crate::state::ShortcutRecorderState,
    shortcut: &serde_json::Value,
) -> String {
    if recorder.numbered {
        let mut display = shortcut.clone();
        if let Some(object) = display.as_object_mut() {
            object.insert("key".into(), serde_json::json!("1"));
        }
        format!("{}–9", crate::keybindings::format_shortcut_label(&display))
    } else {
        crate::keybindings::format_shortcut_label(shortcut)
    }
}

fn shortcut_recorder_keycap(
    key: String,
    label: String,
    pressed: bool,
    pending: bool,
    k: &Kit,
    dark: bool,
) -> El {
    let characters = label.chars().count();
    let width = if characters > 1 {
        (28.0 + characters as f32 * 7.2).max(48.0)
    } else {
        48.0
    };
    let skirt = if dark {
        crate::theme::c("#00000099")
    } else {
        crate::theme::c("#20212424")
    };
    let cap_top = if dark { k.c.layer_02 } else { k.c.layer_01 };
    let cap_bottom = if dark { k.c.layer_01 } else { k.c.layer_02 };
    el().key(key)
        .w(width)
        .h(51.0)
        .radius(9.0)
        .fill(skirt)
        .opacity(if pending { 0.45 } else { 1.0 })
        .child(
            el().key(format!("{}-cap", label.replace(' ', "-")))
                .w(width)
                .h(48.0)
                .center()
                .radius(9.0)
                .border(1.0, k.c.border_base)
                .linear_gradient(
                    90.0f32.to_radians(),
                    [(0.0, cap_top), (1.0, cap_bottom)],
                )
                .offset(0.0, if pressed { 3.0 } else { 0.0 })
                .child(
                    text(label)
                        .font(rune::TextStyle::new(14.0, 500.0))
                        .color(k.c.text_base),
                ),
        )
}

fn shortcut_recorder_status_row(
    body: String,
    tone: &str,
    k: &Kit,
    dark: bool,
) -> El {
    let (color, icon) = match tone {
        "problem" => (crate::theme::c("#e5484d"), Some(&rune_theme_opencode::icons::WARNING)),
        "warning" => (
            crate::theme::c(if dark { "#f4c06a" } else { "#8a5a19" }),
            Some(&rune_theme_opencode::icons::WARNING),
        ),
        "success" => (
            crate::theme::c("#22c55e"),
            Some(&rune_theme_opencode::icons::CIRCLE_CHECK),
        ),
        _ => (k.c.text_muted, None),
    };
    let has_icon = icon.is_some();
    let mut status = row().key("shortcut-recorder-status")
        .w_full()
        .min_h(36.0)
        .items_start()
        .gap(6.0);
    if let Some(icon) = icon {
        status = status.child(
            el().key("shortcut-recorder-status-icon")
                .w(14.0)
                .h(18.0)
                .center()
                .child(rune::icon(icon, 14.0).color(color)),
        );
    }
    let body_color = if tone == "success" { k.c.text_base } else { color };
    status
        .child(
            text(body)
                .w(if has_icon { 316.0 } else { 330.0 })
                .wrap()
                .font(type_::ui_sm())
                .color(body_color),
        )
        .into()
}

pub(super) fn shortcut_recorder_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let Some(recorder) = s.shortcut_recorder.clone() else {
        return el().key("shortcut-recorder-none").w(0.0).h(0.0).into();
    };
    let dark = s.ui_dark_theme();
    let stale = shortcut_recorder_stale(s, &recorder);
    let assessment = shortcut_assessment(s, &recorder);
    let has_recorded = recorder.recorded.is_some();
    let valid = has_recorded && assessment.ready() && !recorder.unsupported_key && !stale;
    let conflicts = if valid { assessment.conflicts.clone() } else { Vec::new() };
    let problem = if stale {
        Some("This shortcut changed while the dialog was open. Close it and try again.".to_string())
    } else if recorder.unsupported_key {
        Some("That key can't be used in a shortcut. Try another.".to_string())
    } else if !recorder.error.is_empty() {
        Some(recorder.error.clone())
    } else {
        assessment.problem.clone()
    };

    let title = recorder.label.clone();
    let instructions = if recorder.replacing_rule.is_some() {
        "Press the new keys to change its shortcut."
    } else {
        "Choose the keys that run it."
    };
    let customized = s.keybindings_loaded && shortcut_commands_customized(s, &recorder.commands);
    let can_reset = customized && !stale;
    let reset_takeovers = if can_reset {
        shortcut_reset_takeovers_for_commands(s, &recorder.commands)
    } else {
        Vec::new()
    };
    let confirm_reset = recorder.reset_confirm && !reset_takeovers.is_empty();
    let reset_warning = if confirm_reset && problem.is_none() {
        let parts = reset_takeovers
            .iter()
            .map(|rule| {
                let shortcut = rule
                    .get("shortcut")
                    .map(crate::keybindings::format_shortcut_label)
                    .unwrap_or_else(|| "shortcut".into());
                let label = rule
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .map(shortcut_command_label)
                    .unwrap_or_else(|| "another command".into());
                format!("{shortcut} from “{label}”")
            })
            .collect::<Vec<_>>();
        format!("Resetting takes back {}.", join_recorder_phrases(&parts))
    } else {
        String::new()
    };

    let shortcut_status_label = recorder
        .recorded
        .as_ref()
        .map(|shortcut| recorder_shortcut_label(&recorder, shortcut))
        .unwrap_or_default();
    let mut conflict_labels = Vec::<String>::new();
    for rule in &conflicts {
        if let Some(command) = rule.get("command").and_then(serde_json::Value::as_str) {
            let label = shortcut_command_label(command);
            if !conflict_labels.contains(&label) {
                conflict_labels.push(label);
            }
        }
    }
    let caution = if valid {
        recorder
            .recorded
            .as_ref()
            .zip(recorder.typed_character.as_ref())
            .map(|(shortcut, character)| {
                format!(
                    "On your keyboard, {} types “{}”. Saving it stops those keys from typing it.",
                    recorder_shortcut_label(&recorder, shortcut),
                    character
                )
            })
    } else {
        None
    };

    let (status_body, status_tone) = if let Some(problem) = problem.as_ref() {
        (problem.clone(), "problem")
    } else if !reset_warning.is_empty() {
        (reset_warning.clone(), "warning")
    } else if valid {
        let conflict_text = if conflict_labels.is_empty() {
            String::new()
        } else {
            format!(
                "{shortcut_status_label} already runs {}. Saving moves it here.",
                join_recorder_labels(&conflict_labels)
            )
        };
        if !conflict_text.is_empty() || caution.is_some() {
            let body = match (conflict_text.is_empty(), caution) {
                (false, Some(caution)) => format!("{conflict_text} {caution}"),
                (false, None) => conflict_text,
                (true, Some(caution)) => caution,
                (true, None) => String::new(),
            };
            (body, "warning")
        } else {
            (format!("{shortcut_status_label} is available"), "success")
        }
    } else if recorder.numbered {
        ("Hold the modifiers, then press any number key.".to_string(), "muted")
    } else if cfg!(target_os = "macos") {
        ("Use ⌘, ⌥ or ⌃ with any key, or an F-key on its own.".to_string(), "muted")
    } else {
        ("Use Ctrl or Alt with any key, or an F-key on its own.".to_string(), "muted")
    };

    let pressed = recorder
        .pressed_until
        .is_some_and(|deadline| deadline > std::time::Instant::now());
    let previewing = recorder_mods_have_any(recorder.held_modifiers) && !recorder.captured_since_modifiers;
    let mut keycaps = row().key("shortcut-recorder-keycaps")
        .items_center()
        .gap(8.0);
    if previewing {
        let preview = shortcut_from_recorder_mods(recorder.held_modifiers);
        let preview_label = crate::keybindings::format_shortcut_label(&preview);
        for (index, label) in split_shortcut_label_for_keycaps(&preview_label).into_iter().enumerate() {
            keycaps = keycaps.child(shortcut_recorder_keycap(
                format!("shortcut-recorder-preview-cap-{index}"),
                label,
                true,
                false,
                k,
                dark,
            ));
        }
        keycaps = keycaps.child(shortcut_recorder_keycap(
            "shortcut-recorder-pending-cap".into(),
            if recorder.numbered { "1–9".into() } else { " ".into() },
            false,
            true,
            k,
            dark,
        ));
    } else if let Some(shortcut) = recorder.recorded.as_ref() {
        let display_label = recorder_shortcut_label(&recorder, shortcut);
        for (index, label) in split_shortcut_label_for_keycaps(&display_label).into_iter().enumerate() {
            keycaps = keycaps.child(shortcut_recorder_keycap(
                format!("shortcut-recorder-cap-{index}"),
                label,
                pressed,
                false,
                k,
                dark,
            ));
        }
    } else {
        keycaps = keycaps.child(
            text("Type a shortcut".to_string())
                .font(type_::body())
                .color(k.c.text_faint),
        );
    }

    let well_label = recorder
        .recorded
        .as_ref()
        .map(|shortcut| recorder_shortcut_label(&recorder, shortcut))
        .unwrap_or_else(|| "Type a shortcut".into());

    let mut content = col().key("shortcut-recorder-content")
        .gap(12.0)
        .child(
            row().key("shortcut-recorder-head")
                .w_full()
                .items_center()
                .gap(12.0)
                .child(
                    el().key("shortcut-recorder-icon")
                        .w(36.0)
                        .h(36.0)
                        .center()
                        .radius(9.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_02)
                        .child(rune::icon(&rune_theme_opencode::icons::KEYBOARD, 18.0).color(k.c.text_base)),
                )
                .child(
                    col().key("shortcut-recorder-titlecol")
                        .grow(1.0)
                        .gap(2.0)
                        .child(text(title).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
                        .child(text(instructions.to_string()).w(292.0).wrap().font(type_::ui_sm()).color(k.c.text_muted)),
                ),
        )
        .child(
            el().key("shortcut-recorder-well")
                .role("group")
                .label(well_label)
                .focusable(true)
                .tab_index(-1)
                .no_focus_ring()
                .w_full()
                .h(88.0)
                .center()
                .radius(12.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                    let should_focus = if let Some(recorder) = &mut s.shortcut_recorder {
                        if recorder.focus_pending {
                            recorder.focus_pending = false;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if should_focus {
                        tx.focus_when_shown("shortcut-recorder-well", false);
                    }
                })
                .child(keycaps),
        )
        .child(shortcut_recorder_status_row(status_body, status_tone, k, dark));

    let reset_label = if confirm_reset { "Reset anyway" } else { "Reset to default" };
    let reset_commands = recorder.commands.clone();
    let reset_button = el().key("shortcut-recorder-reset")
        .role("button")
        .label("Reset shortcut to default")
        .focusable(true)
        .press_on_return()
        .tab_always(true)
        .px(8.0)
        .py(5.0)
        .radius(7.0)
        .child(
            text(reset_label.to_string())
                .font(type_::ui_sm())
                .color(k.c.text_base),
        )
        .disabled(recorder.saving)
        .on_press(move |s: &mut ShellState| {
            if s.shortcut_recorder.as_ref().map(|recorder| recorder.saving).unwrap_or(false) {
                return;
            }
            let confirm = s
                .shortcut_recorder
                .as_ref()
                .map(|recorder| recorder.reset_confirm)
                .unwrap_or(false);
            let takeovers = shortcut_reset_takeovers_for_commands(s, &reset_commands);
            if !takeovers.is_empty() && !confirm {
                if let Some(recorder) = &mut s.shortcut_recorder {
                    recorder.reset_confirm = true;
                }
                return;
            }
            let mut edits = Vec::new();
            for takeover in takeovers {
                if let Some(encoded) = crate::keybindings::encode_keybinding_rule(&takeover) {
                    edits.push(serde_json::json!({ "type": "remove", "rule": encoded }));
                }
            }
            for command in &reset_commands {
                edits.push(serde_json::json!({ "type": "reset", "command": command }));
            }
            freeze_shortcut_recorder_for_save(s);
            crate::commands::send(crate::commands::ShellCommand::EditKeybindings(edits));
        });

    let can_save = valid && !recorder.saving;
    let mut actions = row().key("shortcut-recorder-actions")
        .w_full()
        .items_center()
        .gap(8.0);
    if can_reset {
        actions = actions.child(reset_button);
    }
    actions = actions
        .child(el().key("shortcut-recorder-actions-spacer").grow(1.0))
        .child(
            el().key("shortcut-recorder-cancel")
                .role("button")
                .label("Cancel")
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .px(12.0)
                .py(5.0)
                .radius(7.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .child(text("Cancel".to_string()).font(type_::body()).color(k.c.text_base))
                .disabled(recorder.saving)
                .on_press(|s: &mut ShellState| {
                    if !s.shortcut_recorder.as_ref().map(|recorder| recorder.saving).unwrap_or(false) {
                        s.shortcut_recorder = None;
                    }
                }),
        )
        .child(
            el().key("shortcut-recorder-save")
                .role("button")
                .label("Save shortcut")
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .px(12.0)
                .py(5.0)
                .radius(7.0)
                .fill(if can_save { k.c.text_accent } else { k.c.layer_02 })
                .child(
                    text("Save".to_string())
                        .font(type_::body())
                        .color(if can_save { crate::theme::c("#ffffff") } else { k.c.text_faint }),
                )
                .disabled(!can_save)
                .on_press(|s: &mut ShellState| {
                    let _ = submit_shortcut_recorder(s);
                }),
        );
    content = content.child(actions);

    let card = motion::dialog_pop_motion(
        content
            .key("shortcut-recorder-card")
            .w(380.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(16.0)
            .pt(16.0)
            .pb(12.0),
    );
    let x = ((win_w - 380.0) * 0.5).max(16.0);
    let y = ((win_h - 280.0) * 0.38).max(48.0);
    el().key("shortcut-recorder-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("shortcut-recorder-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

pub(super) fn shortcut_reset_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.shortcut_reset_all_confirm {
        return el().key("shortcut-reset-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let card = motion::dialog_pop_motion(
        col().key("shortcut-reset-card")
            .w(440.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(12.0),
    )
        .child(text("Reset all shortcuts to their defaults?".to_string()).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(
            text("Every shortcut you changed, added, or removed goes back to what Synara ships with. Project script shortcuts are kept.".to_string())
                .wrap()
                .font(type_::body())
                .color(k.c.text_muted),
        )
        .child(
            row().key("shortcut-reset-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("shortcut-reset-spacer").grow(1.0))
                .child(
                    el().key("shortcut-reset-cancel")
                        .role("button")
                        .label("No")
                        .focusable(true)
                        .press_on_return()
                        .tab_always(true)
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("No".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.shortcut_reset_all_confirm = false;
                            s.shortcut_reset_focus_pending = false;
                        }),
                )
                .child(
                    el().key("shortcut-reset-confirm")
                        .role("button")
                        .label("Yes")
                        .focusable(true)
                        .press_on_return()
                        .tab_always(true)
                        .default_button()
                        .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                            if s.shortcut_reset_focus_pending {
                                s.shortcut_reset_focus_pending = false;
                                tx.focus_when_shown("shortcut-reset-confirm", false);
                            }
                        })
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(k.c.text_accent)
                        .child(text("Yes".to_string()).font(type_::body()).color(crate::theme::c("#ffffff")))
                        .on_press(|s: &mut ShellState| {
                            s.shortcut_reset_all_confirm = false;
                            s.shortcut_reset_focus_pending = false;
                            crate::commands::send(crate::commands::ShellCommand::EditKeybindings(vec![
                                serde_json::json!({ "type": "reset" }),
                            ]));
                        }),
                ),
        );
    let x = ((win_w - 440.0) * 0.5).max(24.0);
    let y = ((win_h - 220.0) * 0.38).max(48.0);
    el().key("shortcut-reset-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("shortcut-reset-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

#[cfg(test)]
mod shortcut_recorder_keycap_tests;
