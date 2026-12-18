use super::*;
use std::collections::{HashMap, HashSet};

struct Marquee {
    rect: [f32; 4],
    deep: bool,
}

impl Marquee {
    fn overlaps(&self, [l, t, w, h]: [f32; 4]) -> bool {
        let [x, y, width, height] = self.rect;
        if width == 0.0 && height == 0.0 {
            return (l..l + w).contains(&x) && (t..t + h).contains(&y);
        }
        l < x + width && t < y + height && l + w > x && t + h > y
    }

    fn covers(&self, [l, t, w, h]: [f32; 4]) -> bool {
        let [x, y, width, height] = self.rect;
        l >= x && t >= y && l + w <= x + width && t + h <= y + height
    }

    fn layers(
        &self,
        frame: &DesignFrame,
        bounds: &HashMap<String, [f32; 4]>,
        picked: &mut Vec<Item>,
    ) {
        let tree = &frame.layers;
        let children: HashMap<_, _> = tree
            .nodes
            .iter()
            .filter_map(|node| match node {
                DesignLayer::Element { id, children, .. } => Some((id, children)),
                DesignLayer::Text { .. } => None,
            })
            .collect();
        // Revisit a partially covered group after its children. Select the
        // group itself only when none of its children intersect the marquee.
        let mut seen = HashSet::new();
        let mut stack: Vec<_> = tree.roots.iter().rev().map(|id| (id, None)).collect();
        while let Some((id, before)) = stack.pop() {
            if let Some(count) = before {
                if picked.len() == count {
                    picked.push(Item::new(&frame.id, Some(id)));
                }
                continue;
            }
            if !seen.insert(id) || tree.locked.contains(id) || tree.hidden.contains(id) {
                continue;
            }
            let (Some(rect), Some(nodes)) = (bounds.get(id), children.get(id)) else {
                continue;
            };
            if !self.overlaps(*rect) {
                continue;
            }
            if self.deep && !self.covers(*rect) && !nodes.is_empty() {
                stack.push((id, Some(picked.len())));
                stack.extend(nodes.iter().rev().map(|child| (child, None)));
            } else {
                picked.push(Item::new(&frame.id, Some(id)));
            }
        }
    }
}

impl DesignLayerTree {
    fn selectable(&self, id: &str) -> bool {
        !self.locked.contains(id)
            && self
                .nodes
                .iter()
                .any(|node| matches!(node, DesignLayer::Element {id: node_id, ..} if node_id == id))
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Item {
    pub frame: String,
    pub layer: Option<String>,
}

impl Item {
    pub(super) fn new(frame: &str, layer: Option<&str>) -> Self {
        Self {
            frame: frame.into(),
            layer: layer.map(str::to_owned),
        }
    }

    fn exists(&self, frames: &[DesignFrame]) -> bool {
        frames.iter().any(|frame| {
            frame.id == self.frame
                && self
                    .layer
                    .as_ref()
                    .is_none_or(|id| frame.layers.nodes.iter().any(|node| node.id() == id))
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct Selection {
    pub items: Vec<Item>,
    anchor: Option<Item>,
    pub marquee: Option<[f32; 4]>,
    pub bounds: HashMap<String, HashMap<String, [f32; 4]>>,
}

impl Selection {
    pub(super) fn single(&self) -> Option<&Item> {
        match self.items.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    pub(super) fn layer(&self) -> Option<&str> {
        self.single()?.layer.as_deref()
    }

    pub(super) fn contains(&self, frame: &str, layer: Option<&str>) -> bool {
        self.items
            .iter()
            .any(|i| i.frame == frame && i.layer.as_deref() == layer)
    }

    pub(super) fn set(&mut self, item: Option<Item>) {
        self.items.clear();
        self.items.extend(item);
        self.anchor = None;
    }

    pub(super) fn toggle(&mut self, item: Item) {
        if let Some(index) = self.items.iter().position(|current| current == &item) {
            self.items.remove(index);
        } else {
            self.items.push(item);
        }
    }

    pub(super) fn sync(&mut self, frames: &[DesignFrame], reset: bool) {
        if reset {
            *self = Self::default();
            self.set(frames.first().map(|f| Item::new(&f.id, None)));
            return;
        }
        let previous = self.single().cloned();
        self.items.retain(|item| item.exists(frames));
        if self.items.is_empty() {
            if let Some(old) = previous {
                let frame = frames
                    .iter()
                    .find(|f| f.id == old.frame)
                    .or_else(|| frames.first());
                self.set(frame.map(|f| Item::new(&f.id, None)));
            }
        }
        self.bounds.retain(|id, layers| {
            let Some(frame) = frames.iter().find(|f| f.id == *id && !f.hidden) else {
                return false;
            };
            layers.retain(|lid, _| frame.layers.nodes.iter().any(|node| node.id() == lid));
            true
        });
        if self
            .anchor
            .as_ref()
            .is_some_and(|item| !item.exists(frames))
        {
            self.anchor = None;
        }
    }
}

impl CanvasEditorState {
    pub(crate) fn clear_selection(&mut self) {
        self.selection.set(None);
    }

    pub(super) fn pick_row(&mut self, item: Item, mods: rune::Mods) {
        let Some(page) = self.active_page() else {
            return;
        };
        let Some(frame) = page.frames.iter().find(|f| f.id == item.frame && !f.locked) else {
            return;
        };
        if item
            .layer
            .as_ref()
            .is_some_and(|id| !frame.layers.selectable(id))
        {
            return;
        }
        if mods.shift {
            if let Some(anchor) = &self.selection.anchor {
                let mut rows = Vec::new();
                for frame in page.frames.iter().filter(|f| !f.locked) {
                    rows.push(Item::new(&frame.id, None));
                    for id in &frame.layers.roots {
                        if frame.layers.selectable(id) {
                            rows.push(Item::new(&frame.id, Some(id)));
                        }
                    }
                }
                let from = rows.iter().position(|row| row == anchor);
                let to = rows.iter().position(|row| row == &item);
                if let (Some(a), Some(b)) = (from, to) {
                    self.selection.items = rows[a.min(b)..=a.max(b)].to_vec();
                    return;
                }
            }
        }
        if mods.cmd || mods.ctrl || mods.logo {
            self.selection.toggle(item.clone());
        } else {
            self.selection.set(Some(item.clone()));
        }
        self.selection.anchor = Some(item);
    }

    pub(super) fn select_siblings(&mut self, others: bool) {
        let Some(page) = self.active_page() else {
            return;
        };
        let first = self.selection.items.first();
        if others && first.is_none() {
            return;
        }
        let mut items: Vec<Item> = match first {
            Some(Item {
                frame,
                layer: Some(layer),
            }) => {
                let Some(f) = page.frames.iter().find(|f| &f.id == frame) else {
                    return;
                };
                let siblings = f
                    .layers
                    .nodes
                    .iter()
                    .find_map(|node| match node {
                        DesignLayer::Element { children, .. } if children.contains(layer) => {
                            Some(children)
                        }
                        _ => None,
                    })
                    .unwrap_or(&f.layers.roots);
                siblings
                    .iter()
                    .filter(|id| f.layers.selectable(id))
                    .map(|id| Item::new(frame, Some(id)))
                    .collect()
            }
            _ => page
                .frames
                .iter()
                .filter(|f| !f.hidden && !f.locked)
                .map(|f| Item::new(&f.id, None))
                .collect(),
        };
        if others {
            let selected: HashSet<_> = self.selection.items.iter().collect();
            items.retain(|i| !selected.contains(i));
        }
        self.selection.items = items;
    }

    pub(super) fn geometry_for(&self, frame: &DesignFrame, layer: Option<&str>) -> [f64; 4] {
        let rect = layer.and_then(|id| self.selection.bounds.get(&frame.id)?.get(id));
        if let (Some(page), Some(rect)) = (self.active_page(), rect) {
            if rect[2] > 0.0 && rect[3] > 0.0 {
                let vp = &page.viewport;
                return [
                    (f64::from(rect[0] - self.stage_origin[0]) - vp.x) / vp.zoom - frame.x,
                    (f64::from(rect[1] - self.stage_origin[1]) - vp.y) / vp.zoom - frame.y,
                    f64::from(rect[2]) / vp.zoom,
                    f64::from(rect[3]) / vp.zoom,
                ];
            }
        }
        frame.geometry(layer)
    }

    pub(super) fn drag_on_frame(&mut self, id: &str, drag: &rune::Drag, mods: rune::Mods) {
        if drag.phase == rune::Phase::Down {
            self.drag_frame_origin = None;
            let Some(frame) = self
                .active_page()
                .and_then(|page| page.frames.iter().find(|f| f.id == id && !f.locked))
            else {
                return;
            };
            let mut item = Item::new(id, None);
            if mods.cmd || mods.ctrl || mods.logo {
                // Layer bounds are in window coordinates, the gesture starts relative to the frame.
                let page = self.active_page().unwrap();
                let x = self.stage_origin[0]
                    + (page.viewport.x + frame.x * page.viewport.zoom) as f32
                    + drag.x;
                let y = self.stage_origin[1]
                    + (page.viewport.y + frame.y * page.viewport.zoom) as f32
                    + drag.y;
                if let Some(bounds) = self.selection.bounds.get(id) {
                    let mut hits = Vec::new();
                    Marquee {
                        rect: [x, y, 0.0, 0.0],
                        deep: true,
                    }
                    .layers(frame, bounds, &mut hits);
                    item.layer = hits.pop().and_then(|hit| hit.layer);
                }
            }
            if mods.shift {
                self.selection.toggle(item);
                return;
            }
            if item.layer.is_some() {
                self.selection.set(Some(item));
                return;
            }
        }
        if drag.cancelled() {
            if let Some((fid, x, y)) = self.drag_frame_origin.take() {
                if let Some(f) = self
                    .active_page_mut()
                    .and_then(|page| page.frames.iter_mut().find(|f| f.id == fid))
                {
                    f.x = x;
                    f.y = y;
                }
            }
            return;
        }
        apply_frame_drag(self, id, drag.phase, drag.dx, drag.dy);
    }

    pub(super) fn marquee(&mut self, drag: &mut rune::Drag, mods: rune::Mods) {
        if drag.cancelled() {
            self.selection.marquee = None;
            return;
        }
        if drag.phase == rune::Phase::Down {
            drag.data = if mods.shift { 1.0 } else { 0.0 };
            return;
        }
        let [x, y] = [drag.start_x.min(drag.x), drag.start_y.min(drag.y)];
        let [w, h] = [(drag.x - drag.start_x).abs(), (drag.y - drag.start_y).abs()];
        let moved = w.hypot(h) >= 5.0;
        if drag.phase == rune::Phase::Move {
            self.selection.marquee = moved.then_some([x, y, w, h]);
            return;
        }
        self.selection.marquee = None;
        let picked = if moved {
            self.items_in_rect(
                [x + self.stage_origin[0], y + self.stage_origin[1], w, h],
                mods.cmd || mods.ctrl || mods.logo,
            )
        } else {
            Vec::new()
        };
        if drag.data != 0.0 {
            for item in picked {
                self.selection.toggle(item);
            }
        } else {
            self.selection.items = picked;
        }
    }

    fn items_in_rect(&self, rect: [f32; 4], deep: bool) -> Vec<Item> {
        let Some(page) = self.active_page() else {
            return Vec::new();
        };
        let vp = &page.viewport;
        let marquee = Marquee { rect, deep };
        let mut touched = Vec::new();
        for f in page.frames.iter().filter(|f| !f.hidden && !f.locked) {
            let rect = [
                self.stage_origin[0] + (vp.x + f.x * vp.zoom) as f32,
                self.stage_origin[1] + (vp.y + f.y * vp.zoom) as f32,
                (f.width * vp.zoom) as f32,
                (f.height * vp.zoom) as f32,
            ];
            if marquee.overlaps(rect) {
                touched.push((f, marquee.covers(rect)));
            }
        }
        let frames_only = !deep && touched.iter().any(|(_, covered)| *covered);
        let mut picked = Vec::new();
        for (frame, covered) in touched {
            if frames_only || covered {
                picked.push(Item::new(&frame.id, None));
            } else if let Some(bounds) = self.selection.bounds.get(&frame.id) {
                marquee.layers(frame, bounds, &mut picked);
            }
        }
        picked
    }

    pub(super) fn selection_geometry(&self, frame: &DesignFrame) -> [f64; 4] {
        self.geometry_for(frame, self.selection.layer())
    }
}

#[test]
fn deep_marquee_prefers_children_and_skips_locked_or_hidden_layers() {
    let frame = parse_frame(
        &serde_json::json!({
            "layers": {"roots":["group"], "nodes":[
                {"id":"group","type":"element","children":["locked","hidden","child"]},
                {"id":"locked","type":"element","attributes":{"data-locked":"true"}},
                {"id":"hidden","type":"element","attributes":{"data-hidden":"true"}},
                {"id":"child","type":"element"}
            ]}
        }),
        "f".into(),
    );
    let bounds = HashMap::from([
        ("group".into(), [0., 0., 100., 100.]),
        ("locked".into(), [5., 5., 10., 10.]),
        ("hidden".into(), [5., 5., 10., 10.]),
        ("child".into(), [20., 20., 10., 10.]),
    ]);
    let pick = |size, deep| {
        let mut hits = Vec::new();
        Marquee {
            rect: [0., 0., size, size],
            deep,
        }
        .layers(&frame, &bounds, &mut hits);
        hits
    };
    let group = vec![Item::new("f", Some("group"))];
    assert_eq!(pick(40., false), group);
    assert_eq!(pick(40., true), [Item::new("f", Some("child"))]);
    assert_eq!(pick(100., true), group);
    assert_eq!(pick(15., true), group);
}
