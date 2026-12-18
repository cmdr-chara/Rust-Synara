//! Batch edits reuse restoreFrames for validation, revision checks and one undo step.
use super::arrange::{Alignment, Order};
use super::*;
use serde_json::json;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub(super) enum Edit {
    Nudge(f64, f64),
    Resize(f64, f64),
    Sizing(bool),
    Clip,
    Text(typography::Action),
    Align(Alignment),
    Arrange(Order),
    Style(Value),
    PasteStyle(String),
    Hidden,
    Locked,
    Unlock,
    Delete,
    Duplicate,
    Wrap(&'static str),
    Ungroup,
    Paste(std::sync::Arc<clipboard::Contents>, clipboard::Mode),
    Rename(String),
}

#[derive(Clone)]
struct Pending {
    page: String,
    ids: Vec<String>,
    targets: Vec<Item>,
    select: Option<Vec<Item>>,
}

#[derive(Clone, Default)]
pub(super) struct Edits {
    pending: Option<Pending>,
    queued: VecDeque<(Vec<Item>, Edit)>,
    pub(super) style: Option<String>,
    digit: Option<(Instant, u32)>,
}

impl Edits {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn failed(&mut self) {
        self.pending = None;
        self.queued.clear();
    }
}

impl DesignFrame {
    // Keep opaque attributes (including asset references and accessibility
    // metadata) alongside the fields the inspector knows how to edit.
    pub(super) fn snapshot(&self) -> Value {
        let tree = &self.layers;
        let nodes: Vec<_> = tree
            .nodes
            .iter()
            .map(|node| tree.snapshot_node(node))
            .collect();
        json!({"id":self.id,"title":self.title,"width":self.width as i64,"height":self.height as i64,
            "x":self.x,"y":self.y,"revision":self.revision,"style":self.style,
            "hidden":self.hidden.then_some(true),"locked":self.locked.then_some(true),
            "layers":{"roots":tree.roots,"nodes":nodes}})
    }
}

impl DesignLayerTree {
    pub(super) fn snapshot_node(&self, node: &DesignLayer) -> Value {
        match node {
            DesignLayer::Text { id, text } => json!({"id":id,"type":"text","text":text}),
            DesignLayer::Element {
                id,
                tag,
                style,
                children,
            } => {
                let mut attrs = self.attributes.get(id).cloned().unwrap_or_default();
                if !style.is_empty() {
                    attrs.insert("style".into(), json!(style));
                }
                if let Some(name) = self.names.get(id) {
                    attrs.insert("data-name".into(), json!(name));
                }
                if self.hidden.contains(id) {
                    attrs.insert("data-hidden".into(), json!("true"));
                }
                if self.locked.contains(id) {
                    attrs.insert("data-locked".into(), json!("true"));
                }
                json!({"id":id,"type":"element","tag":tag,"attributes":attrs,"children":children})
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrow_commands_apply_to_unlocked_targets_and_replay_together() {
        let mut cs = CanvasEditorState::default();
        cs.select_siblings(false);
        let original = cs.pages[0].frames.clone();
        let mut arrow = rune::KeyEvent {
            key: rune::Key::Right,
            mods: rune::Mods {
                shift: true,
                ..Default::default()
            },
        };
        assert!(cs.canvas_key(&arrow, None));
        for (i, f) in cs.pages[0].frames.iter().enumerate() {
            assert_eq!(f.x, original[i].x + 8.);
        }
        arrow.mods.cmd = true;
        assert!(cs.canvas_key(&arrow, None));
        for (i, f) in cs.pages[0].frames.iter().enumerate() {
            assert_eq!(f.width, original[i].width + 8.);
        }
        cs.replay(false);
        cs.replay(false);
        assert_eq!(cs.pages[0].frames, original);
        cs.pages[0].frames[0].locked = true;
        cs.canvas_key(&arrow, None);
        assert_eq!(cs.pages[0].frames[0].width, original[0].width);
        assert_eq!(cs.pages[0].frames[1].width, original[1].width + 8.);
    }

    #[test]
    fn mixed_widths_distribute_by_gap_and_align_to_bounds() {
        let mut cs = CanvasEditorState::default();
        let mut three = cs.pages[0].frames[0].clone();
        three.id = "third".into();
        cs.pages[0].frames.push(three);
        for (frame, (x, w)) in
            cs.pages[0]
                .frames
                .iter_mut()
                .zip([(90., 20.), (0., 40.), (45., 10.)])
        {
            frame.x = x;
            frame.width = w;
        }
        cs.select_siblings(false);
        cs.edit(Edit::Align(Alignment::Horizontal));
        assert_eq!(cs.pages[0].frames[2].x, 60.);
        cs.edit(Edit::Align(Alignment::Center));
        for frame in &cs.pages[0].frames {
            assert_eq!(frame.x + frame.width / 2., 55.);
        }
        cs.edit(Edit::Align(Alignment::Right));
        for frame in &cs.pages[0].frames {
            assert_eq!(frame.x + frame.width, 75.);
        }
    }

    #[test]
    fn nested_duplicate_keeps_attributes_and_delete_removes_only_copies() {
        let mut cs = CanvasEditorState::default();
        let f = &mut cs.pages[0].frames[0];
        f.layers.attributes.insert(
            "l-btn-sec".into(),
            json!({"title":"Preserve","aria-label":"Go"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let original = f.clone();
        cs.selection
            .set(Some(Item::new("frame-hero", Some("l-cta-row"))));
        cs.edit(Edit::Duplicate);
        let f = &cs.pages[0].frames[0];
        assert_eq!(f.layers.roots.len(), 5);
        let raw = f.snapshot();
        assert_eq!(
            raw["layers"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|n| n["attributes"]["aria-label"] == "Go")
                .count(),
            2
        );
        assert_eq!(parse_frame(&raw, f.id.clone()), *f);
        cs.edit(Edit::Delete);
        assert_eq!(cs.pages[0].frames[0], original);
    }

    #[test]
    fn align_layers_and_process_two_opacity_digits() {
        let mut cs = CanvasEditorState::default();
        let f = &mut cs.pages[0].frames[0];
        for (id, x) in [("l-title", 30), ("l-sub", 70)] {
            f.patch_styles(
                Some(id),
                &json!({"position":"absolute","left":format!("{x}px")}),
            );
        }
        cs.selection.items = vec![
            Item::new("frame-hero", Some("l-title")),
            Item::new("frame-hero", Some("l-sub")),
        ];
        cs.edit(Edit::Align(Alignment::Left));
        for digit in ['3', '6'] {
            cs.canvas_key(
                &rune::KeyEvent {
                    key: rune::Key::Text(digit.to_string()),
                    mods: Default::default(),
                },
                Some(digit),
            );
        }
        let f = &cs.pages[0].frames[0];
        for id in ["l-title", "l-sub"] {
            let css = parse_inline_style(f.styles(Some(id)));
            assert_eq!(css.left, Some(30.));
            assert_eq!(css.opacity, Some(0.36));
        }
    }
}

impl CanvasEditorState {
    pub(super) fn copy_styles(&mut self) {
        self.edits.style = self.selection.items.first().and_then(|item| {
            self.frame_for(item)
                .map(|frame| frame.styles(item.layer.as_deref()).to_owned())
        });
    }

    pub(super) fn paste_styles(&mut self) -> bool {
        let Some(style) = self.edits.style.clone() else {
            return false;
        };
        self.edit(Edit::PasteStyle(style));
        true
    }

    pub(super) fn flex_edit(&self, add: bool) -> Edit {
        if !add {
            return Edit::Style(
                json!({"display":null,"flex-direction":null,"flex-wrap":null,"align-items":null,
                "justify-content":null,"gap":null,"row-gap":null,"column-gap":null}),
            );
        }
        if self
            .selection
            .items
            .iter()
            .filter(|item| item.layer.is_some())
            .count()
            > 1
        {
            return Edit::Wrap("display:flex;flex-direction:column");
        }
        Edit::Style(json!({"display":"flex","flex-direction":"column"}))
    }

    pub(super) fn edit_key(&mut self, ev: &rune::KeyEvent, key: Option<char>) -> bool {
        use rune::Key;
        let m = ev.mods;
        let cmd = m.cmd || m.logo;
        if cmd && m.shift && key == Some('e') {
            self.export_selection();
            return true;
        }
        if self.read_only {
            return false;
        }
        if cmd && m.alt && m.shift && key == Some('l') {
            self.edit(Edit::Unlock);
            return true;
        }
        if self.selection.items.is_empty() {
            return false;
        }
        if let Some(action) = typography::shortcut(cmd, m, key) {
            self.edit(Edit::Text(action));
            return true;
        }
        if cmd && m.alt && key == Some('c') {
            self.copy_styles();
            return true;
        }
        let step = if m.shift { 8. } else { 1. };
        let delta = match ev.key {
            Key::Up => Some((0., -step)),
            Key::Down => Some((0., step)),
            Key::Left => Some((-step, 0.)),
            Key::Right => Some((step, 0.)),
            _ => None,
        };
        let edit = if let Some((x, y)) = delta {
            if cmd && m.alt && y != 0. {
                Edit::Arrange(if y < 0. {
                    Order::Forward
                } else {
                    Order::Backward
                })
            } else if cmd && !m.alt {
                Edit::Resize(x, y)
            } else {
                Edit::Nudge(x, y)
            }
        } else if cmd && ev.key == Key::Backspace {
            Edit::Ungroup
        } else if matches!(ev.key, Key::Backspace | Key::Delete) {
            Edit::Delete
        } else if let Some(ch) = key {
            match (cmd, m.alt, m.shift, ch) {
                (true, true, _, 'v') => return self.paste_styles(),
                (true, false, false, 'd') => Edit::Duplicate,
                (true, true, false, 'g') => Edit::Wrap("display:flex;flex-direction:column"),
                (true, false, true, 'g') => Edit::Ungroup,
                (false, false, true, 'f') => Edit::Wrap(""),
                (true, true, true, 'r' | 'f') => Edit::Sizing(ch == 'f'),
                (false, true, false, 'c') => Edit::Clip,
                (false, _, true, 'a') => self.flex_edit(!m.alt),
                (true, false, true, 'h') => Edit::Hidden,
                (true, false, true, 'l') => Edit::Locked,
                (false, true, false, ch) if self.selection.items.len() > 1 => {
                    let Some(mode) = Alignment::shortcut(ch, m.ctrl) else {
                        return false;
                    };
                    Edit::Align(mode)
                }
                (_, _, _, '[' | ']') => Edit::Arrange(Order::shortcut(ch == ']', cmd && !m.alt)),
                (false, false, false, '0'..='9') if !m.ctrl => {
                    let digit = ch.to_digit(10).unwrap();
                    let percent = if let Some((_, prior)) = self
                        .edits
                        .digit
                        .take()
                        .filter(|(at, _)| at.elapsed() <= Duration::from_millis(600))
                    {
                        prior * 10 + digit
                    } else {
                        self.edits.digit = Some((Instant::now(), digit));
                        if digit == 0 {
                            100
                        } else {
                            digit * 10
                        }
                    };
                    Edit::Style(json!({"opacity":(percent as f64 /100.).to_string()}))
                }
                _ => return false,
            }
        } else {
            return false;
        };
        self.edit(edit);
        true
    }

    pub(super) fn edit(&mut self, edit: Edit) {
        self.edit_items(self.selection.items.clone(), edit);
    }

    pub(super) fn edit_items(&mut self, targets: Vec<Item>, edit: Edit) {
        if self.read_only || self.restoring() {
            return;
        }
        let Some(page) = self.active_page() else {
            return;
        };
        if let Some(pending) = &self.edits.pending {
            // Key repeats must start at the last confirmed position.
            if pending.page == page.id {
                self.edits.queued.push_back((targets, edit));
            }
            return;
        }
        let mut frames = page.frames.clone();
        let mut select = None;
        let editable: Vec<_> = targets
            .iter()
            .filter(|item| {
                self.frame_for(item).is_some_and(|frame| {
                    matches!(edit, Edit::Locked | Edit::Hidden | Edit::Unlock)
                        || (!frame.locked
                            && item
                                .layer
                                .as_deref()
                                .is_none_or(|id| frame.layers.selectable(id)))
                })
            })
            .cloned()
            .collect();
        match &edit {
            Edit::Text(action) => typography::apply(&mut frames, &editable, *action),
            Edit::Wrap(style) => select = layers::wrap(&mut frames, &editable, style),
            Edit::Ungroup => select = Some(layers::ungroup(&mut frames, &editable)),
            Edit::Paste(contents, mode) => {
                let Some(created) = contents.paste(self, &mut frames, &editable, *mode) else {
                    self.status_msg = "Select an unlocked destination frame.".into();
                    return;
                };
                select = Some(created);
            }
            Edit::Unlock => {
                for frame in &mut frames {
                    frame.locked = false;
                    frame.layers.locked.clear();
                }
            }
            Edit::Duplicate => select = Some(arrange::duplicate(&mut frames, &editable)),
            Edit::Delete => {
                arrange::delete(&mut frames, &editable);
                select = Some(Vec::new());
            }
            Edit::Arrange(order) => arrange::reorder(&mut frames, &editable, *order),
            Edit::Align(mode) => self.align(&mut frames, &editable, *mode),
            _ => self.modify_items(&mut frames, &editable, &edit),
        }
        if frames == page.frames {
            return;
        }
        if self.can_persist() {
            let changed: Vec<_> = frames.iter().filter(|f| !page.frames.contains(f)).collect();
            let removed: Vec<_> = page
                .frames
                .iter()
                .filter(|f| !frames.iter().any(|n| n.id == f.id))
                .map(|f| f.id.clone())
                .collect();
            if changed.len() > 48 || removed.len() > 48 || frames.len() > 48 {
                self.status_msg = "A canvas page holds at most 48 frames.".into();
                return;
            }
            let mut ids: Vec<_> = changed
                .iter()
                .map(|f| f.id.clone())
                .chain(removed.iter().cloned())
                .collect();
            if ids.is_empty() {
                ids.extend(editable.iter().map(|i| i.frame.clone()));
            }
            let mut payload = json!({"workId":self.active_work_id,"pageId":page.id,
                "expectedUpdatedAt":self.history.updated_at(),
                "frames":changed.iter().map(|f| f.snapshot()).collect::<Vec<_>>(),
                "removeFrameIds":removed,"order":frames.iter().map(|f|&f.id).collect::<Vec<_>>()});
            if let Edit::Paste(contents, _) = &edit {
                if let Some(source) = contents
                    .source()
                    .filter(|s| s["workId"] != self.active_work_id)
                {
                    payload["source"] = source;
                }
            }
            self.edits.pending = Some(Pending {
                page: page.id.clone(),
                ids,
                targets,
                select,
            });
            crate::commands::send(crate::commands::ShellCommand::CanvasRestore(payload));
        } else {
            self.selection.sync(&frames, false);
            self.pages[self.active_page_idx].frames = frames;
            if let Some(items) = select {
                self.selection.items = items;
            }
            self.record_preview();
        }
    }

    pub(super) fn finish_batch(&mut self, response: &Value) {
        let Some(pending) = self.edits.pending.take() else {
            return;
        };
        let ids: Vec<_> = pending.ids.iter().map(String::as_str).collect();
        let still_selected = self.selection.items == pending.targets;
        if !self.load_edit(response, &ids)
            || !self.active_page().is_some_and(|p| p.id == pending.page)
        {
            self.edits.queued.clear();
            return;
        }
        if let Some(items) = pending.select.filter(|_| still_selected) {
            self.selection.items = items;
        }
        while !self.edits.busy() {
            let Some((targets, edit)) = self.edits.queued.pop_front() else {
                break;
            };
            self.edit_items(targets, edit);
        }
    }

    fn modify_items(&self, frames: &mut [DesignFrame], items: &[Item], edit: &Edit) {
        let flag_on = !items.iter().all(|i| {
            self.frame_for(i).is_some_and(|f| match edit {
                Edit::Clip => parse_inline_style(f.styles(i.layer.as_deref())).clip,
                Edit::Hidden => i
                    .layer
                    .as_ref()
                    .map_or(f.hidden, |id| f.layers.hidden.contains(id)),
                Edit::Locked => i
                    .layer
                    .as_ref()
                    .map_or(f.locked, |id| f.layers.locked.contains(id)),
                _ => false,
            })
        });
        for item in items {
            let Some(frame) = frames.iter_mut().find(|f| f.id == item.frame) else {
                continue;
            };
            let layer = item.layer.as_deref();
            match edit {
                Edit::Clip => {
                    frame.patch_styles(layer,&json!({"overflow":flag_on.then_some("hidden"),"overflow-x":null,"overflow-y":null}));
                }
                Edit::Sizing(fill) => {
                    if items.iter().any(|i| i.layer.is_none()) {
                        return;
                    }
                    let parent = layer.and_then(|id| frame.layers.parent(id));
                    let container = parse_inline_style(frame.styles(parent));
                    let size = if *fill { "100%" } else { "fit-content" };
                    let mut patch = json!({"width":size,"height":size});
                    if container.flex {
                        patch["flex-grow"] = Value::Null;
                        patch["flex-basis"] = Value::Null;
                        patch["flex"] = json!(fill.then_some("1 1 0px"));
                        if *fill {
                            patch[if container.row_dir { "width" } else { "height" }] = Value::Null;
                        }
                    }
                    frame.patch_styles(layer, &patch);
                }
                Edit::Nudge(dx, dy) => {
                    if let Some(id) = layer {
                        let css = parse_inline_style(frame.styles(layer));
                        if !css.absolute {
                            let parent = frame.layers.parent(id);
                            let row = parse_inline_style(frame.styles(parent)).row_dir;
                            let step = if row { *dx } else { *dy };
                            if step != 0. {
                                arrange::reorder_layer(
                                    &mut frame.layers,
                                    id,
                                    Order::shortcut(step > 0., true),
                                );
                            }
                            continue;
                        }
                    }
                    arrange::shift(frame, layer, *dx, *dy);
                }
                Edit::Resize(dw, dh) => {
                    if layer.is_some() {
                        let [_, _, w, h] = self.geometry_for(frame, layer);
                        let mut patch = json!({});
                        if *dw != 0. {
                            patch["width"] = json!(format!("{}px", (w.round() + dw).max(0.)));
                        }
                        if *dh != 0. {
                            patch["height"] = json!(format!("{}px", (h.round() + dh).max(0.)));
                        }
                        frame.patch_styles(layer, &patch);
                    } else {
                        frame.width = (frame.width + dw).clamp(16., 4096.);
                        frame.height = (frame.height + dh).clamp(16., 16384.);
                    }
                }
                Edit::Style(patch) => frame.patch_styles(layer, patch),
                Edit::PasteStyle(style) => {
                    if let Some(id) = layer {
                        if let Some(DesignLayer::Element { style: target, .. }) =
                            frame.layers.nodes.iter_mut().find(|n| n.id() == id)
                        {
                            target.clone_from(style);
                        }
                    } else {
                        frame.style.clone_from(style);
                    }
                }
                Edit::Hidden | Edit::Locked => {
                    let hidden = matches!(edit, Edit::Hidden);
                    if let Some(id) = layer {
                        let flags = if hidden {
                            &mut frame.layers.hidden
                        } else {
                            &mut frame.layers.locked
                        };
                        if flag_on {
                            flags.insert(id.into());
                        } else {
                            flags.remove(id);
                        }
                    } else if hidden {
                        frame.hidden = flag_on;
                    } else {
                        frame.locked = flag_on;
                    }
                }
                Edit::Rename(name) => {
                    if let Some(id) = layer {
                        frame.layers.names.insert(id.into(), name.clone());
                    } else {
                        frame.title.clone_from(name);
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}
