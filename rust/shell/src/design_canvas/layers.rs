use super::edits::Edit;
use super::*;
use rune_theme_opencode::icons::{CHEVRON_DOWN, CHEVRON_RIGHT, EDIT, EYE, LOCK};
use std::collections::HashSet;

pub(super) struct LayerRow {
    pub item: Item,
    pub locked: bool,
    inherited_lock: bool,
    name: String,
    depth: usize,
    branch: bool,
    hidden: bool,
}

impl CanvasEditorState {
    // Shift selection and the panel must agree on the visible row order.
    pub(super) fn layer_rows(&self, page: &CanvasPage) -> Vec<LayerRow> {
        let mut rows = Vec::new();
        for frame in &page.frames {
            let tree = &frame.layers;
            let mut stack = vec![(None, 0, false)];
            let mut seen = HashSet::new();
            while let Some((id, depth, inherited_lock)) = stack.pop() {
                if !seen.insert(id) {
                    continue;
                }
                let item = Item::new(&frame.id, id);
                let (name, hidden, locked) = if let Some(layer) = id {
                    let Some(DesignLayer::Element { tag, .. }) =
                        tree.nodes.iter().find(|n| n.id() == layer)
                    else {
                        continue;
                    };
                    (
                        frame.layer_name(layer, tag),
                        tree.hidden.contains(layer),
                        tree.locked.contains(layer),
                    )
                } else {
                    (frame.title.clone(), frame.hidden, frame.locked)
                };
                let children: Vec<_> = tree
                    .children(id)
                    .iter()
                    .filter(|child| {
                        tree.nodes
                            .iter()
                            .any(|n| matches!(n,DesignLayer::Element{id,..} if id==*child))
                    })
                    .collect();
                if !self.collapsed.contains(&item) {
                    stack.extend(
                        children.iter().rev().map(|child| {
                            (Some(child.as_str()), depth + 1, locked || inherited_lock)
                        }),
                    );
                }
                rows.push(LayerRow {
                    item,
                    name,
                    depth,
                    branch: !children.is_empty(),
                    locked: locked || inherited_lock,
                    inherited_lock,
                    hidden,
                });
            }
        }
        rows
    }

    pub(super) fn collapse_layers(&mut self) {
        if let Some(page) = self.active_page() {
            self.collapsed = page.frames.iter().map(|f| Item::new(&f.id, None)).collect();
        }
        self.ui_hidden = false;
        self.left_tab = "layers".into();
    }

    pub(super) fn rename_selected(&mut self, tx: &mut rune::Tx) -> bool {
        let Some(item) = self.selection.single() else {
            return false;
        };
        let Some(frame) = self.frame_for(item) else {
            return false;
        };
        if self.read_only || frame.locked {
            return false;
        }
        let name = if let Some(layer) = &item.layer {
            if frame.layers.locked.contains(layer) {
                return false;
            }
            let Some(DesignLayer::Element { tag, .. }) =
                frame.layers.nodes.iter().find(|n| n.id() == layer)
            else {
                return false;
            };
            frame.layer_name(layer, tag)
        } else {
            frame.title.clone()
        };
        self.ui_hidden = false;
        self.begin_edit("Name", name, tx);
        true
    }

    pub(super) fn next_name(&mut self, reverse: bool, tx: &mut rune::Tx) {
        if self.selection.layer().is_some() {
            self.cycle_sibling(reverse);
        } else if let Some(page) = self.active_page() {
            let frames: Vec<_> = page.frames.iter().filter(|f| !f.locked).collect();
            if let Some(i) = frames
                .iter()
                .position(|f| self.selection.contains(&f.id, None))
            {
                let next = if reverse {
                    (i + frames.len() - 1) % frames.len()
                } else {
                    (i + 1) % frames.len()
                };
                self.selection.set(Some(Item::new(&frames[next].id, None)));
            }
        }
        self.rename_selected(tx);
    }
}

pub(super) fn panel(cs: &CanvasEditorState, page: &CanvasPage, mut body: El, k: &Kit) -> El {
    body = body.scroll(rune::ScrollSpec::default()).min_h(0.);
    for entry in cs.layer_rows(page) {
        let LayerRow {
            item,
            locked,
            inherited_lock,
            name,
            depth,
            branch,
            hidden,
        } = entry;
        let selected = cs.selection.items.contains(&item);
        let key = match &item.layer {
            Some(id) => format!("dc-lyr-n-{}-{id}", item.frame),
            None => format!("dc-lyr-f-{}", item.frame),
        };
        let mut line = row()
            .key(key.clone())
            .role("button")
            .label(name.clone())
            .w_full()
            .min_h(28.)
            .items_center()
            .pl((depth.min(7) * 14) as f32)
            .pr(4.)
            .radius(6.)
            .gap(3.)
            .fill(if selected {
                k.c.layer_02
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(k.c.layer_02);
        let action = |label: &'static str, icon: &'static rune::Icon, strong: bool| {
            el().key(format!("{key}-{label}"))
                .role("button")
                .label(label)
                .focusable(true)
                .press_on_return()
                .size(18., 22.)
                .center()
                .radius(4.)
                .hover_fill(k.c.layer_01)
                .child(rune::icon(icon, 14.).color(if strong {
                    k.c.text_base
                } else {
                    k.c.text_faint
                }))
        };
        let expand = item.clone();
        let collapsed = cs.collapsed.contains(&item);
        line = line.child(if branch {
            action(
                if collapsed { "Expand" } else { "Collapse" },
                if collapsed {
                    &CHEVRON_RIGHT
                } else {
                    &CHEVRON_DOWN
                },
                true,
            )
            .on_press(move |s: &mut ShellState| {
                if !s.canvas.collapsed.remove(&expand) {
                    s.canvas.collapsed.insert(expand.clone());
                }
            })
        } else {
            el().w(18.)
        });
        let rename = item.clone();
        let context_item = item.clone();
        let menu_item = item.clone();
        let menu_key = format!("{key}-actions");
        let menu_label = format!("Actions for {name}");
        let lock = item.clone();
        let eye = item.clone();
        body = body.child(
            line.child(
                text(name)
                    .grow(1.)
                    .min_w(0.)
                    .font(type_::body())
                    .truncate()
                    .color(if hidden {
                        k.c.text_faint
                    } else if depth == 0 {
                        k.c.text_base
                    } else {
                        k.c.text_muted
                    }),
            )
            .children((selected && !locked && !cs.read_only).then(|| {
                action("Rename", &EDIT, true).on_press_tx(move |s: &mut ShellState, tx| {
                    s.canvas.selection.set(Some(rename.clone()));
                    s.canvas.rename_selected(tx);
                })
            }))
            .child(
                action(if locked { "Unlock" } else { "Lock" }, &LOCK, locked)
                    .disabled(cs.read_only || inherited_lock)
                    .on_press(move |s: &mut ShellState| {
                        s.canvas.edit_items(vec![lock.clone()], Edit::Locked)
                    }),
            )
            .child(
                action("Toggle visibility", &EYE, !hidden)
                    .disabled(cs.read_only || inherited_lock)
                    .on_press(move |s: &mut ShellState| {
                        s.canvas.edit_items(vec![eye.clone()], Edit::Hidden)
                    }),
            )
            .child(
                el().key(menu_key.clone())
                    .role("button")
                    .label(menu_label)
                    .focusable(true)
                    .press_on_return()
                    .size(20., 22.)
                    .center()
                    .radius(4.)
                    .hover_fill(k.c.layer_01)
                    .child(text("…").font(type_::body()).color(k.c.text_muted))
                    .on_press_tx(move |s: &mut ShellState, tx| {
                        s.canvas.context_menu(Some(menu_item.clone()), &menu_key, tx);
                    }),
            )
            .pointer_buttons([rune::PointerButton::Secondary])
            .on_secondary_press(move |s: &mut ShellState, point, tx| {
                s.canvas.context_menu(Some(context_item.clone()), point, tx);
            })
            .on_press_tx(move |s: &mut ShellState, tx| {
                if !locked {
                    s.canvas.pick_row(item.clone(), tx.mods());
                }
            }),
        );
    }
    body
}

pub(super) fn wrap(frames: &mut [DesignFrame], items: &[Item], style: &str) -> Option<Vec<Item>> {
    let first = items.iter().find(|i| i.layer.is_some())?;
    let tree = &mut frames.iter_mut().find(|f| f.id == first.frame)?.layers;
    let target = first.layer.as_ref()?;
    let selected: HashSet<_> = items
        .iter()
        .filter(|i| i.frame == first.frame)
        .filter_map(|i| i.layer.as_ref())
        .collect();
    let id = format!("layer-{}", uuid::Uuid::new_v4());
    let siblings = tree.lists_mut().find(|list| list.contains(target))?;
    let index = siblings.iter().position(|s| selected.contains(s))?;
    let children = siblings
        .iter()
        .filter(|s| selected.contains(s))
        .cloned()
        .collect();
    siblings.retain(|s| !selected.contains(s));
    siblings.insert(index, id.clone());
    tree.nodes.push(DesignLayer::Element {
        id: id.clone(),
        tag: "div".into(),
        style: style.into(),
        children,
    });
    Some(vec![Item::new(&first.frame, Some(&id))])
}

pub(super) fn ungroup(frames: &mut Vec<DesignFrame>, items: &[Item]) -> Vec<Item> {
    let mut children = Vec::new();
    for item in items {
        let Some(id) = item.layer.as_ref() else {
            continue;
        };
        let Some(frame) = frames.iter_mut().find(|f| f.id == item.frame) else {
            continue;
        };
        let tree = &mut frame.layers;
        let Some(DesignLayer::Element {
            children: nodes, ..
        }) = tree.nodes.iter_mut().find(|n| {
            n.id() == id && matches!(n, DesignLayer::Element {children,..} if !children.is_empty())
        })
        else {
            continue;
        };
        let moved = std::mem::take(nodes);
        let Some(siblings) = tree.lists_mut().find(|list| list.contains(id)) else {
            continue;
        };
        let index = siblings.iter().position(|s| s == id).unwrap();
        siblings.splice(index..=index, moved.clone());
        children.extend(
            moved
                .into_iter()
                .map(|child| Item::new(&item.frame, Some(&child))),
        );
        arrange::delete(frames, std::slice::from_ref(item));
    }
    children.retain(|i| {
        frames
            .iter()
            .any(|f| f.id == i.frame && f.layers.selectable(i.layer.as_deref().unwrap()))
    });
    children
}

#[test]
fn wrapping_keeps_sibling_order_and_ungroup_restores_the_tree() {
    let mut cs = CanvasEditorState::default();
    let original = cs.pages[0].frames[0].clone();
    let ids = &original.layers.roots[..2];
    cs.selection.items = ids
        .iter()
        .rev()
        .map(|id| Item::new(&original.id, Some(id)))
        .collect();
    cs.edit(Edit::Wrap("display:flex"));
    let wrapper = cs.selection.layer().unwrap();
    assert_eq!(cs.pages[0].frames[0].layers.children(Some(wrapper)), ids);
    cs.edit(Edit::Ungroup);
    assert_eq!(cs.pages[0].frames[0], original);
    assert_eq!(cs.selection.items.len(), 2);
}

#[test]
fn ranges_skip_collapsed_descendants_and_locked_ancestors() {
    let mut cs = CanvasEditorState::default();
    let group = Item::new("frame-hero", Some("l-cta-row"));
    let child = Item::new("frame-hero", Some("l-btn-sec"));
    let rows = |s: &CanvasEditorState| s.layer_rows(&s.pages[0]);
    assert!(rows(&cs).iter().any(|r| r.item == child));
    cs.collapsed.insert(group.clone());
    assert!(!rows(&cs).iter().any(|r| r.item == child));
    cs.collapsed.clear();
    cs.edit_items(vec![group], Edit::Locked);
    assert!(rows(&cs).iter().any(|r| r.item == child && r.locked));
    cs.edit(Edit::Unlock);
    assert!(rows(&cs).iter().all(|r| !r.locked));
}
