use super::*;
use crate::commands::{self, ShellCommand};
use rune_theme_opencode::icons::CHEVRON_DOWN;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Menu {
    Blend,
    Chats,
    Pages,
    Zoom,
    More,
    Export,
}

pub fn active(s: &ShellState) -> bool {
    s.surface == "design" && !s.canvas_library.visible && s.canvas.active_work_id != "work-local"
}

pub(super) const DOCK_INSPECTOR_WIDTH: f32 = 232.;
pub(super) const INSPECTOR_MIN_PANE_WIDTH: f32 = 560.;

#[test]
fn dock_inspector_preserves_centre_but_normal_resizes_leave_the_camera_alone() {
    let mut cs = CanvasEditorState::starter_workspace();
    cs.layout_stage([640., 500.], Some(false));
    let start = cs.active_page().unwrap().viewport.x;
    cs.layout_stage([408., 500.], Some(true));
    assert_eq!(cs.active_page().unwrap().viewport.x, start - 116.);
    cs.layout_stage([420., 500.], Some(true));
    assert_eq!(cs.active_page().unwrap().viewport.x, start - 116.);
    cs.layout_stage([652., 500.], Some(false));
    assert_eq!(cs.active_page().unwrap().viewport.x, start);
    cs.layout_stage([900., 500.], None);
    assert_eq!(cs.active_page().unwrap().viewport.x, start);
}

pub(crate) fn linked_chat(s: &ShellState) -> bool {
    s.surface == "chat"
        && !s.canvas_library.visible
        && s.canvas.active_work_id != "work-local"
        && s.canvas.chat_id.is_some()
        && s.canvas.chat_id == s.selected_thread
        && (s.canvas.unlocked_local || s.billing_access == "granted")
}

pub(crate) fn docked(s: &ShellState) -> bool {
    s.dock_active == "canvas" && linked_chat(s)
}

pub(crate) fn chat_active(s: &ShellState) -> bool {
    active(s) || docked(s)
}

pub(crate) fn editor_visible(s: &ShellState) -> bool {
    (s.surface == "design" && !s.canvas_library.visible) || docked(s)
}

pub(crate) fn dock(s: &ShellState, k: &Kit, width: f32) -> El {
    let mut header = row()
        .key("dc-dock-header")
        .w_full()
        .h(36.)
        .items_center()
        .gap(4.)
        .px(6.)
        .child(title(s, k).grow(1.0));
    if width >= 420. {
        header = header.child(zoom_button(s, k));
    }
    if width >= INSPECTOR_MIN_PANE_WIDTH {
        let label = if s.canvas.dock_inspector {
            "Hide inspector"
        } else {
            "Show inspector"
        };
        header = header.child(
            button(label, k)
                .child(
                    rune::icon(&crate::central_icons::CI_SIDEBAR_RIGHT, 14.).color(k.c.text_muted),
                )
                .on_press(|s: &mut ShellState| {
                    let cs = &mut s.canvas;
                    cs.dock_inspector = !cs.dock_inspector;
                    crate::preferences::save_appearance_settings(s);
                }),
        );
    }
    header = header.child(
        button("Open full size", k)
            .child(text("↗").font(type_::ui_lg()).color(k.c.text_base))
            .on_press(|s: &mut ShellState| {
                s.canvas.flush_viewport();
                s.canvas.menu = None;
                s.canvas.left_tab = "chat".into();
                s.surface = "design".into();
            }),
    );
    col()
        .key("dc-dock")
        .grow(1.)
        .min_h(0.)
        .w_full()
        .child(header)
        .child(design_editor_surface(s, k, width, 0., 1.).h(0.).grow(1.))
}

pub fn selection_chip(s: &ShellState, t: &crate::theme::Synara) -> Option<El> {
    if !chat_active(s) {
        return None;
    }
    let cs = &s.canvas;
    let items = cs.chat_selection();
    let first = items.first()?;
    let frame = cs
        .active_page()?
        .frames
        .iter()
        .find(|f| f.id == first.frame)?;
    let frame = cs.display_frame(frame);
    let layer = first
        .layer
        .as_ref()
        .and_then(|id| frame.layers.nodes.iter().find(|node| node.id() == id));
    let (name, subtitle) = match layer {
        Some(DesignLayer::Element { id, tag, .. }) => (
            frame.layer_name(id, tag),
            format!("Selected on canvas · {}", frame.title),
        ),
        _ => (
            frame.title.clone(),
            format!("Canvas frame · {}", cs.active_work_title),
        ),
    };
    let name = if items.len() > 1 {
        format!("{name} + {} more", items.len() - 1)
    } else {
        name
    };
    Some(
        row()
            .key("canvas-selection-wrap")
            .w_full()
            .pt(10.0)
            .px(10.0)
            .child(
                row()
                    .key("canvas-selection")
                    .items_center()
                    .gap(10.0)
                    .w_full()
                    .max_w(240.0)
                    .h(56.0)
                    .pl(8.0)
                    .pr(32.0)
                    .radius(12.0)
                    .fill(t.card)
                    .border(1.0, t.border)
                    .child(preview::tile(cs, frame, t))
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                text(name)
                                    .font(type_::ui_lg())
                                    .color(t.foreground)
                                    .truncate(),
                            )
                            .child(
                                row()
                                    .items_center()
                                    .min_w(0.0)
                                    .gap(4.0)
                                    .child(
                                        rune::icon(&crate::central_icons::CI_COLOR_PALETTE, 12.0)
                                            .color(t.muted_foreground),
                                    )
                                    .child(
                                        text(subtitle)
                                            .font(type_::ui_sm())
                                            .color(t.muted_foreground)
                                            .shrink()
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(
                        el().key("dc-clear-selection")
                            .role("button")
                            .label("Don't send this selection")
                            .pin(None, Some(4.0), Some(4.0), None)
                            .focusable(true)
                            .press_on_return()
                            .size(20.0, 20.0)
                            .radius(10.0)
                            .center()
                            .fill(t.foreground.alpha(0.8))
                            .hover_fill(t.foreground)
                            .child(
                                rune::icon(&rune_theme_opencode::icons::CLOSE, 12.0).color(t.card),
                            )
                            .on_press(|s: &mut ShellState| {
                                s.canvas.dismiss_selection();
                            }),
                    ),
            ),
    )
}

fn toggle(menu: Menu) -> impl Fn(&mut ShellState) {
    move |s| {
        s.canvas.page_menu.close();
        s.canvas.menu = (s.canvas.menu != Some(menu)).then_some(menu);
    }
}

pub(super) fn button(label: &'static str, k: &Kit) -> El {
    row()
        .key(format!("dc-{label}"))
        .role("button")
        .label(label)
        .focusable(true)
        .press_on_return()
        .h(28.0)
        .px(7.0)
        .gap(5.0)
        .center()
        .radius(7.0)
        .hover_fill(k.c.layer_02)
}

pub(super) fn blend_picker(mode: tiny_skia::BlendMode, disabled: bool, k: &Kit) -> El {
    let title = blend::MODES
        .iter()
        .find(|entry| entry.2 == mode)
        .map(|entry| entry.1)
        .unwrap_or("Normal");
    button("Blend mode", k)
        .disabled(disabled)
        .h(24.0)
        .fill(k.c.layer_02)
        .child(
            text(title)
                .font(type_::ui_sm())
                .color(k.c.text_base)
                .truncate()
                .shrink(),
        )
        .child(rune::icon(&CHEVRON_DOWN, 12.0).color(k.c.text_muted))
        .on_press(toggle(Menu::Blend))
}

pub(super) fn chat_picker(cs: &CanvasEditorState, title: &str, k: &Kit) -> El {
    button("Canvas chats", k)
        .min_w(0.0)
        .shrink()
        .disabled(cs.sending || cs.chat_ids.is_empty() || cs.read_only)
        .child(
            text(title.to_owned())
                .font(type_::ui_sm())
                .color(k.c.text_muted)
                .truncate()
                .shrink(),
        )
        .child(rune::icon(&CHEVRON_DOWN, 12.0).color(k.c.text_muted))
        .on_press(toggle(Menu::Chats))
}

pub(crate) fn library_button(k: &Kit) -> El {
    button("Back to library", k)
        .child(text("←").font(type_::ui_lg()).color(k.c.text_muted))
        .on_press(|s: &mut ShellState| {
            s.canvas.flush_viewport();
            s.canvas.menu = None;
            s.surface = "design".into();
            s.canvas_library
                .show(crate::canvas_library::Section::Recent);
        })
}

pub fn title(s: &ShellState, k: &Kit) -> El {
    let cs = &s.canvas;
    let page = cs
        .active_page()
        .map(|p| p.title.clone())
        .unwrap_or_default();
    row()
        .key("dc-title")
        .items_center()
        .gap(8.0)
        .min_w(0.0)
        .shrink()
        .child(library_button(k))
        .child(
            el().key("dc-work-title")
                .min_w(0.)
                .shrink()
                .child(
                    text(cs.active_work_title.clone())
                        .font(type_::ui_lg_semibold())
                        .color(k.c.text_base)
                        .truncate(),
                )
                .on_double_press_tx(|s: &mut ShellState, tx| {
                    if s.canvas.read_only || s.canvas_library.updating {
                        return;
                    }
                    let id = s.canvas.active_work_id.clone();
                    let title = s.canvas.active_work_title.clone();
                    crate::canvas_library::rename(
                        s,
                        crate::canvas_library::Resource::Canvas,
                        id,
                        title,
                        tx,
                    );
                }),
        )
        .child(
            button("Pages", k)
                .child(
                    text(page)
                        .font(type_::ui_sm())
                        .color(k.c.text_muted)
                        .truncate(),
                )
                .child(rune::icon(&CHEVRON_DOWN, 10.0).color(k.c.text_muted))
                .on_press(toggle(Menu::Pages)),
        )
        .children(
            (cs.read_only || !matches!(cs.status_msg.as_str(), "" | "Saved")).then(|| {
                text(if cs.read_only {
                    "Read only".into()
                } else {
                    cs.status_msg.clone()
                })
                .font(type_::ui_sm())
                .color(k.c.text_muted)
            }),
        )
}

fn zoom_button(s: &ShellState, k: &Kit) -> El {
    let zoom = s.canvas.active_page().map_or(1.0, |p| p.viewport.zoom);
    button("Zoom", k)
        .child(
            text(format!("{:.0}%", zoom * 100.0))
                .font(type_::label_medium())
                .color(k.c.text_base),
        )
        .child(rune::icon(&CHEVRON_DOWN, 10.0).color(k.c.text_muted))
        .on_press(toggle(Menu::Zoom))
}

pub fn controls(s: &ShellState, k: &Kit, compact: bool) -> El {
    row()
        .key("dc-controls")
        .items_center()
        .gap(8.0)
        .child(zoom_button(s, k))
        .children(
            (s.canvas.chat_id.is_some() && s.canvas.chat_id == s.selected_thread).then(|| {
                button("Back to chat", k)
                    .border(1.0, k.c.border_base)
                    .child(
                        rune::icon(&crate::central_icons::CI_ARROWS_HIDE, 15.0)
                            .color(k.c.text_base),
                    )
                    .children((!compact).then(|| {
                        text("Back to chat")
                            .font(type_::ui_sm())
                            .color(k.c.text_base)
                    }))
                    .on_press(|s: &mut ShellState| {
                        s.canvas.flush_viewport();
                        s.canvas.menu = None;
                        if !s.dock_panes.iter().any(|pane| pane == "canvas") {
                            s.dock_panes.push("canvas".into());
                        }
                        s.dock_chooser_open = false;
                        s.dock_active = "canvas".into();
                        s.surface = "chat".into();
                    })
            }),
        )
        .child(
            button("Canvas actions", k)
                .child(text("···").font(type_::body()).color(k.c.text_muted))
                .on_press(toggle(Menu::More)),
        )
}

pub fn menu(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> Option<El> {
    let menu = s.canvas.menu?;
    let left = match menu {
        Menu::Chats => {
            if win_w < 700.0 {
                12.0
            } else {
                63.0
            }
        }
        Menu::Pages if docked(s) => s.canvas.stage_origin[0],
        Menu::Pages => {
            if cfg!(target_os = "macos") {
                169.0
            } else {
                100.0
            }
        }
        Menu::Zoom => win_w - 298.0,
        Menu::More | Menu::Export | Menu::Blend => win_w - 215.0,
    }
    .clamp(4.0, (win_w - 198.0).max(4.0));
    let top = match menu {
        Menu::Chats => 118.0,
        Menu::Pages | Menu::Zoom if docked(s) => s.canvas.stage_origin[1],
        Menu::Blend => (win_h - 504.0).clamp(40.0, 310.0),
        _ => 40.0,
    };
    let mut choices = col()
        .key("dc-menu")
        .pin(Some(left), Some(top), None, None)
        .w(192.0)
        .max_h((win_h - top - 16.0).max(32.0))
        .scroll(rune::ScrollSpec::default())
        .px(4.0)
        .py(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(5.0, 15.0, crate::theme::c("#000000").alpha(0.16));
    match menu {
        Menu::Blend => {
            for &(css, title, _) in blend::MODES {
                choices = choices.child(
                    button(title, k)
                        .child(text(title).font(type_::body()).color(k.c.text_base))
                        .on_press(move |s: &mut ShellState| {
                            let cs = &mut s.canvas;
                            cs.menu = None;
                            let Some(Item {
                                frame,
                                layer: Some(layer),
                            }) = cs.selection.single().cloned()
                            else {
                                return;
                            };
                            let value = (css != "normal").then_some(css);
                            cs.apply_styles(
                                &frame,
                                Some(layer),
                                serde_json::json!({"mix-blend-mode":value}),
                            );
                        }),
                );
            }
        }
        Menu::Chats => {
            for id in &s.canvas.chat_ids {
                let Some(thread) = s
                    .threads
                    .iter()
                    .find(|t| &t.id == id && t.archived_at.is_empty())
                else {
                    continue;
                };
                let id = id.clone();
                choices = choices.child(
                    button("Canvas conversation", k)
                        .key(format!("dc-chat-{id}"))
                        .label(thread.title.clone())
                        .child(
                            text(thread.title.clone())
                                .font(type_::body())
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .on_press(move |s: &mut ShellState| {
                            crate::commands::canvas_chat::select(s, id.clone())
                        }),
                );
            }
        }
        Menu::Pages => choices = pages::panel(&s.canvas, choices, k),
        Menu::Zoom => {
            for label in [
                "Zoom in",
                "Zoom out",
                "Fit canvas",
                "Fit selection",
                "100%",
                "200%",
                "Toggle UI",
            ] {
                choices = choices.child(
                    button(label, k)
                        .child(text(label).font(type_::body()).color(k.c.text_base))
                        .on_press(move |s: &mut ShellState| {
                            let cs = &mut s.canvas;
                            cs.menu = None;
                            cs.zoom_action(label);
                        }),
                );
            }
        }
        Menu::More => {
            let cs = &s.canvas;
            let saved = cs.active_work_id != "work-local";
            let busy = s.canvas_library.updating;
            if saved {
                choices = choices.child(
                    action("Rename and organize", k)
                        .disabled(cs.read_only || busy)
                        .on_press_tx(|s: &mut ShellState, tx| {
                            s.canvas.menu = None;
                            s.canvas_library.organize(s.canvas.history.document());
                            s.space_creator_input =
                                rune::TextEdit::new(s.canvas.active_work_title.clone());
                            s.space_creator_error.clear();
                            tx.focus("space-creator-input", true);
                        }),
                );
            }
            choices = choices.child(
                action("Export", k)
                    .child(rune::icon(&CHEVRON_DOWN, 12.).color(k.c.text_muted))
                    .disabled(cs.exporting)
                    .on_press(toggle(Menu::Export)),
            );
            if saved {
                let archived = cs.history.document()["archived"] == true;
                let parent_archived = cs.read_only && !archived;
                let label = if parent_archived {
                    "Restore folder first"
                } else if archived {
                    "Restore"
                } else {
                    "Archive"
                };
                choices = choices.child(action("Duplicate", k).disabled(busy)
                    .on_press(|s: &mut ShellState| {
                        s.canvas.menu = None;
                        s.canvas_library.updating = true;
                        commands::send(ShellCommand::CanvasDuplicate(s.canvas.active_work_id.clone()));
                    }))
                    .child(action(label, k).disabled(busy || parent_archived)
                        .on_press(move |s: &mut ShellState| {
                            s.canvas.menu = None;
                            s.canvas_library.update(serde_json::json!({"id":s.canvas.active_work_id,"archived":!archived}));
                        }));
            }
        }
        Menu::Export => {
            choices = choices
                .child(action("Back", k).on_press(toggle(Menu::More)))
                .child(
                    action("Current page as PNG", k).on_press(|s: &mut ShellState| {
                        s.canvas.menu = None;
                        s.canvas.export_png();
                    }),
                )
                .child(
                    action("All pages as PDF", k).on_press(|s: &mut ShellState| {
                        s.canvas.menu = None;
                        s.canvas.export_work(export::WorkFormat::Pdf);
                    }),
                );
            if s.canvas.active_work_id != "work-local" {
                choices = choices.child(action("Export editable canvas", k).on_press(
                    |s: &mut ShellState| {
                        s.canvas.menu = None;
                        s.canvas.export_work(export::WorkFormat::Editable);
                    },
                ));
            }
        }
    }
    Some(
        el().key("dc-menu-overlay")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .child(
                el().key("dc-menu-dismiss")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .on_press(|s: &mut ShellState| s.canvas.menu = None),
            )
            .child(choices),
    )
}

fn action(label: &'static str, k: &Kit) -> El {
    button(label, k)
        .w_full()
        .child(text(label).font(type_::body()).color(k.c.text_base))
}

pub(super) fn export_button(k: &Kit) -> El {
    button("Export PNG", k)
        .key("dc-export-png")
        .child(text("Export PNG").font(type_::body()).color(k.c.text_base))
        .on_press(|s: &mut ShellState| {
            s.canvas.menu = None;
            s.canvas.export_png();
        })
}

pub(super) fn toolbar(cs: &CanvasEditorState, k: &Kit) -> El {
    let mut toolbar = row()
        .key("dc-floating-toolbar")
        .px(4.0)
        .h(36.0)
        .gap(2.0)
        .radius(13.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(2.0, 10.0, crate::theme::c("#000000").alpha(0.06))
        .items_center();
    for (tool, label, icon) in [
        ("select", "Move", &icons::MOVE),
        ("hand", "Hand", &icons::HAND),
        ("frame", "Frame", &icons::FRAME),
        ("rectangle", "Rectangle", &icons::RECTANGLE),
        ("text", "Text", &icons::TEXT),
        ("image", "Image", &icons::IMAGE),
        ("comment", "Comment", &icons::COMMENT),
        ("undo", "Undo", &icons::UNDO),
        ("redo", "Redo", &icons::REDO),
    ] {
        if matches!(tool, "frame" | "comment" | "undo") {
            toolbar = toolbar.child(
                el().key(format!("dc-divider-{tool}"))
                    .w(1.0)
                    .h(16.0)
                    .fill(k.c.border_base),
            );
        }
        let disabled = (tool == "undo" && !cs.can_replay(false))
            || (tool == "redo" && !cs.can_replay(true))
            || (cs.read_only && !matches!(tool, "hand" | "select" | "comment"));
        let active = cs.tool == tool;
        toolbar = toolbar.child(
            el().key(format!("dc-tool-{tool}"))
                .role("button")
                .label(label)
                .focusable(true)
                .press_on_return()
                .disabled(disabled)
                .size(31.0, 28.0)
                .center()
                .radius(8.0)
                .fill(if active {
                    k.c.layer_02
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(k.c.layer_02)
                .child(rune::icon(icon, 16.0).color(if disabled {
                    k.c.text_faint
                } else if active {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }))
                .on_press_tx(move |s: &mut ShellState, tx| {
                    if tool == "image" {
                        let options = rune::FileDialogOptions::new()
                            .filter("Images", &["png", "jpg", "jpeg", "webp", "gif"]);
                        let work = s.canvas.active_work_id.clone();
                        let page = s.canvas.active_page().map(|p| p.id.clone());
                        tx.open_file(options, move |s: &mut ShellState, result, _| {
                            if work != s.canvas.active_work_id
                                || page.as_ref() != s.canvas.active_page().map(|p| &p.id)
                            {
                                return;
                            }
                            if let Ok(Some(path)) = result {
                                s.canvas.place_image(Some(path), None);
                            }
                        });
                        return;
                    }
                    if matches!(tool, "undo" | "redo") {
                        s.canvas.replay(tool == "redo");
                        return;
                    }
                    s.canvas.set_tool(tool);
                    if tool == "comment" {
                        s.canvas.left_tab = "comments".into();
                        s.canvas.comment.hidden = false;
                    }
                }),
        );
    }
    toolbar
}
