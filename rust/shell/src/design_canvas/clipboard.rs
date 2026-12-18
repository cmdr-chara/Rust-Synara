use super::edits::Edit;
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Normal,
    OnTop,
    Replace,
}

pub(super) struct Contents {
    marker: String,
    work: String,
    frames: Vec<DesignFrame>,
    layers: Vec<DesignLayerTree>,
    text: String,
}

impl Contents {
    fn capture(cs: &CanvasEditorState) -> Option<(Self, Vec<Item>)> {
        let mut frames = Vec::new();
        let mut layers = Vec::new();
        let mut names = Vec::new();
        let mut copied = Vec::new();
        let whole = cs.selection.items.iter().any(|i| i.layer.is_none());
        for item in &cs.selection.items {
            let frame = cs.frame_for(item)?;
            if let Some(id) = item.layer.as_deref() {
                if whole {
                    continue;
                }
                let tree = &frame.layers;
                let mut ancestor = tree.parent(id);
                while let Some(parent) = ancestor {
                    if cs.selection.contains(&item.frame, Some(parent)) {
                        break;
                    }
                    ancestor = tree.parent(parent);
                }
                if ancestor.is_some() {
                    continue;
                }
                let DesignLayer::Element { tag, .. } = tree.nodes.iter().find(|n| n.id() == id)?
                else {
                    continue;
                };
                names.push(frame.layer_name(id, tag));
                layers.push(tree.copy_branch(id));
            } else {
                frames.push(frame.clone());
                names.push(frame.title.clone());
            }
            copied.push(item.clone());
        }
        if copied.is_empty() {
            return None;
        }
        Some((
            Self {
                marker: format!("data-synara-copy=\"{}\"", uuid::Uuid::new_v4()),
                work: cs.active_work_id.clone(),
                frames,
                layers,
                text: names.join("\n"),
            },
            copied,
        ))
    }

    pub(super) fn source(&self) -> Option<Value> {
        let mut assets = std::collections::BTreeMap::new();
        for tree in self
            .frames
            .iter()
            .map(|frame| &frame.layers)
            .chain(&self.layers)
        {
            for image in tree.images.values() {
                assets.insert(&image.asset, &image.hash);
            }
        }
        if assets.is_empty() {
            return None;
        }
        let refs: Vec<_> = assets
            .into_iter()
            .map(|(id, hash)| json!({"id":id,"sha256":hash}))
            .collect();
        Some(json!({"workId":self.work,"assets":refs}))
    }

    fn encoded(&self) -> String {
        let layers: Vec<_> = self
            .layers
            .iter()
            .map(|tree| {
                let nodes: Vec<_> = tree.nodes.iter().map(|n| tree.snapshot_node(n)).collect();
                json!({"nodes":nodes,"roots":tree.roots})
            })
            .collect();
        let frames: Vec<_> = self.frames.iter().map(DesignFrame::snapshot).collect();
        let mut tree = json!({"layers":layers,"frames":frames});
        if let Some(source) = self.source() {
            tree["source"] = source;
        }
        STANDARD.encode(tree.to_string())
    }

    fn plain(text: &str) -> Self {
        let tree = parse_layer_tree(Some(&json!({"roots":["p"],"nodes":[
            {"id":"p","type":"element","tag":"p","attributes":{"style":"margin:0;white-space:pre-wrap"},"children":["t"]},
            {"id":"t","type":"text","text":text}
        ]})));
        Self {
            marker: String::new(),
            work: String::new(),
            frames: vec![],
            layers: vec![tree],
            text: text.into(),
        }
    }

    pub(super) fn paste(
        &self,
        cs: &CanvasEditorState,
        frames: &mut Vec<DesignFrame>,
        targets: &[Item],
        mode: Mode,
    ) -> Option<Vec<Item>> {
        let mut created = Vec::new();
        let target = targets.first();
        if let Some(first) = self.frames.first() {
            let mut offset = 40.;
            for _ in 0..frames.len() {
                if !frames
                    .iter()
                    .any(|f| f.x == first.x + offset && f.y == first.y + offset)
                {
                    break;
                }
                offset += 40.;
            }
            let (dx, dy) = target
                .filter(|i| mode != Mode::Normal && i.layer.is_none())
                .and_then(|i| cs.frame_for(i))
                .map(|f| (f.x - first.x, f.y - first.y))
                .unwrap_or((offset, offset));
            for frame in &self.frames {
                let mut copy = frame.clone();
                copy.id = format!("frame-{}", uuid::Uuid::new_v4());
                copy.title = arrange::copy_title(&copy.title);
                copy.x += dx;
                copy.y += dy;
                copy.revision = 0;
                created.push(Item::new(&copy.id, None));
                frames.push(copy);
            }
            if mode == Mode::Replace && target.is_some_and(|i| i.layer.is_none()) {
                arrange::delete(frames, &targets[..1]);
            }
            return Some(created);
        }
        if target.is_none() && !cs.selection.items.is_empty() {
            return None;
        }
        let frame = if let Some(item) = target {
            frames
                .iter_mut()
                .find(|f| f.id == item.frame && !f.locked)?
        } else {
            let vp = &cs.active_page()?.viewport;
            let [w, h] = cs.stage_size;
            frames.push(parse_frame(
                &json!({"x":(w/2.-vp.x)/vp.zoom-360.,"y":(h/2.-vp.y)/vp.zoom-240.,
                "width":720,"height":480,"revision":0}),
                format!("frame-{}", uuid::Uuid::new_v4()),
            ));
            frames.last_mut()?
        };
        let layer = target.and_then(|i| i.layer.as_deref());
        let tree = &mut frame.layers;
        let mut after = layer.map(str::to_owned);
        let parent = if mode == Mode::Normal {
            after = None;
            layer.and_then(|id|{
                let container=tree.nodes.iter().any(|node|matches!(node,DesignLayer::Element{id:key,tag,..} if key==id && !matches!(tag.as_str(),"img"|"input"|"br"|"hr"|"svg")))
                    && !tree.children(Some(id)).iter().any(|child|tree.nodes.iter().any(|n|matches!(n,DesignLayer::Text{id,..} if id==child)));
                if container {Some(id)}else{tree.parent(id)}
            }).map(str::to_owned)
        } else {
            None
        };
        for branch in &self.layers {
            let copy = branch.copy_branch(branch.roots.first()?);
            let child = tree.insert_branch(copy, after.as_deref())?;
            if let Some(parent) = &parent {
                tree.roots.pop();
                let DesignLayer::Element { children, .. } =
                    tree.nodes.iter_mut().find(|n| n.id() == parent)?
                else {
                    return None;
                };
                children.push(child.clone());
            } else {
                after = Some(child.clone());
            }
            created.push(Item::new(&frame.id, Some(&child)));
        }
        if mode == Mode::Replace && layer.is_some() && !created.is_empty() {
            arrange::delete(frames, &targets[..1]);
        }
        Some(created)
    }
}

impl CanvasEditorState {
    pub(super) fn export_target(&self, item: &Item) -> Option<DesignFrame> {
        let [x, y, width, height] = self.world_rect(item)?;
        let source = self.frame_for(item)?;
        let Some(id) = item.layer.as_deref() else {
            return Some(source.clone());
        };
        if source.layers.hidden.contains(id) {
            return None;
        }
        let branch = source.layers.copy_branch(id);
        let root = branch.roots.first()?.clone();
        let mut target = DesignFrame {
            id: root.clone(),
            title: source.layer_name(id, "Layer"),
            x,
            y,
            width,
            height,
            layers: branch,
            style: "background:transparent".into(),
            revision: 0,
            hidden: false,
            locked: false,
        };
        // The layer is now the root of its own image. Preserve inherited
        // text properties while replacing offsets relative to its old parent.
        let mut ancestor = source.layers.parent(id);
        let mut inherited = String::new();
        for _ in 0..=source.layers.nodes.len() {
            let style = source.styles(ancestor);
            for declaration in style.split(';') {
                let Some((key, _)) = declaration.split_once(':') else {
                    continue;
                };
                if matches!(
                    key.trim(),
                    "color"
                        | "font-size"
                        | "font-weight"
                        | "font-family"
                        | "font-style"
                        | "letter-spacing"
                        | "line-height"
                        | "text-align"
                ) {
                    inherited = format!("{declaration};{inherited}");
                }
            }
            let Some(parent) = ancestor else { break };
            ancestor = source.layers.parent(parent);
        }
        target.style.push(';');
        target.style.push_str(&inherited);
        target.patch_styles(
            Some(&root),
            &json!({
                "position":"absolute", "left":"0px", "top":"0px",
                "width":format!("{width}px"), "height":format!("{height}px"),
            }),
        );
        Some(target)
    }

    pub(super) fn copy_png(&mut self, tx: &mut rune::Tx) -> bool {
        let frames: Vec<_> = self
            .selection
            .items
            .iter()
            .filter_map(|item| self.export_target(item))
            .collect();
        if frames.is_empty() {
            return false;
        }
        let image = raster_canvas(frames, tx.scale().max(1.) as f64, false)
            .ok()
            .and_then(|rgba| rune::ClipboardImage::from_rgba(rgba.width(), rgba.height(), &rgba));
        if let Some(image) = image {
            tx.copy_rich_then(
                rune::ClipboardContent::new("").with_image(image),
                |s: &mut ShellState, result, _| {
                    s.canvas.status_msg = if result.is_ok() {
                        "Copied PNG"
                    } else {
                        "Copy failed"
                    }
                    .into();
                },
            );
        } else {
            self.status_msg = "Could not render the selection.".into();
        }
        true
    }

    pub(super) fn copy_code(&self, flavor: &str, tx: &mut rune::Tx) -> bool {
        let Some(item) = self.selection.single() else {
            return false;
        };
        let Some(frame) = self.frame_for(item) else {
            return false;
        };
        let label = item
            .layer
            .as_deref()
            .map(|id| frame.layer_name(id, "Layer"))
            .unwrap_or_else(|| frame.title.clone());
        let title = format!("{} / {label}", self.active_work_title);
        let Some(code) = crate::design_canvas_code::canvas_node_to_react(
            &frame.snapshot(),
            item.layer.as_deref(),
            flavor,
            &title,
        ) else {
            return false;
        };
        let message = if flavor == "css" {
            "Copied React CSS"
        } else {
            "Copied Tailwind"
        };
        tx.copy_rich_then(
            rune::ClipboardContent::new(code),
            move |s: &mut ShellState, result, _| {
                s.canvas.status_msg = if result.is_ok() {
                    message
                } else {
                    "Copy failed"
                }
                .into();
            },
        );
        true
    }

    pub(super) fn clipboard_key(&mut self, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if ev.mods.alt && !ev.mods.shift && !ev.mods.ctrl && !ev.mods.logo && !ev.mods.cmd {
            match tx.key_base().map(|ch| ch.to_ascii_lowercase()) {
                Some('r') => return self.copy_code("css", tx),
                Some('t') => return self.copy_code("tailwind", tx),
                _ => {}
            }
        }
        if ev.mods.alt || self.restoring() || self.edits.busy() {
            return false;
        }
        if ev.mods.shift && ev.is_command('c') {
            return self.copy_png(tx);
        }
        if !ev.mods.shift && (ev.is_command('c') || ev.is_command('x') && !self.read_only) {
            return self.copy_selection(ev.is_command('x'), tx);
        }
        if self.read_only || !(ev.is_command('v') || ev.mods.shift && ev.is_command('r')) {
            return false;
        }
        let mode = if ev.is_command('r') {
            Mode::Replace
        } else if ev.mods.shift {
            Mode::OnTop
        } else {
            Mode::Normal
        };
        self.request_paste(mode, tx);
        true
    }

    pub(super) fn copy_selection(&self, cut: bool, tx: &mut rune::Tx) -> bool {
        let work = self.active_work_id.clone();
        let Some(page) = self.active_page().map(|p| p.id.clone()) else {
            return false;
        };
        let current = move |cs: &CanvasEditorState| {
            cs.active_work_id == work && cs.active_page().is_some_and(|p| p.id == page)
        };
        let Some((contents, items)) = Contents::capture(self) else {
            return false;
        };
        let visible = contents
            .text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        // Electron reads the comment. Rune strips comments on read, so match
        // a per-copy identifier on the visible text to our in-memory tree.
        let html = format!(
            "<meta charset=\"utf-8\"><!--synara-canvas:v1:{}--><span {}>{visible}</span>",
            contents.encoded(),
            contents.marker
        );
        let data = rune::ClipboardContent::new(contents.text.clone()).with_html(html);
        let before = cut.then(|| self.active_page().unwrap().frames.clone());
        tx.copy_rich_then(data, move |s: &mut ShellState, result, _| {
            let cs = &mut s.canvas;
            if result.is_err() {
                cs.status_msg = "Copy failed.".into();
                return;
            }
            cs.clipboard = Some(Arc::new(contents));
            if cut
                && current(cs)
                && cs
                    .active_page()
                    .is_some_and(|p| Some(&p.frames) == before.as_ref())
            {
                cs.edit_items(items, Edit::Delete);
            }
        });
        true
    }

    pub(super) fn request_paste(&self, mode: Mode, tx: &mut rune::Tx) {
        let work = self.active_work_id.clone();
        let Some(page) = self.active_page().map(|p| p.id.clone()) else {
            return;
        };
        tx.read_clipboard(move |s: &mut ShellState, data, _| {
            let cs = &mut s.canvas;
            if cs.active_work_id != work
                || cs.active_page().is_none_or(|p| p.id != page)
                || cs.read_only
            {
                return;
            }
            // Only use structured trees we produced. External markup is never rendered directly.
            let cached = cs.clipboard.as_ref().filter(|c| {
                data.text() == c.text && data.html().is_some_and(|html| html.contains(&c.marker))
            });
            if let Some(contents) = cached {
                cs.edit(Edit::Paste(contents.clone(), mode));
            } else if data.image().is_some() {
                cs.place_image(None, None);
            } else if !data.text().is_empty() && data.text().len() <= 192 * 1024 {
                cs.edit(Edit::Paste(Arc::new(Contents::plain(data.text())), mode));
            }
        });
    }
}

#[test]
fn selected_layer_export_keeps_dimensions_color_and_transparent_corners() {
    let mut cs = CanvasEditorState::default();
    cs.pages[0].frames = vec![parse_frame(
        &json!({
            "x": -120, "y": 75, "width": 240, "height": 120,
            "style": "background:#ff0000",
            "layers": {
                "roots": ["box"],
                "nodes": [
                    {"id":"box","type":"element","tag":"div","attributes":{
                        "style":"position:absolute;left:36px;top:22px;width:64px;height:40px;border-radius:10px;background:#0077ff"
                    }}
                ]
            }
        }),
        "art".into(),
    )];
    let target = cs.export_target(&Item::new("art", Some("box"))).unwrap();
    assert_eq!((target.x, target.y), (-84., 97.));
    for scale in [1., 2.] {
        let img = raster_canvas(vec![target.clone()], scale, false).unwrap();
        assert_eq!(img.dimensions(), (64 * scale as u32, 40 * scale as u32));
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(32, 20).0, [0, 119, 255, 255]);
    }
}

#[test]
fn paste_keeps_group_offsets_and_can_move_an_entire_branch_between_frames() {
    let mut cs = CanvasEditorState::default();
    cs.select_siblings(false);
    let (clip, _) = Contents::capture(&cs).unwrap();
    let first = cs.pages[0].frames[0].clone();
    let second = cs.pages[0].frames[1].clone();
    for n in 1..=2 {
        cs.edit(Edit::Paste(
            Arc::new(Contents::capture(&cs).unwrap().0),
            Mode::Normal,
        ));
        assert_eq!(cs.pages[0].frames[2 * n].x, first.x + 40. * n as f64);
        assert_eq!(cs.pages[0].frames[2 * n + 1].y, second.y + 40. * n as f64);
    }
    assert_eq!(clip.frames.len(), 2);
    cs.selection
        .set(Some(Item::new(&first.id, Some("l-cta-row"))));
    let (branch, _) = Contents::capture(&cs).unwrap();
    cs.edit(Edit::Delete);
    cs.selection.set(Some(Item::new(&second.id, None)));
    cs.edit(Edit::Paste(Arc::new(branch), Mode::Normal));
    let pasted = cs.selection.layer().unwrap();
    assert_ne!(pasted, "l-cta-row");
    assert_eq!(
        cs.pages[0].frames[1].layers.subtree(pasted).len(),
        first.layers.subtree("l-cta-row").len()
    );
    cs.replay(false);
    cs.replay(false);
    assert_eq!(cs.pages[0].frames[..2], [first, second]);
}
