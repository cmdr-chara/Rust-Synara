use super::arrange::Order;
use super::clipboard::Mode;
use super::edits::Edit;
use super::typography::Action;
use super::*;
use rune::{PopupAnchor, PopupItem, PopupMenu, Tx};
use serde_json::json;

fn options(items: &[(&str, &str)]) -> PopupMenu {
    PopupMenu::new().items(items.iter().map(|&(id, name)| PopupItem::new(id, name)))
}

impl CanvasEditorState {
    pub(super) fn context_menu(
        &mut self,
        target: Option<Item>,
        anchor: impl Into<PopupAnchor>,
        tx: &mut Tx,
    ) {
        let anchor = anchor.into();
        let Some(page) = self.active_page().map(|p| p.id.clone()) else {
            return;
        };
        let work = self.active_work_id.clone();
        if target
            .as_ref()
            .is_none_or(|item| !self.selection.items.contains(item))
        {
            self.selection.set(target.clone());
        }
        let menu = if let Some(item) = target {
            self.selection_menu(&item, &anchor)
        } else {
            let mut menu = PopupMenu::new();
            if !self.read_only {
                menu = menu.item(PopupItem::new("paste", "Paste"));
            }
            menu.submenu(
                "Go to frame",
                options(&[("next", "Next frame"), ("previous", "Previous frame")]),
            )
            .item(PopupItem::new(
                "toggle-ui",
                if self.ui_hidden { "Show UI" } else { "Hide UI" },
            ))
        };
        let selection = self.selection.items.clone();
        // A native menu callback can arrive after Back to library. Bind the
        // explicit cover change to the document and frame shown in the menu.
        let cover_change = self.selection.single()
            .filter(|item| self.can_persist() && item.layer.is_none())
            .map(|item| {
                let cover = (self.cover.as_ref() != Some(&item.frame)).then_some(&item.frame);
                json!({"id":work,"coverFrameId":cover})
            });
        tx.popup_menu(menu, anchor, move |s: &mut ShellState, choice, tx| {
            if choice == Some("cover") {
                if let Some(payload) = &cover_change {
                    crate::commands::send(crate::commands::ShellCommand::CanvasLibraryUpdate(
                        payload.clone(),
                    ));
                }
                return;
            }
            if !chrome::editor_visible(s) {
                return;
            }
            let cs = &mut s.canvas;
            if cs.active_work_id != work
                || cs.active_page().is_none_or(|p| p.id != page)
                || cs.selection.items != selection
            {
                return;
            }
            if let Some(choice) = choice {
                cs.context_action(choice, tx);
            }
        });
    }

    fn selection_menu(&self, item: &Item, anchor: &PopupAnchor) -> PopupMenu {
        let mut menu = PopupMenu::new();
        let Some(frame) = self.frame_for(item) else {
            return menu;
        };
        let layer = item.layer.as_deref();
        let locked = frame.locked || layer.is_some_and(|id| !frame.layers.selectable(id));
        let writable = !self.read_only && !locked;
        let hidden = layer.map_or(frame.hidden, |id| frame.layers.hidden.contains(id));
        if self.selection.single().is_some() {
            let hit = match anchor {
                PopupAnchor::Point(x, y) => self.layer_at(frame, *x, *y),
                PopupAnchor::Key(_) => None,
            };
            if let Some(id) = hit {
                let mut choices = PopupMenu::new();
                let mut at = Some(id.as_str());
                for _ in 0..frame.layers.nodes.len() {
                    let Some(current) = at else { break };
                    choices = choices.item(PopupItem::new(
                        format!("layer:{current}"),
                        frame.layer_name(current, "Layer"),
                    ));
                    at = frame.layers.parent(current);
                }
                menu = menu.submenu("Select layer", choices);
            }
            if writable {
                menu = menu.item(PopupItem::new("rename", "Rename"));
            }
        }
        menu = menu.item(PopupItem::new("copy", "Copy"));
        if writable {
            menu = menu
                .submenu(
                    "Paste",
                    options(&[
                        ("paste", "Paste"),
                        ("on-top", "Paste on top"),
                        ("replace", "Paste to replace"),
                    ]),
                )
                .item(PopupItem::new("duplicate", "Duplicate"));
        }
        let mut styles = options(&[("copy-style", "Copy styles")]);
        if writable {
            styles = styles.item(
                PopupItem::new("paste-style", "Paste styles").enabled(self.edits.style.is_some()),
            );
        }
        menu = menu.separator();
        menu = if self.selection.single().is_some() {
            menu.submenu(
                "Copy as",
                options(&[
                    ("png", "PNG"),
                    ("tailwind", "Tailwind"),
                    ("css", "React CSS"),
                ]),
            )
        } else {
            menu.item(PopupItem::new("png", "Copy as PNG"))
        };
        menu = menu.submenu("Styles", styles).submenu(
            "Select",
            options(&[("parent", "Select parent"), ("children", "Select children")]),
        );
        if writable {
            menu = menu
                .separator()
                .submenu(
                    "Arrange",
                    options(&[
                        ("front", "Bring to front"),
                        ("forward", "Bring forward"),
                        ("backward", "Send backward"),
                        ("back", "Send to back"),
                    ]),
                )
                .submenu(
                    "Adjust text",
                    options(&[
                        ("bold", "Bold"),
                        ("italic", "Italic"),
                        ("underline", "Underline"),
                        ("strike", "Strikethrough"),
                        ("left", "Align left"),
                        ("center", "Align center"),
                        ("right", "Align right"),
                        ("justify", "Justify"),
                    ]),
                );
            if layer.is_some() {
                menu = menu
                    .item(PopupItem::new("wrap", "Wrap in frame"))
                    .item(PopupItem::new("ungroup", "Ungroup"));
            }
            menu = menu
                .item(if parse_inline_style(frame.styles(layer)).flex {
                    PopupItem::new("remove-flex", "Remove flex")
                } else {
                    PopupItem::new("flex", "Add flex")
                })
                .item(PopupItem::new("hide", if hidden { "Show" } else { "Hide" }));
        }
        if !self.read_only {
            let own_lock = layer.map_or(frame.locked, |id| frame.layers.locked.contains(id));
            menu = menu.item(
                PopupItem::new("lock", if locked { "Unlock" } else { "Lock" })
                    .enabled(!locked || own_lock),
            );
        }
        menu = menu
            .separator()
            .item(PopupItem::new("export", "Export selection"));
        if self.can_persist() && layer.is_none() && self.selection.single().is_some() {
            let label = if self.cover.as_ref() == Some(&item.frame) {
                "Remove cover"
            } else {
                "Use as cover"
            };
            menu = menu.item(PopupItem::new("cover", label));
        }
        menu = menu
            .separator()
            .item(PopupItem::new("deselect", "Deselect"));
        if writable {
            menu = menu.item(PopupItem::new("delete", "Delete"));
        }
        menu
    }

    fn context_action(&mut self, action: &str, tx: &mut Tx) {
        if let Some(id) = action.strip_prefix("layer:") {
            if let Some(item) = self.selection.single() {
                self.selection.set(Some(Item::new(&item.frame, Some(id))));
            }
            return;
        }
        match action {
            "rename" => {
                self.rename_selected(tx);
            }
            "copy" => {
                self.copy_selection(false, tx);
            }
            "png" => {
                self.copy_png(tx);
            }
            "css" | "tailwind" => {
                self.copy_code(action, tx);
            }
            "paste" => self.request_paste(Mode::Normal, tx),
            "on-top" => self.request_paste(Mode::OnTop, tx),
            "replace" => self.request_paste(Mode::Replace, tx),
            "copy-style" => self.copy_styles(),
            "paste-style" => {
                self.paste_styles();
            }
            "next" => self.step_frame(false),
            "previous" => self.step_frame(true),
            "toggle-ui" => self.zoom_action("Toggle UI"),
            "parent" => self.select_parent(),
            "children" => self.select_children(),
            "deselect" => self.clear_selection(),
            "export" => self.export_selection(),
            _ => self.edit(match action {
                "duplicate" => Edit::Duplicate,
                "delete" => Edit::Delete,
                "lock" => Edit::Locked,
                "hide" => Edit::Hidden,
                "wrap" => Edit::Wrap(""),
                "ungroup" => Edit::Ungroup,
                "flex" => self.flex_edit(true),
                "remove-flex" => self.flex_edit(false),
                "front" => Edit::Arrange(Order::Front),
                "back" => Edit::Arrange(Order::Back),
                "forward" => Edit::Arrange(Order::Forward),
                "backward" => Edit::Arrange(Order::Backward),
                "bold" => Edit::Text(Action::Bold),
                "italic" => Edit::Text(Action::Italic),
                "underline" => Edit::Text(Action::Underline),
                "strike" => Edit::Text(Action::Strike),
                "left" => Edit::Text(Action::Align("left")),
                "center" => Edit::Text(Action::Align("center")),
                "right" => Edit::Text(Action::Align("right")),
                "justify" => Edit::Text(Action::Align("justify")),
                _ => return,
            }),
        }
    }
}
