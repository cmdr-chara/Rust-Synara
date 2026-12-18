use super::*;
use rune::{Key, KeyEvent};

impl DesignLayerTree {
    pub(super) fn parent(&self, child: &str) -> Option<&str> {
        self.nodes.iter().find_map(|node| match node {
            DesignLayer::Element { id, children, .. } if children.iter().any(|c| c == child) => {
                Some(id.as_str())
            }
            _ => None,
        })
    }

    pub(super) fn children(&self, parent: Option<&str>) -> &[String] {
        let Some(parent) = parent else {
            return &self.roots;
        };
        self.nodes
            .iter()
            .find_map(|node| match node {
                DesignLayer::Element { id, children, .. } if id == parent => {
                    Some(children.as_slice())
                }
                _ => None,
            })
            .unwrap_or_default()
    }
}

fn adjacent<T>(list: &[T], current: Option<usize>, reverse: bool) -> Option<&T> {
    if list.is_empty() {
        return None;
    }
    let next = match (current, reverse) {
        (Some(i), false) => (i + 1) % list.len(),
        (Some(i), true) => (i + list.len() - 1) % list.len(),
        (None, false) => 0,
        (None, true) => list.len() - 1,
    };
    list.get(next)
}

impl CanvasEditorState {
    pub(super) fn frame_for(&self, item: &Item) -> Option<&DesignFrame> {
        self.active_page()?
            .frames
            .iter()
            .find(|f| f.id == item.frame)
    }

    pub(super) fn world_rect(&self, item: &Item) -> Option<[f64; 4]> {
        let frame = self.frame_for(item)?;
        if frame.hidden {
            return None;
        }
        let mut rect = self.geometry_for(frame, item.layer.as_deref());
        if item.layer.is_some() {
            rect[0] += frame.x;
            rect[1] += frame.y;
        }
        Some(rect)
    }

    pub(super) fn zoom_action(&mut self, action: &str) {
        if action == "Toggle UI" {
            self.ui_hidden = !self.ui_hidden;
            return;
        }
        let [w, h] = self.stage_size;
        let Some(page) = self.active_page() else {
            return;
        };
        let vp = &page.viewport;
        let next = match action {
            "Fit canvas" | "Fit selection" => {
                let mut selection = self
                    .selection
                    .items
                    .iter()
                    .filter_map(|i| self.world_rect(i))
                    .peekable();
                if action == "Fit selection" && selection.peek().is_some() {
                    fit_rects(selection, w, h, 80., 2.)
                } else {
                    fit_frames(&page.frames, w, h, 80., 2.)
                }
            }
            _ => {
                let zoom = match action {
                    "Zoom in" => vp.zoom * 1.25,
                    "Zoom out" => vp.zoom * 0.8,
                    "200%" => 2.,
                    _ => 1.,
                };
                zoom_design_canvas(vp, w / 2., h / 2., zoom)
            }
        };
        if next != *vp {
            self.pages[self.active_page_idx].viewport = next;
            self.persist_viewport();
        }
    }

    pub(super) fn step_frame(&mut self, reverse: bool) {
        let Some(page) = self.active_page() else {
            return;
        };
        let frames: Vec<_> = page
            .frames
            .iter()
            .filter(|f| !f.hidden && !f.locked)
            .collect();
        let at = self
            .selection
            .items
            .first()
            .and_then(|item| frames.iter().position(|f| f.id == item.frame));
        if let Some(next) = adjacent(&frames, at, reverse) {
            self.selection.set(Some(Item::new(&next.id, None)));
            self.zoom_action("Fit selection");
        }
    }

    pub(super) fn select_parent(&mut self) {
        let Some(item) = self.selection.items.first() else {
            return;
        };
        let Some(id) = item.layer.as_deref() else {
            return;
        };
        let Some(frame) = self.frame_for(item) else {
            return;
        };
        self.selection
            .set(Some(Item::new(&frame.id, frame.layers.parent(id))));
    }

    pub(super) fn select_children(&mut self) {
        let Some(item) = self.selection.items.first() else {
            return;
        };
        let Some(frame) = self.frame_for(item) else {
            return;
        };
        let tree = &frame.layers;
        let children: Vec<_> = tree
            .children(item.layer.as_deref())
            .iter()
            .filter(|id| tree.selectable(id))
            .map(|id| Item::new(&frame.id, Some(id)))
            .collect();
        if !children.is_empty() {
            self.selection.items = children;
        }
    }

    pub(super) fn cycle_sibling(&mut self, reverse: bool) {
        let Some(item) = self.selection.single() else {
            return;
        };
        let Some(layer) = item.layer.as_deref() else {
            return;
        };
        let Some(frame) = self.frame_for(item) else {
            return;
        };
        let tree = &frame.layers;
        let siblings: Vec<_> = tree
            .children(tree.parent(layer))
            .iter()
            .filter(|id| tree.selectable(id))
            .collect();
        let at = siblings.iter().position(|id| *id == layer);
        if let Some(next) = adjacent(&siblings, at, reverse) {
            self.selection.set(Some(Item::new(&item.frame, Some(next))));
        }
    }

    pub(super) fn navigation_key(&mut self, ev: &KeyEvent, key: Option<char>) -> bool {
        let mods = ev.mods;
        let plain = !mods.cmd && !mods.logo && !mods.ctrl && !mods.alt;
        if ev.key == Key::Escape {
            if self.comment.cancel() {
                self.set_tool("select");
                return true;
            }
            if self.cancel_frame_drag() {
                return true;
            }
            if self.tool == "select"
                && self.inspector.resize.is_none()
                && self.selection.marquee.is_none()
            {
                if mods.ctrl || mods.shift || self.selection.layer().is_none() {
                    self.clear_selection();
                } else {
                    self.select_parent();
                }
            }
            self.set_tool("select");
            return true;
        }
        if self.drag_frame_origin.is_some()
            || self.drawing.is_some()
            || self.inspector.resize.is_some()
        {
            return false;
        }
        if plain {
            match ev.key {
                Key::Text(ref ch) if ch == " " && !mods.shift => self.space_held = true,
                Key::Enter if mods.shift => self.select_parent(),
                Key::Enter if !self.read_only => self.select_children(),
                Key::Tab if self.selection.layer().is_some() => self.cycle_sibling(mods.shift),
                Key::PageUp | Key::PageDown if !mods.shift => {
                    let step = if ev.key == Key::PageUp { -1 } else { 1 };
                    let next = self.active_page_idx.wrapping_add_signed(step);
                    if next < self.pages.len() {
                        self.select_page(next);
                    }
                }
                _ => return self.character_navigation(key, mods),
            }
            return true;
        }
        self.character_navigation(key, mods)
    }

    fn character_navigation(&mut self, key: Option<char>, mods: rune::Mods) -> bool {
        let Some(ch) = key else { return false };
        if mods.alt {
            if ch == 'l' && !mods.shift && !mods.cmd && !mods.ctrl {
                self.collapse_layers();
                return true;
            }
            if ch == '1' && !mods.shift && !mods.cmd && !mods.ctrl {
                self.left_tab = "layers".into();
                self.ui_hidden = false;
                return true;
            }
            return false;
        }
        let command = mods.cmd || mods.logo || mods.ctrl;
        let zoom_digit =
            !command && (mods.shift || self.selection.items.is_empty() || self.read_only);
        match ch {
            'c' if !command && mods.shift => self.comment.hidden = !self.comment.hidden,
            'c' | 'y' if !command && !mods.shift && !self.read_only => {
                self.set_tool("comment");
                self.left_tab = "comments".into();
                self.comment.hidden = false;
            }
            'n' if !command => self.step_frame(mods.shift),
            '\\' if !command && !mods.shift => self.select_parent(),
            '\\' if command && !mods.shift => self.zoom_action("Toggle UI"),
            '.' if !command && !mods.shift => self.zoom_action("Toggle UI"),
            '=' | '+' => self.zoom_action("Zoom in"),
            '-' if !mods.shift => self.zoom_action("Zoom out"),
            '0' if zoom_digit || command => self.zoom_action("100%"),
            '1' if zoom_digit => self.zoom_action("Fit canvas"),
            '2' if zoom_digit => self.zoom_action("Fit selection"),
            _ => return false,
        }
        true
    }
}

#[test]
fn keyboard_walks_layers_and_fits_reachable_frames() {
    let mut cs = CanvasEditorState::default();
    cs.load_document(
        &serde_json::json!({"work":{"id":"work","pages":[{"id":"p","frames":[
            {"id":"first","layers":{"roots":["parent"],"nodes":[
                {"type":"element","id":"parent","children":["a","b","locked"]},
                {"type":"element","id":"a"},{"type":"element","id":"b"},
                {"type":"element","id":"locked","attributes":{"data-locked":"true"}}
            ]}},
            {"id":"hidden","hidden":true},{"id":"locked","locked":true},
            {"id":"last","width":100,"height":80,"x":500,"y":200}
        ]}]}}),
    );
    cs.stage_size = [800., 600.];
    let key = |key| KeyEvent {
        key,
        mods: Default::default(),
    };
    cs.canvas_key(&key(Key::Enter), None);
    assert_eq!(cs.selection.layer(), Some("parent"));
    cs.canvas_key(&key(Key::Enter), None);
    assert_eq!(cs.selection.items.len(), 2);
    cs.selection.items.pop();
    cs.canvas_key(&key(Key::Tab), None);
    assert_eq!(cs.selection.layer(), Some("b"));
    cs.canvas_key(&key(Key::Escape), None);
    assert_eq!(cs.selection.layer(), Some("parent"));
    cs.canvas_key(&key(Key::Text("n".into())), Some('n'));
    assert!(cs.selection.contains("last", None));
    let vp = &cs.pages[0].viewport;
    assert_eq!((vp.x, vp.y, vp.zoom), (-700., -180., 2.));
    cs.step_frame(false);
    assert!(cs.selection.contains("first", None));
}
