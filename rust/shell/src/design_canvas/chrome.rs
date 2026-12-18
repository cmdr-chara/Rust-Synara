use super::*;
use crate::central_icons::CI_PLUS as PLUS;
use rune_theme_opencode::icons::CHEVRON_DOWN;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Menu {
    Blend,
    Chats,
    Pages,
    Zoom,
    More,
}

pub fn active(s: &ShellState) -> bool {
    s.surface == "design" && !s.canvas_library.visible && s.canvas.active_work_id != "work-local"
}

pub fn selection_chip(s: &ShellState, t: &crate::theme::Synara) -> Option<El> {
    if !active(s) {
        return None;
    }
    let cs = &s.canvas;
    let items = cs.chat_selection();
    let first = items.first()?;
    let frame = cs.active_page()?.frames.iter().find(|f| f.id == first.frame)?;
    let frame = cs.display_frame(frame);
    let layer = first.layer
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
        s.canvas.menu = (s.canvas.menu != Some(menu)).then_some(menu);
    }
}

fn button(label: &'static str, k: &Kit) -> El {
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
        .child(
            button("Back to library", k)
                .child(text("←").font(type_::ui_lg()).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    s.canvas.flush_viewport();
                    s.canvas.menu = None;
                    s.canvas_library
                        .show(crate::canvas_library::Section::Recent);
                }),
        )
        .child(
            text(cs.active_work_title.clone())
                .font(type_::ui_lg_semibold())
                .color(k.c.text_base)
                .truncate()
                .shrink(),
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

pub fn controls(s: &ShellState, k: &Kit, compact: bool) -> El {
    let zoom = s.canvas.active_page().map_or(1.0, |p| p.viewport.zoom);
    row()
        .key("dc-controls")
        .items_center()
        .gap(8.0)
        .child(
            button("Zoom", k)
                .child(
                    text(format!("{:.0}%", zoom * 100.0))
                        .font(type_::label_medium())
                        .color(k.c.text_base),
                )
                .child(rune::icon(&CHEVRON_DOWN, 10.0).color(k.c.text_muted))
                .on_press(toggle(Menu::Zoom)),
        )
        .child(
            button("Back to chat", k)
                .border(1.0, k.c.border_base)
                .child(rune::icon(&crate::central_icons::CI_ARROWS_HIDE, 15.0).color(k.c.text_base))
                .children((!compact).then(|| {
                    text("Back to chat")
                        .font(type_::ui_sm())
                        .color(k.c.text_base)
                }))
                .on_press(|s: &mut ShellState| {
                    s.canvas.flush_viewport();
                    s.canvas.menu = None;
                    s.surface = "chat".into();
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
        Menu::Pages => {
            if cfg!(target_os = "macos") {
                169.0
            } else {
                100.0
            }
        }
        Menu::Zoom => win_w - 298.0,
        Menu::More | Menu::Blend => win_w - 215.0,
    }
    .clamp(4.0, (win_w - 198.0).max(4.0));
    let top = match menu {
        Menu::Chats => 118.0,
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
        Menu::Pages => {
            for page in &s.canvas.pages {
                let id = page.id.clone();
                choices = choices.child(
                    row()
                        .key(format!("dc-page-{id}"))
                        .role("button")
                        .label(page.title.clone())
                        .focusable(true)
                        .press_on_return()
                        .items_center()
                        .w_full()
                        .h(30.0)
                        .min_h(30.0)
                        .px(8.0)
                        .radius(6.0)
                        .hover_fill(k.c.layer_02)
                        .child(
                            text(page.title.clone())
                                .font(type_::body())
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .on_press(move |s: &mut ShellState| {
                            s.canvas.menu = None;
                            if let Some(i) = s.canvas.pages.iter().position(|p| p.id == id) {
                                s.canvas.select_page(i);
                            }
                        }),
                );
            }
            choices = choices.child(
                button("New page", k)
                    .disabled(s.canvas.read_only)
                    .child(rune::icon(&PLUS, 14.0).color(k.c.text_base))
                    .child(text("New page").font(type_::body()).color(k.c.text_base))
                    .on_press(|s: &mut ShellState| {
                        s.canvas.menu = None;
                        s.canvas.add_page();
                    }),
            );
        }
        Menu::Zoom => {
            for label in ["Zoom in", "Zoom out", "Fit canvas", "100%", "200%"] {
                choices = choices.child(
                    button(label, k)
                        .child(text(label).font(type_::body()).color(k.c.text_base))
                        .on_press(move |s: &mut ShellState| {
                            let cs = &mut s.canvas;
                            cs.menu = None;
                            let [w, h] = cs.stage_size;
                            if let Some(p) = cs.active_page_mut() {
                                let factor = match label {
                                    "Zoom in" => p.viewport.zoom * 1.15,
                                    "Zoom out" => p.viewport.zoom * 0.85,
                                    "200%" => 2.0,
                                    _ => 1.0,
                                };
                                p.viewport = if label == "Fit canvas" {
                                    fit_frames(&p.frames, w, h, 80.0, 2.0)
                                } else {
                                    zoom_design_canvas(&p.viewport, w / 2.0, h / 2.0, factor)
                                };
                            }
                            cs.persist_viewport();
                        }),
                );
            }
        }
        Menu::More => {
            choices = choices.child(export_button(k));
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

pub(super) fn export_button(k: &Kit) -> El {
    button("Export PNG", k)
        .key("dc-export-png")
        .child(text("Export PNG").font(type_::body()).color(k.c.text_base))
        .on_press(|s: &mut ShellState| {
            s.canvas.menu = None;
            if let Some(page) = s.canvas.active_page().cloned() {
                s.canvas.status_msg = "Exporting PNG…".into();
                crate::commands::send(crate::commands::ShellCommand::CanvasExportPng(page));
            }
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
                            if work != s.canvas.active_work_id || page.as_ref() != s.canvas.active_page().map(|p| &p.id) {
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
                    }
                }),
        );
    }
    toolbar
}
