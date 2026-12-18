use super::edits::Edit;
use super::*;
use serde_json::json;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy)]
pub(super) enum Alignment {
    Left,
    Center,
    Right,
    Top,
    Middle,
    Bottom,
    Horizontal,
    Vertical,
}

impl Alignment {
    pub(super) fn shortcut(ch: char, distribute: bool) -> Option<Self> {
        use Alignment::*;
        Some(match (distribute, ch) {
            (true, 'h') => Horizontal,
            (true, 'v') => Vertical,
            (false, 'a') => Left,
            (false, 'd') => Right,
            (false, 'w') => Top,
            (false, 's') => Bottom,
            (false, 'h') => Center,
            (false, 'v') => Middle,
            _ => return None,
        })
    }
}

pub(super) fn shift(frame: &mut DesignFrame, layer: Option<&str>, dx: f64, dy: f64) {
    if layer.is_some() {
        let [x, y, ..] = frame.geometry(layer);
        let mut patch = json!({});
        if dx != 0. {
            patch["left"] = json!(format!("{}px", x + dx));
        }
        if dy != 0. {
            patch["top"] = json!(format!("{}px", y + dy));
        }
        frame.patch_styles(layer, &patch);
    } else {
        frame.x += dx;
        frame.y += dy;
    }
}

impl CanvasEditorState {
    fn freeform(&self, items: &[Item]) -> bool {
        items.len() > 1
            && (items.iter().all(|i| i.layer.is_none())
                || items.iter().all(|i| {
                    i.layer.is_some()
                        && self.frame_for(i).is_some_and(|f| {
                            parse_inline_style(f.styles(i.layer.as_deref())).absolute
                        })
                }))
    }

    pub(super) fn align(&self, frames: &mut [DesignFrame], items: &[Item], mode: Alignment) {
        use Alignment::*;
        if !self.freeform(items) {
            return;
        }
        let axis = usize::from(matches!(mode, Top | Middle | Bottom | Vertical));
        let mut boxes: Vec<_> = items
            .iter()
            .filter_map(|item| {
                let rect = self.world_rect(item)?;
                Some((item, rect[axis], rect[axis + 2]))
            })
            .collect();
        if boxes.len() < 2 {
            return;
        }
        boxes.sort_by(|a, b| a.1.total_cmp(&b.1));
        let start = boxes[0].1;
        let end = boxes
            .iter()
            .map(|(_, p, s)| p + s)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut cursor = start;
        let (_, last, width) = boxes[boxes.len() - 1];
        let gap = (last + width - start - boxes.iter().map(|b| b.2).sum::<f64>())
            / (boxes.len() - 1) as f64;
        if matches!(mode, Horizontal | Vertical) && boxes.len() < 3 {
            return;
        }
        for (item, pos, size) in boxes {
            let target = match mode {
                Left | Top => start,
                Right | Bottom => end - size,
                Center | Middle => (start + end - size) / 2.,
                Horizontal | Vertical => cursor,
            };
            cursor += gap + size;
            let Some(frame) = frames.iter_mut().find(|f| f.id == item.frame) else {
                continue;
            };
            let mut delta = [0., 0.];
            delta[axis] = if item.layer.is_none() {
                (target + 0.5).floor() - pos
            } else {
                target - pos
            };
            shift(frame, item.layer.as_deref(), delta[0], delta[1]);
        }
    }
}

pub(super) fn controls(cs: &CanvasEditorState, k: &Kit) -> El {
    use Alignment::*;
    let mut group = col().key("dc-alignment").w_full().gap(4.);
    if !cs.freeform(&cs.selection.items) {
        return group;
    }
    for modes in [
        vec![("Left", Left), ("Center", Center), ("Right", Right)],
        vec![("Top", Top), ("Middle", Middle), ("Bottom", Bottom)],
        vec![("Horizontal", Horizontal), ("Vertical", Vertical)],
    ] {
        let mut buttons = row().w_full().gap(2.);
        if modes.len() == 2 {
            if cs.selection.items.len() < 3 {
                break;
            }
            group = group.child(
                text("Distribute spacing")
                    .font(type_::ui_sm())
                    .color(k.c.text_muted),
            );
        }
        for (label, mode) in modes {
            buttons = buttons.child(
                chrome::button(label, k)
                    .grow(1.)
                    .px(2.)
                    .disabled(cs.read_only)
                    .child(text(label).font(type_::ui_sm()).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| s.canvas.edit(Edit::Align(mode))),
            );
        }
        group = group.child(buttons);
    }
    group
}

#[derive(Clone, Copy)]
pub(super) enum Order {
    Front,
    Back,
    Forward,
    Backward,
}

impl Order {
    pub(super) fn shortcut(forward: bool, step: bool) -> Self {
        match (forward, step) {
            (true, false) => Self::Front,
            (false, false) => Self::Back,
            (true, true) => Self::Forward,
            (false, true) => Self::Backward,
        }
    }
    fn apply<T>(self, items: &mut [T], selected: impl Fn(&T) -> bool) {
        match self {
            Self::Front => items.sort_by_key(selected),
            Self::Back => items.sort_by_key(|i| !selected(i)),
            Self::Forward => {
                for i in (1..items.len()).rev() {
                    if selected(&items[i - 1]) && !selected(&items[i]) {
                        items.swap(i - 1, i);
                    }
                }
            }
            Self::Backward => {
                for i in 1..items.len() {
                    if selected(&items[i]) && !selected(&items[i - 1]) {
                        items.swap(i - 1, i);
                    }
                }
            }
        }
    }
}

impl DesignLayerTree {
    pub(super) fn lists_mut(&mut self) -> impl Iterator<Item = &mut Vec<String>> {
        std::iter::once(&mut self.roots).chain(self.nodes.iter_mut().filter_map(|n| match n {
            DesignLayer::Element { children, .. } => Some(children),
            _ => None,
        }))
    }

    pub(super) fn subtree(&self, root: &str) -> HashSet<String> {
        let mut found = HashSet::new();
        let mut pending = vec![root.to_owned()];
        while let Some(id) = pending.pop() {
            if found.insert(id.clone()) {
                pending.extend_from_slice(self.children(Some(&id)));
            }
        }
        found
    }

    pub(super) fn copy_branch(&self, root: &str) -> DesignLayerTree {
        let ids: HashMap<_, _> = self
            .subtree(root)
            .into_iter()
            .map(|id| (id, format!("layer-{}", uuid::Uuid::new_v4())))
            .collect();
        let new_root = ids[root].clone();
        let mut branch = DesignLayerTree {
            roots: vec![new_root],
            ..Default::default()
        };
        for node in &self.nodes {
            let Some(next) = ids.get(node.id()) else {
                continue;
            };
            let mut copy = node.clone();
            match &mut copy {
                DesignLayer::Text { id, .. } => id.clone_from(next),
                DesignLayer::Element { id, children, .. } => {
                    if let Some(attrs) = self.attributes.get(id).cloned() {
                        branch.attributes.insert(next.clone(), attrs);
                    }
                    if let Some(image) = self.images.get(id).cloned() {
                        branch.images.insert(next.clone(), image);
                    }
                    if let Some(name) = self.names.get(id).cloned() {
                        branch.names.insert(next.clone(), name);
                    }
                    if self.locked.contains(id) {
                        branch.locked.insert(next.clone());
                    }
                    if self.hidden.contains(id) {
                        branch.hidden.insert(next.clone());
                    }
                    id.clone_from(next);
                    for child in children {
                        child.clone_from(&ids[child]);
                    }
                }
            }
            branch.nodes.push(copy);
        }
        branch
    }

    pub(super) fn insert_branch(&mut self, branch: Self, after: Option<&str>) -> Option<String> {
        let new_root = branch.roots.first()?.clone();
        if let Some(root) = after {
            let siblings = self.lists_mut().find(|a| a.iter().any(|id| id == root))?;
            let index = siblings.iter().position(|id| id == root)?;
            siblings.insert(index + 1, new_root.clone());
        } else {
            self.roots.push(new_root.clone());
        }
        self.nodes.extend(branch.nodes);
        self.attributes.extend(branch.attributes);
        self.images.extend(branch.images);
        self.names.extend(branch.names);
        self.locked.extend(branch.locked);
        self.hidden.extend(branch.hidden);
        Some(new_root)
    }
}

pub(super) fn reorder_layer(tree: &mut DesignLayerTree, id: &str, order: Order) {
    if let Some(siblings) = tree.lists_mut().find(|list| list.iter().any(|i| i == id)) {
        order.apply(siblings, |i| i == id);
    }
}

pub(super) fn reorder(frames: &mut [DesignFrame], items: &[Item], order: Order) {
    order.apply(frames, |f| {
        items.iter().any(|i| i.frame == f.id && i.layer.is_none())
    });
    for frame in frames {
        let ids: HashSet<_> = items
            .iter()
            .filter(|i| i.frame == frame.id)
            .filter_map(|i| i.layer.as_ref())
            .collect();
        if ids.is_empty() {
            continue;
        }
        for list in frame.layers.lists_mut() {
            order.apply(list, |id| ids.contains(id));
        }
    }
}

pub(super) fn delete(frames: &mut Vec<DesignFrame>, items: &[Item]) {
    frames.retain(|f| !items.iter().any(|i| i.frame == f.id && i.layer.is_none()));
    for frame in frames {
        let tree = &mut frame.layers;
        let removed: HashSet<_> = items
            .iter()
            .filter(|i| i.frame == frame.id)
            .filter_map(|i| i.layer.as_deref())
            .flat_map(|id| tree.subtree(id))
            .collect();
        if removed.is_empty() {
            continue;
        }
        tree.nodes.retain(|n| !removed.contains(n.id()));
        for list in tree.lists_mut() {
            list.retain(|id| !removed.contains(id));
        }
        for id in removed {
            tree.images.remove(&id);
            tree.names.remove(&id);
            tree.attributes.remove(&id);
            tree.hidden.remove(&id);
            tree.locked.remove(&id);
        }
    }
}

pub(super) fn copy_title(title: &str) -> String {
    let prefix: String = title
        .chars()
        .scan(115_usize, |remaining, ch| {
            *remaining = remaining.checked_sub(ch.len_utf16())?;
            Some(ch)
        })
        .collect();
    format!("{prefix} copy")
}

pub(super) fn duplicate(frames: &mut Vec<DesignFrame>, items: &[Item]) -> Vec<Item> {
    let mut created = Vec::new();
    for item in items {
        let Some(frame) = frames.iter_mut().find(|f| f.id == item.frame) else {
            continue;
        };
        if let Some(id) = &item.layer {
            let branch = frame.layers.copy_branch(id);
            if let Some(new) = frame.layers.insert_branch(branch, Some(id)) {
                created.push(Item::new(&frame.id, Some(&new)));
            }
        } else {
            let mut copy = frame.clone();
            copy.id = format!("frame-{}", uuid::Uuid::new_v4());
            copy.title = copy_title(&copy.title);
            copy.x += copy.width + 80.;
            copy.revision = 0;
            created.push(Item::new(&copy.id, None));
            frames.push(copy);
        }
    }
    created
}
