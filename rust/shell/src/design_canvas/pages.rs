use super::*;
use crate::central_icons::*;
use crate::commands::{send, ShellCommand};
use rune_theme_opencode::icons as ui;
use serde_json::json;

const ICONS: &[(&str, &rune::Icon)] = &[
    ("pen", &ui::PENCIL_LINE),
    ("bezier", &ui::EDIT),
    ("image", &icons::IMAGE),
    ("table", &CI_LAYOUT_GRID_2),
    ("slides", &CI_SCREEN_CAPTURE),
    ("plan", &ui::CHECKLIST),
    ("swatch", &CI_COLOR_PALETTE),
    ("bar-chart", &ui::LAYOUT_BOTTOM),
    ("line-chart", &ui::OUTLINE_ARROW_UP_RIGHT),
    ("pie-chart", &ui::CIRCLE_CHECK),
    ("phone", &icons::RECTANGLE),
    ("dashboard", &CI_LAYOUT_SIDEBAR),
    ("components", &CI_BUILDING_BLOCKS),
    ("sparkle", &CI_STAR),
    ("archive", &CI_ARCHIVE),
];

#[derive(Clone, Default)]
pub(super) struct PageMenu {
    pub(super) dividers: Vec<Value>,
    target: Option<String>,
    rename: Option<rune::TextEdit>,
    deleting: bool,
}

impl PageMenu {
    pub(super) fn close(&mut self) {
        self.target = None;
        self.rename = None;
        self.deleting = false;
    }
}

impl CanvasEditorState {
    fn page_order(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for page in &self.pages {
            ids.extend(
                self.page_menu
                    .dividers
                    .iter()
                    .filter(|d| d["beforePageId"] == page.id)
                    .filter_map(|d| d["id"].as_str().map(str::to_owned)),
            );
            ids.push(page.id.clone());
        }
        ids.extend(
            self.page_menu
                .dividers
                .iter()
                .filter(|d| d["beforePageId"].is_null())
                .filter_map(|d| d["id"].as_str().map(str::to_owned)),
        );
        ids
    }

    fn page_action(&mut self, op: Value) {
        if self.read_only {
            return;
        }
        self.page_menu.close();
        if self.can_persist() {
            self.flush_viewport();
            send(ShellCommand::CanvasChangePages(
                json!({"workId":self.active_work_id,"operations":[op]}),
            ));
            return;
        }
        let Some(id) = op["id"].as_str() else { return };
        let active = self.pages[self.active_page_idx].id.clone();
        let mut ids = self.page_order();
        match op["type"].as_str() {
            Some("delete") if self.pages.len() > 1 => {
                self.pages.retain(|p| p.id != id);
                ids.retain(|s| s != id);
            }
            Some("delete_divider") => ids.retain(|s| s != id),
            Some("move" | "add_divider") => {
                ids.retain(|s| s != id);
                let index = ids
                    .iter()
                    .position(|s| op["beforeId"] == *s)
                    .unwrap_or(ids.len());
                ids.insert(index, id.into());
                self.pages
                    .sort_by_key(|p| ids.iter().position(|s| s == &p.id));
            }
            _ => {
                let Some(page) = self.pages.iter_mut().find(|p| p.id == id) else {
                    return;
                };
                match op["type"].as_str() {
                    Some("rename") => page.title = op["title"].as_str().unwrap_or_default().into(),
                    Some("set_color") => page.color = op["color"].as_str().map(str::to_owned),
                    Some("set_icon") => page.icon = op["icon"].as_str().map(str::to_owned),
                    _ => {}
                }
                return;
            }
        }
        let mut before = None;
        self.page_menu.dividers.clear();
        for s in ids.iter().rev() {
            if self.pages.iter().any(|p| p.id == *s) {
                before = Some(s);
            } else {
                self.page_menu
                    .dividers
                    .push(json!({"id":s,"beforePageId":before}));
            }
        }
        self.page_menu.dividers.reverse();
        if let Some(index) = self.pages.iter().position(|p| p.id == active) {
            self.active_page_idx = index;
        } else {
            self.select_page(self.active_page_idx.min(self.pages.len() - 1));
        }
    }

    fn commit_page_title(&mut self) {
        let Some(input) = &self.page_menu.rename else {
            return;
        };
        let value = input.text.trim();
        if value.is_empty() || value.encode_utf16().count() > 120 {
            return;
        }
        self.page_action(json!({"type":"rename","id":self.page_menu.target,"title":value}));
    }
}

fn action(label: &'static str, k: &Kit) -> El {
    chrome::button(label, k)
        .w_full()
        .child(text(label).font(type_::body()).color(k.c.text_base))
}

fn actions(
    cs: &CanvasEditorState,
    ids: &[String],
    at: usize,
    page: Option<&CanvasPage>,
    k: &Kit,
) -> El {
    let id = &ids[at];
    let mut list = col().key("dc-page-actions").w_full().gap(2.).py(4.);
    if let Some(input) = &cs.page_menu.rename {
        return list
            .child(
                rune::text_input(input, type_::body())
                    .key("dc-page-name")
                    .label("Page name")
                    .h(28.)
                    .px(6.)
                    .w_full()
                    .fill(k.c.layer_02)
                    .color(k.c.text_base)
                    .on_edit(|s: &mut ShellState| s.canvas.page_menu.rename.get_or_insert_default())
                    .on_input_key(|s: &mut ShellState, e, tx| {
                        if e.key == rune::Key::Escape {
                            s.canvas.page_menu.close();
                            tx.blur();
                            return true;
                        }
                        false
                    })
                    .on_submit(|s: &mut ShellState, _| s.canvas.commit_page_title()),
            )
            .child(
                action("Save name", k)
                    .disabled(
                        input.text.trim().is_empty()
                            || input.text.trim().encode_utf16().count() > 120,
                    )
                    .on_press(|s: &mut ShellState| s.canvas.commit_page_title()),
            );
    }
    if cs.page_menu.deleting {
        let op = json!({"type":"delete","id":id});
        return list
            .child(
                text(format!(
                    "Delete “{}” and its frames?",
                    page.map(|p| p.title.as_str()).unwrap_or_default()
                ))
                .font(type_::body())
                .w_full()
                .wrap()
                .color(k.c.text_base),
            )
            .child(
                action("Confirm delete", k)
                    .on_press(move |s: &mut ShellState| s.canvas.page_action(op.clone())),
            )
            .child(action("Cancel", k).on_press(|s: &mut ShellState| s.canvas.page_menu.close()));
    }
    for (label, index, disabled) in [
        ("Move up", at.saturating_sub(1), at == 0),
        ("Move down", at + 2, at + 1 == ids.len()),
    ] {
        let op = json!({"type":"move","id":id,"beforeId":ids.get(index)});
        list = list.child(
            action(label, k)
                .disabled(disabled)
                .on_press(move |s: &mut ShellState| s.canvas.page_action(op.clone())),
        );
    }
    let Some(page) = page else {
        let op = json!({"type":"delete_divider","id":id});
        return list.child(
            action("Remove divider", k)
                .on_press(move |s: &mut ShellState| s.canvas.page_action(op.clone())),
        );
    };
    let title = page.title.clone();
    list = list.child(
        action("Rename page", k).on_press_tx(move |s: &mut ShellState, tx| {
            let mut edit = rune::TextEdit::new(title.clone());
            edit.set_selection(0, edit.text.len());
            s.canvas.page_menu.rename = Some(edit);
            tx.focus_when_shown("dc-page-name", true);
        }),
    );
    let mut color_row = row().w_full().items_center().gap(2.);
    for color in [
        "#ef4444", "#f97316", "#eab308", "#22c55e", "#3b82f6", "#8b5cf6", "#ec4899",
    ] {
        let selected = page.color.as_deref() == Some(color);
        let op = json!({"type":"set_color","id":id,"color":(!selected).then_some(color)});
        color_row = color_row.child(
            chrome::button(color, k)
                .size(22., 22.)
                .px(0.)
                .child(
                    el().size(14., 14.)
                        .radius(7.)
                        .fill(crate::theme::c(color))
                        .border(if selected { 2. } else { 0. }, k.c.text_base),
                )
                .on_press(move |s: &mut ShellState| s.canvas.page_action(op.clone())),
        );
    }
    list = list.child(color_row);
    for chunk in ICONS.chunks(5) {
        let mut icons = row().w_full().gap(4.);
        for &(name, icon) in chunk {
            let selected = page.icon.as_deref() == Some(name);
            let op = json!({"type":"set_icon","id":id,"icon":(!selected).then_some(name)});
            icons = icons.child(
                chrome::button(name, k)
                    .size(28., 26.)
                    .fill(if selected {
                        k.c.layer_02
                    } else {
                        Color::TRANSPARENT
                    })
                    .child(rune::icon(icon, 14.).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| s.canvas.page_action(op.clone())),
            );
        }
        list = list.child(icons);
    }
    let next = ids.get(at + 1).cloned();
    list.child(action("Add divider below",k).disabled(cs.page_menu.dividers.len()>=32)
        .on_press(move|s:&mut ShellState|s.canvas.page_action(json!({"type":"add_divider","id":uuid::Uuid::new_v4().to_string(),"beforeId":next}))))
        .child(action("Delete page",k).disabled(cs.pages.len()<=1).on_press(|s:&mut ShellState|s.canvas.page_menu.deleting=true))
}

pub(super) fn panel(cs: &CanvasEditorState, mut list: El, k: &Kit) -> El {
    let ids = cs.page_order();
    for (at, id) in ids.iter().enumerate() {
        let page = cs.pages.iter().find(|p| p.id == *id);
        let mut line = row()
            .key(format!("dc-page-row-{id}"))
            .w_full()
            .items_center()
            .min_h(30.);
        if let Some(p) = page {
            let target = id.clone();
            let active = cs.active_page().is_some_and(|p| p.id == *id);
            let icon = ICONS
                .iter()
                .find(|(name, _)| Some(*name) == p.icon.as_deref())
                .map(|i| i.1)
                .unwrap_or(&ui::FILE_DOCUMENT);
            let color = p
                .color
                .as_deref()
                .map(crate::theme::c)
                .unwrap_or(k.c.text_muted);
            line = line.child(
                row()
                    .key(format!("dc-page-{id}"))
                    .role("button")
                    .label(p.title.clone())
                    .focusable(true)
                    .press_on_return()
                    .grow(1.)
                    .min_w(0.)
                    .items_center()
                    .h(30.)
                    .px(6.)
                    .gap(6.)
                    .radius(6.)
                    .hover_fill(k.c.layer_02)
                    .fill(if active {
                        k.c.layer_02
                    } else {
                        Color::TRANSPARENT
                    })
                    .child(rune::icon(icon, 14.).color(color))
                    .child(
                        text(p.title.clone())
                            .font(type_::body())
                            .color(k.c.text_base)
                            .truncate()
                            .shrink(),
                    )
                    .on_press(move |s: &mut ShellState| {
                        s.canvas.menu = None;
                        s.canvas.page_menu.close();
                        if let Some(i) = s.canvas.pages.iter().position(|p| p.id == target) {
                            s.canvas.select_page(i);
                        }
                    }),
            );
        } else {
            line = line.child(el().grow(1.).h(1.).fill(k.c.border_base));
        }
        if !cs.read_only {
            let target = id.clone();
            line = line.child(
                chrome::button("Page options", k)
                    .key(format!("dc-page-options-{id}"))
                    .child(text("…").font(type_::body()).color(k.c.text_muted))
                    .on_press(move |s: &mut ShellState| {
                        let menu = &mut s.canvas.page_menu;
                        let open = menu.target.as_ref() != Some(&target);
                        menu.close();
                        if open {
                            menu.target = Some(target.clone());
                        }
                    }),
            );
        }
        list = list.child(line);
        if !cs.read_only && cs.page_menu.target.as_ref() == Some(id) {
            list = list.child(actions(cs, &ids, at, page, k));
        }
    }
    list.child(
        chrome::button("New page", k)
            .disabled(cs.read_only || cs.pages.len() >= 32)
            .child(rune::icon(&CI_PLUS, 14.).color(k.c.text_base))
            .child(text("New page").font(type_::body()).color(k.c.text_base))
            .on_press(|s: &mut ShellState| {
                s.canvas.menu = None;
                s.canvas.page_menu.close();
                s.canvas.add_page();
            }),
    )
}

#[test]
fn preview_moves_pages_around_dividers_and_selects_a_neighbour() {
    let mut cs = CanvasEditorState::default();
    let original = cs.pages[0].id.clone();
    cs.add_page();
    let new = cs.pages[1].id.clone();
    cs.page_action(json!({"type":"rename","id":new,"title":"New name"}));
    cs.page_action(json!({"type":"add_divider","id":"d","beforeId":new}));
    cs.page_action(json!({"type":"move","id":new,"beforeId":original}));
    assert_eq!(
        cs.page_order(),
        vec![new.clone(), original.clone(), "d".into()]
    );
    assert_eq!(cs.active_page().unwrap().title, "New name");
    cs.page_action(json!({"type":"delete","id":new}));
    cs.page_action(json!({"type":"delete","id":original}));
    assert_eq!(cs.active_page().unwrap().id, original);
}
