//! Synara Design — native Paper-style infinite design canvas for Rune.
//!
//! Mirrors upstream `packages/contracts/src/designCanvas.ts`,
//! `packages/contracts/src/canvasLibrary.ts`, and `apps/web/src/components/canvas/*`:
//! - Infinite pan/zoom camera (`DesignViewport` clamped to `[0.05, 8.0]`)
//! - Frames (`DesignFrame`) with nested HTML/CSS-style layer trees (`DesignLayer`)
//! - Multi-page works (`CanvasPage`, `CanvasWork`), pinned comments, and live inspector
//! - Non-blocking WS-RPC sync (`canvas.list`, `canvas.get`, `canvas.create`, `canvas.layout`)

mod blend;
mod drawing;
pub mod chrome;
mod icons;
mod inspector;
mod preview;
mod selection;
mod navigation;
mod edits;
mod arrange;
mod layers;
mod comments;
mod clipboard;
mod context;
pub(crate) mod export;
mod pages;
mod typography;
mod movement;
pub use movement::apply_frame_drag;
mod effects;
mod color_filters;
mod flex;
mod history;
pub(crate) mod images;
use selection::Item;
use crate::state::ShellState;
use crate::type_scale::type_;
use rune::{Color, El, col, el, row, text};
use rune_kit::Kit;
use serde_json::Value;

pub const DESIGN_CANVAS_MIN_ZOOM: f64 = 0.05;
pub const DESIGN_CANVAS_MAX_ZOOM: f64 = 8.0;

#[derive(Clone, Debug, PartialEq)]
pub struct DesignViewport {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

impl Default for DesignViewport {
    fn default() -> Self {
        Self { x: 48.0, y: 48.0, zoom: 0.75 }
    }
}

#[derive(Clone, Debug, Hash, PartialEq)]
pub enum DesignLayer {
    Element {
        id: String,
        tag: String,
        style: String,
        children: Vec<String>,
    },
    Text {
        id: String,
        text: String,
    },
}

impl DesignLayer {
    pub fn id(&self) -> &str {
        match self {
            Self::Element { id, .. } | Self::Text { id, .. } => id,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesignLayerTree {
    attributes: std::collections::HashMap<String, serde_json::Map<String, Value>>,
    pub roots: Vec<String>,
    pub nodes: Vec<DesignLayer>,
    names: std::collections::HashMap<String, String>,
    images: std::collections::HashMap<String, images::LayerImage>,
    hidden: std::collections::HashSet<String>,
    locked: std::collections::HashSet<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DesignFrame {
    pub id: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub revision: i64,
    pub style: String,
    pub layers: DesignLayerTree,
    pub hidden: bool,
    pub locked: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasComment {
    pub layer_id: Option<String>,
    pub replies: Vec<(String,String)>,
    pub id: String,
    pub frame_id: String,
    pub author: String,
    pub text: String,
    pub resolved: bool,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasPage {
    exports: export::Settings,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub id: String,
    pub title: String,
    pub viewport: DesignViewport,
    pub frames: Vec<DesignFrame>,
    pub comments: Vec<CanvasComment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasWorkSummary {
    pub id: String,
    pub project_id: Option<String>,
    pub archived: bool,
    pub title: String,
    pub page_count: usize,
    pub frame_count: usize,
    pub folder_id: Option<String>,
    pub updated_at: String,
    pub preview: Option<DesignFrame>,
}

#[derive(Clone)]
pub struct CanvasEditorState {
    drawing: Option<drawing::Drawing>,
    pub menu: Option<chrome::Menu>,
    cover: Option<String>,
    pub project_id: Option<String>,
    pub chat_id: Option<String>,
    pub chat_ids: Vec<String>,
    dismissed: std::collections::HashMap<Option<String>, (String, Vec<Item>)>,
    stage_origin: [f32; 2],
    pub prompt: rune::TextEdit,
    pub attachments: Vec<String>,
    pub sending: bool,
    inspector: inspector::Editor,
    export_edit: Option<export::Draft>,
    export_format: String,
    pub(crate) exporting: bool,
    history: history::History,
    edits: edits::Edits,
    stage_size: [f64; 2],
    last_dock_inspector: Option<bool>,
    pub unlocked_local: bool,
    pub read_only: bool,
    pub active_work_id: String,
    pub active_work_title: String,
    pub pages: Vec<CanvasPage>,
    pub active_page_idx: usize,
    selection: selection::Selection,
    pub left_tab: String,
    ui_hidden: bool,
    pub(crate) dock_inspector: bool,
    collapsed: std::collections::HashSet<Item>,
    comment: comments::Composer,
    clipboard: Option<std::sync::Arc<clipboard::Contents>>,
    page_menu: pages::PageMenu,
    space_held: bool,
    pub tool: String,
    pub status_msg: String,
    pub next_id: u64,
    viewport_due: Option<f64>,
    pub drag_pan_origin: Option<(f64, f64)>,
    pub(crate) drag_frame_origin: Option<movement::FrameDrag>,
}

impl Default for CanvasEditorState {
    fn default() -> Self {
        Self::starter_workspace()
    }
}

impl CanvasEditorState {
    /// Starter Paper-style design workspace so users can test frames, nested
    /// layers, zoom/pan, inspector edits, pages, and comments immediately.
    pub fn starter_workspace() -> Self {
        let hero_layers = DesignLayerTree {
            roots: vec!["l-badge".into(), "l-title".into(), "l-sub".into(), "l-cta-row".into()],
            nodes: vec![
                DesignLayer::Element {
                    id: "l-badge".into(),
                    tag: "div".into(),
                    style: "background:#261a14; color:#f2612d; border-radius:999px; padding:4px 10px; font-size:11px; font-weight:600;".into(),
                    children: vec!["l-badge-t".into()],
                },
                DesignLayer::Text { id: "l-badge-t".into(), text: "SYNARA ALTO · PRO".into() },
                DesignLayer::Element {
                    id: "l-title".into(),
                    tag: "h1".into(),
                    style: "color:#fcfcfc; font-size:24px; font-weight:600;".into(),
                    children: vec!["l-title-t".into()],
                },
                DesignLayer::Text { id: "l-title-t".into(), text: "Design beside your agents".into() },
                DesignLayer::Element {
                    id: "l-sub".into(),
                    tag: "p".into(),
                    style: "color:#8a8a8a; font-size:13px;".into(),
                    children: vec!["l-sub-t".into()],
                },
                DesignLayer::Text {
                    id: "l-sub-t".into(),
                    text: "Infinite frames, live CSS layers, and instant code handoff.".into(),
                },
                DesignLayer::Element {
                    id: "l-cta-row".into(),
                    tag: "div".into(),
                    style: "display:flex; flex-direction:row; gap:8px; padding:6px 0px;".into(),
                    children: vec!["l-btn-pri".into(), "l-btn-sec".into()],
                },
                DesignLayer::Element {
                    id: "l-btn-pri".into(),
                    tag: "button".into(),
                    style: "background:#f5f5f5; color:#111111; border-radius:8px; padding:7px 14px; font-size:12px; font-weight:600;".into(),
                    children: vec!["l-btn-pri-t".into()],
                },
                DesignLayer::Text { id: "l-btn-pri-t".into(), text: "Get started".into() },
                DesignLayer::Element {
                    id: "l-btn-sec".into(),
                    tag: "button".into(),
                    style: "background:#1f1f1f; color:#e5e5e5; border-radius:8px; padding:7px 14px; font-size:12px;".into(),
                    children: vec!["l-btn-sec-t".into()],
                },
                DesignLayer::Text { id: "l-btn-sec-t".into(), text: "Inspect tokens".into() },
            ],
            ..Default::default()
        };

        let card_layers = DesignLayerTree {
            roots: vec!["c-hdr".into(), "c-metric".into(), "c-bar".into()],
            nodes: vec![
                DesignLayer::Element {
                    id: "c-hdr".into(),
                    tag: "div".into(),
                    style: "color:#8a8a8a; font-size:11px; font-weight:500;".into(),
                    children: vec!["c-hdr-t".into()],
                },
                DesignLayer::Text { id: "c-hdr-t".into(), text: "Mobile · 320×220".into() },
                DesignLayer::Element {
                    id: "c-metric".into(),
                    tag: "div".into(),
                    style: "color:#fcfcfc; font-size:28px; font-weight:600;".into(),
                    children: vec!["c-metric-t".into()],
                },
                DesignLayer::Text { id: "c-metric-t".into(), text: "166 ns".into() },
                DesignLayer::Element {
                    id: "c-bar".into(),
                    tag: "div".into(),
                    style: "background:#f2612d; border-radius:6px; padding:6px 10px; color:#111111; font-size:11px; font-weight:600;".into(),
                    children: vec!["c-bar-t".into()],
                },
                DesignLayer::Text { id: "c-bar-t".into(), text: "Native Rune renderer".into() },
            ],
            ..Default::default()
        };

        let page1 = CanvasPage {
            exports: Default::default(),
            icon: None,
            color: None,
            id: "page-1".into(),
            title: "Landing Hero".into(),
            viewport: DesignViewport { x: 40.0, y: 44.0, zoom: 0.85 },
            frames: vec![
                DesignFrame {
                    id: "frame-hero".into(),
                    title: "Desktop Hero".into(),
                    x: 0.0,
                    y: 0.0,
                    width: 440.0,
                    height: 260.0,
                    revision: 1,
                    style: "background:#161616; border-radius:14px; padding:24px; gap:10px;".into(),
                    layers: hero_layers,
                    hidden: false,
                    locked: false,
                },
                DesignFrame {
                    id: "frame-card".into(),
                    title: "Metric Card".into(),
                    x: 480.0,
                    y: 20.0,
                    width: 260.0,
                    height: 200.0,
                    revision: 1,
                    style: "background:#181818; border-radius:14px; padding:20px; gap:10px;".into(),
                    layers: card_layers,
                    hidden: false,
                    locked: false,
                },
            ],
            comments: vec![CanvasComment {
                id: "cmt-1".into(),
                layer_id: None,
                replies: Vec::new(),
                frame_id: "frame-hero".into(),
                author: "Agent".into(),
                text: "CTA contrast ratio verified against #161616 surface.".into(),
                resolved: false,
                x: 24.0,
                y: 24.0,
            }],
        };

        let mut editor = Self {
            drawing: None,
            menu: None,
            project_id: None,
            cover: None,
            chat_id: None,
            chat_ids: Vec::new(),
            dismissed: Default::default(),
            stage_origin: [0.0; 2],
            prompt: Default::default(),
            attachments: Vec::new(),
            sending: false,
            inspector: Default::default(),
            export_edit: None,
            export_format: "png".into(),
            exporting: false,
            history: Default::default(),
            edits: Default::default(),
            stage_size: [0.0; 2],
            last_dock_inspector: None,
            unlocked_local: false,
            read_only: false,
            active_work_id: "work-local".into(),
            active_work_title: "Synara Design Workspace".into(),
            pages: vec![page1],
            active_page_idx: 0,
            selection: Default::default(),
            left_tab: "layers".into(),
            ui_hidden: false,
            dock_inspector: false,
            collapsed: Default::default(),
            comment: Default::default(),
            clipboard: None,
            page_menu: Default::default(),
            space_held: false,
            tool: "select".into(),
            status_msg: String::new(),
            next_id: 10,
            viewport_due: None,
            drag_pan_origin: None,
            drag_frame_origin: None,
        };
        editor.selection.set(Some(Item::new("frame-hero", None)));
        editor.init_preview();
        editor
    }

    pub fn active_page(&self) -> Option<&CanvasPage> {
        self.pages.get(self.active_page_idx)
    }

    pub fn active_page_mut(&mut self) -> Option<&mut CanvasPage> {
        self.pages.get_mut(self.active_page_idx)
    }

    pub fn load_document(&mut self, work: &Value) -> bool {
        self.load_edit(work, &[])
    }

    pub(crate) fn load_edit(&mut self, work: &Value, edited: &[&str]) -> bool {
        let Some(id) = work.pointer("/work/id").and_then(Value::as_str) else { return false };
        let Some((title, mut pages)) = parse_canvas_work(work) else { return false };
        if pages.is_empty() {
            return false;
        }
        let same_work = self.active_work_id == id;
        images::bind(&work["work"], &self.pages, &mut pages);
        // A delayed camera acknowledgement can arrive between press and release.
        // Invalidate the preview only if its source frames changed.
        if self.drag_frame_origin.is_some() {
            let unchanged = same_work && self.active_page().is_some_and(|current| {
                pages.iter().any(|page| page.id == current.id && page.frames == current.frames)
            });
            if !unchanged || !edited.is_empty() {
                self.drag_frame_origin = None;
            }
        }
        self.history.sync(&work["work"], edited);
        self.inspector.resize = None;
        if !same_work {
            self.page_menu = Default::default();
            self.edits = Default::default();
            self.ui_hidden = false;
            self.left_tab = "chat".into();
            self.menu = None;
            self.chat_id = None;
            self.dismissed.clear();
            self.prompt = Default::default();
            self.attachments.clear();
            self.sending = false;
            self.stage_size = [0.0; 2];
            self.last_dock_inspector = None;
            self.inspector = Default::default();
            self.export_edit = None;
        }
        self.project_id = work["work"]["projectId"].as_str().map(str::to_owned);
        self.cover = work["work"]["coverFrameId"].as_str().map(str::to_owned);
        self.chat_ids = crate::commands::canvas_chat::linked_threads(&work["work"]);
        let current = self.active_page().filter(|_| same_work);
        let page_idx = current.and_then(|p| pages.iter().position(|page| page.id == p.id));
        self.read_only = work["work"]["readOnly"] == true || work["work"]["archived"] == true;
        if page_idx.is_none() || self.read_only {
            self.collapsed.clear();
            self.comment = Default::default();
            self.space_held = false;
            self.drag_frame_origin = None;
            self.set_tool("select");
            self.viewport_due = None;
            self.drag_pan_origin = None;
        } else if self.viewport_due.is_some() || self.drag_pan_origin.is_some()
            || self.drawing.is_some() || self.drag_frame_origin.is_some()
        {
            // A live edit arriving during a gesture must not reset the local camera.
            if let (Some(idx), Some(current)) = (page_idx, self.active_page()) {
                pages[idx].viewport = current.viewport.clone();
            }
        }
        self.active_page_idx = page_idx.unwrap_or(0);
        let page = &pages[self.active_page_idx];
        self.selection.sync(&page.frames, page_idx.is_none());
        self.active_work_id = id.to_owned();
        self.active_work_title = title;
        self.page_menu.dividers = work["work"]["pageDividers"].as_array().cloned().unwrap_or_default();
        self.pages = pages;
        self.place_camera();
        true
    }

    pub fn handle_key(&mut self, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if self.menu.is_some() || tx.text_focused() {return false;}
        if self.clipboard_key(ev,tx) {return true;}
        if !self.selection.items.is_empty() && !self.ui_hidden && !ev.mods.shift && !ev.mods.alt
            && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.logo
        {
            match ev.key {
                rune::Key::End => { tx.scroll_to_bottom_instant("dc-inspector"); return true; }
                rune::Key::Home => { tx.scroll_to("dc-inspector", 0., 0.); return true; }
                _ => {}
            }
        }
        if ev.is_command('r') && !ev.mods.shift && !ev.mods.alt && !self.read_only {
            return self.rename_selected(tx);
        }
        let key = tx.key_base().or_else(|| match &ev.key {
            rune::Key::Text(s) => s.chars().next(),
            rune::Key::Command(ch) => Some(*ch),
            _ => None,
        }).map(|ch| ch.to_ascii_lowercase());
        if !self.read_only && !ev.mods.shift && !ev.mods.alt && !ev.mods.cmd
            && (ev.key == rune::Key::Enter || key == Some('t'))
            && self.edit_selected_text(tx)
        {
            return true;
        }
        self.canvas_key(ev, key)
    }

    fn canvas_key(&mut self, ev: &rune::KeyEvent, key: Option<char>) -> bool {
        if ev.key != rune::Key::Escape && (self.inspector.resize.is_some() || self.drawing.is_some()
            || self.drag_frame_origin.is_some() || self.selection.marquee.is_some()) {
            return false;
        }
        if self.navigation_key(ev, key) {
            return true;
        }
        if self.edit_key(ev, key) { return true; }
        // Rune sends Command for the platform accelerator, Text for raw Ctrl on macOS.
        let shortcut = |ch: char| {
            ev.is_command(ch) || (ev.mods.ctrl && matches!(&ev.key,
                rune::Key::Text(key) if key.eq_ignore_ascii_case(&ch.to_string())))
        };
        if !ev.mods.alt && shortcut('a') {
            self.select_siblings(ev.mods.shift);
            return true;
        }
        if !ev.mods.alt && !self.read_only {
            if !ev.mods.shift && shortcut('v') {
                self.place_image(None, None);
                return true;
            }
            if shortcut('z') || shortcut('y') {
                self.replay(ev.mods.shift || shortcut('y'));
                return true;
            }
        }
        if ev.mods.logo || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift {
            return false;
        }
        let tool = match key {
            Some('f' | 'a') if !self.read_only => "frame",
            Some('r') if !self.read_only => "rectangle",
            Some('t') if !self.read_only => "text",
            Some('h') => "hand",
            Some('v') => "select",
            _ => return false,
        };
        self.set_tool(tool);
        true
    }

    fn layout_stage(&mut self, size: [f64; 2], dock_inspector: Option<bool>) {
        // Preserve the camera centre only across inspector visibility changes.
        let previous = self.last_dock_inspector.zip(dock_inspector);
        let delta = size[0] - self.stage_size[0];
        self.stage_size = size;
        self.last_dock_inspector = dock_inspector;
        if previous.is_some_and(|(old, new)| old != new) && delta != 0. {
            if let Some(page) = self.active_page_mut() {
                page.viewport.x += delta / 2.;
            }
            self.persist_viewport();
        } else {
            self.place_camera();
        }
    }

    // Leave the empty-page placement local. A first saved frame replaces it
    // with a fitted camera unless a user gesture already set a viewport.
    fn place_camera(&mut self) {
        let [w, h] = self.stage_size;
        if w < 40.0 || h < 40.0 || self.active_work_id == "work-local" {
            return;
        }
        let Some(page) = self.active_page_mut() else { return };
        let vp = &page.viewport;
        if (vp.x, vp.y, vp.zoom) != (0.0, 0.0, 1.0) {
            return;
        }
        let fitted = fit_frames(&page.frames, w, h, 80.0, 2.0);
        if fitted == page.viewport {
            return;
        }
        page.viewport = fitted;
        if !page.frames.is_empty() {
            self.persist_viewport();
        }
    }

    pub fn select_page(&mut self, idx: usize) {
        self.collapsed.clear();
        self.comment = Default::default();
        self.space_held = false;
        self.drag_frame_origin = None;
        self.flush_viewport();
        self.set_tool("select");
        self.active_page_idx = idx;
        self.inspector = Default::default();
        self.export_edit = None;
        self.place_camera();
        self.selection.sync(&self.pages[idx].frames, true);
    }

    pub fn add_page(&mut self) {
        if self.read_only || self.pages.len()>=32 {
            return;
        }
        self.flush_viewport();
        self.next_id += 1;
        let idx = self.pages.len();
        if self.active_work_id != "work-local" {
            let payload = serde_json::json!({
                "workId": self.active_work_id,
                "operations": [{"type": "add", "title": format!("Page {}", idx + 1)}],
            });
            crate::commands::send(crate::commands::ShellCommand::CanvasChangePages(payload));
            return;
        }
        self.pages.push(CanvasPage {
            exports: Default::default(),
            icon: None,
            color: None,
            id: format!("page-{}", self.next_id),
            title: format!("Page {}", idx + 1),
            viewport: DesignViewport::default(),
            frames: Vec::new(),
            comments: Vec::new(),
        });
        self.select_page(idx);
        self.init_preview();
        self.selection = Default::default();
    }
}

/// Camera zoom around an anchor point (ported 1:1 from `lib/designCanvas.ts`).
pub fn zoom_design_canvas(
    vp: &DesignViewport,
    anchor_x: f64,
    anchor_y: f64,
    next_zoom: f64,
) -> DesignViewport {
    let clamped = if next_zoom.is_finite() {
        next_zoom.clamp(DESIGN_CANVAS_MIN_ZOOM, DESIGN_CANVAS_MAX_ZOOM)
    } else {
        vp.zoom
    };
    let safe_prev = if vp.zoom > 0.0 && vp.zoom.is_finite() { vp.zoom } else { 1.0 };
    let world_x = (anchor_x - vp.x) / safe_prev;
    let world_y = (anchor_y - vp.y) / safe_prev;
    DesignViewport {
        x: anchor_x - world_x * clamped,
        y: anchor_y - world_y * clamped,
        zoom: clamped,
    }
}

/// Fit all visible frames into the viewport (ported 1:1 from `lib/designCanvas.ts`).
pub fn fit_design_canvas(frames: &[DesignFrame], view_w: f64, view_h: f64, pad: f64) -> DesignViewport {
    fit_frames(frames, view_w, view_h, pad, 1.5)
}

fn fit_frames(frames: &[DesignFrame], view_w: f64, view_h: f64, pad: f64, max_zoom: f64) -> DesignViewport {
    let visible = frames.iter().filter(|f| !f.hidden).map(|frame| frame.geometry(None));
    fit_rects(visible, view_w, view_h, pad, max_zoom)
}

fn fit_rects(rects: impl Iterator<Item = [f64; 4]>, view_w: f64, view_h: f64, pad: f64, max_zoom: f64) -> DesignViewport {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for [x,y,w,h] in rects {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }
    if !min_x.is_finite() || view_w <= 0.0 || view_h <= 0.0 {
        return DesignViewport {x:view_w / 2.0, y:view_h / 2.0, zoom:1.0};
    }
    let bw = (max_x - min_x).max(1.0);
    let bh = (max_y - min_y).max(1.0);
    let avail_w = (view_w - pad * 2.0).max(32.0);
    let avail_h = (view_h - pad * 2.0).max(32.0);
    let zoom = (avail_w / bw).min(avail_h / bh).clamp(DESIGN_CANVAS_MIN_ZOOM, max_zoom);
    DesignViewport {
        x: (view_w - bw * zoom) * 0.5 - min_x * zoom,
        y: (view_h - bh * zoom) * 0.5 - min_y * zoom,
        zoom,
    }
}

/// Parse `canvas.list` JSON response into `Vec<CanvasWorkSummary>`.
pub fn parse_canvas_list(v: &Value) -> Vec<CanvasWorkSummary> {
    let arr = v
        .get("works")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    arr.iter()
        .filter_map(|w| {
            let id = w.get("id")?.as_str()?.to_string();
            let title = w.get("title").and_then(Value::as_str).unwrap_or("Untitled").to_string();
            let page_count = w.get("pageCount").and_then(Value::as_u64).unwrap_or(1) as usize;
            let frame_count = w.get("frameCount").and_then(Value::as_u64).unwrap_or(0) as usize;
            let folder_id = w["folderId"].as_str().map(str::to_owned);
            let updated_at = w["updatedAt"].as_str().unwrap_or_default().to_owned();
            let preview = w.get("preview").filter(|v| v.is_object())
                .map(|v| parse_frame(v, format!("preview-{id}")));
            let project_id = w["projectId"].as_str().map(str::to_owned);
            let archived = w["archived"] == true;
            Some(CanvasWorkSummary { id, title, page_count, frame_count, folder_id, updated_at, preview, project_id, archived })
        })
        .collect()
}

/// Parse a `canvas.get` work JSON response into `(title, Vec<CanvasPage>)`.
pub fn parse_canvas_work(v: &Value) -> Option<(String, Vec<CanvasPage>)> {
    let work = v.get("work").unwrap_or(v);
    let title = work.get("title").and_then(Value::as_str).unwrap_or("Untitled").to_string();
    let pages_arr = work.get("pages").and_then(Value::as_array)?;
    let mut pages = Vec::with_capacity(pages_arr.len());
    for p in pages_arr {
        let pid = p.get("id").and_then(Value::as_str).unwrap_or("page").to_string();
        let ptitle = p.get("title").and_then(Value::as_str).unwrap_or("Page").to_string();
        let vp_v = p.get("viewport").or_else(|| p.get("camera"));
        let viewport = DesignViewport {
            x: vp_v.and_then(|x| x.get("x")).and_then(Value::as_f64).unwrap_or(0.0),
            y: vp_v.and_then(|x| x.get("y")).and_then(Value::as_f64).unwrap_or(0.0),
            zoom: vp_v
                .and_then(|x| x.get("zoom"))
                .and_then(Value::as_f64)
                .unwrap_or(1.0)
                .clamp(DESIGN_CANVAS_MIN_ZOOM, DESIGN_CANVAS_MAX_ZOOM),
        };
        let frames = p
            .get("frames")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| {
                        let id = f.get("id")?.as_str()?.to_string();
                        Some(parse_frame(f, id))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let comments = p.get("commentThreads").or_else(||p.get("comments"))
            .and_then(Value::as_array).into_iter().flatten().filter_map(comments::parse).collect();
        let icon = p["icon"].as_str().map(str::to_owned);
        let color = p["color"].as_str().map(str::to_owned);
        let exports = export::parse_settings(&p["exportSettings"]);
        pages.push(CanvasPage { id: pid, title: ptitle, viewport, frames, comments, icon, color, exports });
    }
    Some((title, pages))
}

fn parse_frame(f: &Value, id: String) -> DesignFrame {
    let title = f.get("title").and_then(Value::as_str).unwrap_or("Frame").to_string();
    let x = f.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = f.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let width = f.get("width").and_then(Value::as_f64).unwrap_or(320.0);
    let height = f.get("height").and_then(Value::as_f64).unwrap_or(200.0);
    let revision = f.get("revision").and_then(Value::as_i64).unwrap_or(1);
    let style = f.get("style").and_then(Value::as_str).unwrap_or("").to_string();
    let hidden = f.get("hidden").and_then(Value::as_bool).unwrap_or(false);
    let locked = f.get("locked").and_then(Value::as_bool).unwrap_or(false);
    let layers = parse_layer_tree(f.get("layers"));
    DesignFrame { id, title, x, y, width, height, revision, style, layers, hidden, locked }
}

fn parse_layer_tree(v: Option<&Value>) -> DesignLayerTree {
    let Some(v) = v else { return DesignLayerTree::default() };
    let mut attributes = std::collections::HashMap::new();
    let mut names = std::collections::HashMap::new();
    let mut images = std::collections::HashMap::new();
    let mut hidden = std::collections::HashSet::new();
    let mut locked = std::collections::HashSet::new();
    let roots = v
        .get("roots")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let nodes = v
        .get("nodes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|n| {
                    let id = n.get("id")?.as_str()?.to_string();
                    match n.get("type")?.as_str()? {
                        "text" => Some(DesignLayer::Text {
                            id,
                            text: n.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                        }),
                        "element" => {
                            if let Some(attrs) = n["attributes"].as_object() {
                                let mut extra = attrs.clone();
                                for field in ["style", "data-name", "data-hidden", "data-locked"] {
                                    extra.remove(field);
                                }
                                if !extra.is_empty() { attributes.insert(id.clone(),extra); }
                            }
                            if n["attributes"]["data-hidden"] == "true" {
                                hidden.insert(id.clone());
                            }
                            if n["attributes"]["data-locked"] == "true" {
                                locked.insert(id.clone());
                            }
                            if let Some(name) = n["attributes"]["data-name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                names.insert(id.clone(), name.to_owned());
                            }
                            let tag = n.get("tag").and_then(Value::as_str).unwrap_or("div").to_string();
                            if tag == "img" {
                                if let Some(asset) = n["attributes"]["src"].as_str().and_then(|src| src.strip_prefix("synara-asset:")) {
                                    images.insert(id.clone(), images::LayerImage::new(asset));
                                }
                            }
                            let style = n
                                .get("attributes")
                                .and_then(|a| a.get("style"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let children = n
                                .get("children")
                                .and_then(Value::as_array)
                                .map(|c| c.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                                .unwrap_or_default();
                            Some(DesignLayer::Element { id, tag, style, children })
                        }
                        _ => None,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    DesignLayerTree { roots, nodes, names, images, hidden, locked, attributes }
}

/// Lightweight inline CSS parser for frame & layer rendering.
#[derive(Default)]
struct InlineStyle {
    clip: bool,
    fill_width: bool,
    fill_height: bool,
    grow: bool,
    typography: typography::Style,
    border_width: Option<f32>,
    border_color: Option<Color>,
    shadows: Vec<rune::Shadow>,
    blur: f32,
    filters: Vec<color_filters::Filter>,
    blend: tiny_skia::BlendMode,
    opacity: Option<f32>,
    absolute: bool,
    left: Option<f32>,
    top: Option<f32>,
    width: Option<f32>,
    height: Option<f32>,
    bg: Option<Color>,
    fg: Option<Color>,
    radius: Option<f32>,
    px: Option<f32>,
    py: Option<f32>,
    gap: Option<f32>,
    row_dir: bool,
    flex: bool,
    wrap: bool,
    justify: String,
    align: String,
    font_size: Option<f32>,
    font_weight: Option<f32>,
}

fn parse_px(raw: &str) -> Option<f32> {
    raw.trim().trim_end_matches("px").parse::<f32>().ok().filter(|v| v.is_finite())
}

impl InlineStyle {
    fn effects(&self, mut element: El, zoom: f32) -> El {
        if let Some(width) = self.border_width {
            let border = self.border_color.unwrap_or(Color::BLACK);
            element = element.border(width.max(0.0) * zoom, color_filters::color(border, &self.filters));
        }
        for shadow in &self.shadows {
            element = element.box_shadow(rune::Shadow {
                x: shadow.x * zoom,
                y: shadow.y * zoom,
                blur: shadow.blur * zoom,
                spread: shadow.spread * zoom,
                color: color_filters::color(shadow.color, &self.filters),
                ..*shadow
            });
        }
        element.blur(self.blur * zoom)
    }
}

fn parse_inline_style(css: &str) -> InlineStyle {
    let mut out = InlineStyle::default();
    let mut direction = None;
    for decl in css.split(';') {
        let Some((k, v)) = decl.split_once(':') else { continue };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
            "border-width" => out.border_width = parse_px(val),
            "border-color" if val.starts_with('#') => out.border_color = Some(crate::theme::c(val)),
            "border" => {
                let mut parts = val.split_whitespace();
                out.border_width = parts.next().and_then(parse_px);
                out.border_color = parts.find(|p| p.starts_with('#')).map(crate::theme::c);
            }
            "box-shadow" => out.shadows = effects::shadows(val),
            "filter" => effects::filters(val, &mut out),
            "mix-blend-mode" => out.blend = blend::mode(val),
            "opacity" => out.opacity = parse_px(val).map(|v| v.clamp(0.0, 1.0)),
            "position" => out.absolute = matches!(val, "absolute" | "fixed"),
            "left" => out.left = parse_px(val),
            "top" => out.top = parse_px(val),
            "width" => {
                out.fill_width = val == "100%";
                out.width = parse_px(val);
            }
            "height" => {
                out.fill_height = val == "100%";
                out.height = parse_px(val);
            }
            "flex" | "flex-grow" => out.grow = val.split_whitespace().next() == Some("1"),
            "overflow" | "overflow-x" | "overflow-y" => out.clip = val != "visible",
            "background" | "background-color" if val == "transparent" => out.bg = Some(Color::TRANSPARENT),
            "background" | "background-color" if val.starts_with('#') => {
                out.bg = Some(crate::theme::c(val));
            }
            "color" if val.starts_with('#') => {
                out.fg = Some(crate::theme::c(val));
            }
            "border-radius" => {
                out.radius = parse_px(val);
            }
            "gap" => {
                out.gap = parse_px(val);
            }
            "display" => out.flex = matches!(val, "flex" | "inline-flex"),
            "flex-direction" => direction = Some(val.eq_ignore_ascii_case("row")),
            "flex-wrap" => out.wrap = val == "wrap",
            "justify-content" => out.justify = val.into(),
            "align-items" => out.align = val.into(),
            "font-size" => {
                out.font_size = parse_px(val);
            }
            "font-weight" => {
                out.font_weight = match val {
                    "bold" => Some(700.),
                    "normal" => Some(400.),
                    _ => parse_px(val),
                };
            }
            "padding" => {
                let parts: Vec<f32> = val.split_whitespace().filter_map(parse_px).collect();
                match parts.as_slice() {
                    [a] => {
                        out.py = Some(*a);
                        out.px = Some(*a);
                    }
                    [a, b] => {
                        out.py = Some(*a);
                        out.px = Some(*b);
                    }
                    _ => {}
                }
            }
            _ => out.typography.parse(&key,val),
        }
    }
    out.row_dir = direction.unwrap_or(out.flex);
    out
}

fn render_layer_node(
    frame: &DesignFrame,
    id: &str,
    zoom: f32,
    inherited_fg: Color,
    inherited_text: typography::Style,
    inherited_filters: &[color_filters::Filter],
    depth: usize,
    measure: bool,
    pass: Option<&blend::Pass>,
) -> Option<El> {
    if depth > 24 || frame.layers.hidden.contains(id) {
        return None;
    }
    let node = frame.layers.nodes.iter().find(|n| n.id() == id)?;
    let paint = pass.is_none_or(|pass| pass.contains(id));
    match node {
        DesignLayer::Text { id, text: body } => Some(
            el().key(format!("dl-txt-{id}"))
                .opacity(if paint { 1.0 } else { 0.0 })
                .child(inherited_text.render(body,zoom,color_filters::color(inherited_fg, inherited_filters))),
        ),
        DesignLayer::Element { id, style, children, .. } => {
            let mut st = parse_inline_style(style);
            st.filters.extend_from_slice(inherited_filters);
            let fg = st.fg.unwrap_or(inherited_fg);
            let typography = inherited_text.cascade(&st);
            let mut box_el = st.container().key(format!("dl-el-{id}"));
            if st.clip {
                box_el = box_el.clip_rounded(st.radius.unwrap_or(0.)*zoom);
            }
            if st.fill_width { box_el = box_el.w_full(); }
            if st.fill_height { box_el = box_el.h_full(); }
            if st.grow { box_el = box_el.grow(1.).shrink(); }
            if let Some(image) = frame.layers.images.get(id).filter(|_| paint) {
                box_el = box_el.pixels_fit(&image.display(&st.filters), rune::SurfaceFit::Fill);
            }
            if st.row_dir && !st.flex {
                box_el = box_el.items_center();
            }
            if let Some(opacity) = st.opacity.filter(|_| pass.is_none()) {
                box_el = box_el.opacity(opacity);
            }
            if st.absolute {
                box_el = box_el.pin(Some(st.left.unwrap_or(0.0) * zoom), Some(st.top.unwrap_or(0.0) * zoom), None, None);
            }
            if let Some(width) = st.width {
                box_el = box_el.w(width.max(0.0) * zoom);
            }
            if let Some(height) = st.height {
                box_el = box_el.h(height.max(0.0) * zoom);
            }
            if let Some(bg) = st.bg.filter(|_| paint) {
                box_el = box_el.fill(color_filters::color(bg, &st.filters));
            }
            if let Some(r) = st.radius {
                box_el = box_el.radius((r * zoom).min(999.0));
            }
            if let Some(px) = st.px {
                box_el = box_el.px(px * zoom);
            }
            if let Some(py) = st.py {
                box_el = box_el.py(py * zoom);
            }
            if let Some(gap) = st.gap {
                box_el = box_el.gap(gap * zoom);
            }
            for cid in children {
                if let Some(ch) = render_layer_node(frame, cid, zoom, fg, typography, &st.filters, depth + 1, measure, pass) {
                    box_el = box_el.child(ch);
                }
            }
            if measure {
                let frame_id = frame.id.clone();
                let layer_id = id.clone();
                box_el = box_el.on_layout(move |s: &mut ShellState, rect| {
                    s.canvas.selection.bounds.entry(frame_id.clone()).or_default()
                        .insert(layer_id.clone(), rect);
                });
            }
            if !paint {
                // Keep the layout in every pass, including the border's occupied space.
                st.shadows.clear();
                st.blur = 0.0;
                st.border_color = Some(Color::TRANSPARENT);
            }
            Some(st.effects(box_el.into(), zoom))
        }
    }
}

pub fn frame_content(f: &DesignFrame, sw: f32, sh: f32, zoom_f: f32, k: &Kit) -> El {
    render_frame(f, sw, sh, zoom_f, k.c.layer_01, k.c.text_base, false)
}

fn frame_layers(f: &DesignFrame, fst: &InlineStyle, sw: f32, sh: f32, zoom_f: f32, foreground: Color, measure: bool, pass: Option<&blend::Pass>) -> El {
    let mut content = fst.container().key(format!("dc-frame-content-{}", f.id))
        .w(sw)
        .h(sh)
        .px(fst.px.unwrap_or(0.0) * zoom_f)
        .py(fst.py.unwrap_or(0.0) * zoom_f)
        .gap(fst.gap.unwrap_or(0.0) * zoom_f)
        .clip_rounded(fst.radius.unwrap_or(0.0) * zoom_f);

    let typography = typography::Style::default().cascade(fst);
    for rid in &f.layers.roots {
        if let Some(child_el) = render_layer_node(f, rid, zoom_f, fst.fg.unwrap_or(foreground), typography, &fst.filters, 0, measure, pass) {
            content = content.child(child_el);
        }
    }

    content
}

fn render_frame(f: &DesignFrame, sw: f32, sh: f32, zoom_f: f32, background: Color, foreground: Color, measure: bool) -> El {
    let fst = parse_inline_style(&f.style);
    let radius = fst.radius.unwrap_or(0.0) * zoom_f;
    let fill = color_filters::color(fst.bg.unwrap_or(background), &fst.filters);
    let content = || frame_layers(f, &fst, sw, sh, zoom_f, foreground, measure, None);
    // Clip the children at the frame edge while letting the shadow extend beyond it.
    let mut frame_box = col().key(format!("dc-frame-box-{}", f.id))
        .size(sw, sh)
        .radius(radius)
        .opacity(fst.opacity.unwrap_or(1.0));
    if let Some(pixels) = blend::composite(f, fill, foreground) {
        // Keep the native layout callbacks and accessibility tree for layer selection.
        let image = el().size(sw, sh).clip_rounded(radius)
            .pixels_fit(&pixels, rune::SurfaceFit::Fill);
        frame_box = frame_box.child(image.children(measure.then(|| content().opacity(0.0))));
    } else {
        frame_box = frame_box.fill(fill).child(content());
    }
    fst.effects(frame_box.into(), zoom_f)
}

#[test]
fn frame_effects_and_spacing_reach_the_rendered_pixels() {
    let frame = parse_frame(&serde_json::json!({
        "width": 100, "height": 100,
        "style": "padding:10px;gap:12px;flex-direction:row;border-radius:8px;box-shadow:0px 4px 24px #00000040",
        "layers": {
            "roots": ["a", "b"],
            "nodes": [
                {"id":"a","type":"element","tag":"div","attributes":{"style":"width:20px;height:20px;background:#000000"}},
                {"id":"b","type":"element","tag":"div","attributes":{"data-name":" Second ","style":"width:20px;height:20px;background:#000000"}}
            ]
        }
    }), "shadow".into());
    assert_eq!(frame.layer_name("a", "div"), "Frame");
    assert_eq!(frame.layer_name("b", "div"), "Second");
    let mut runtime = rune::Runtime::new(
        frame,
        |frame: &DesignFrame, _: &mut rune::Cx<_>| {
            let white = crate::theme::c("#ffffff");
            el().key("shadow-test").w_full().h_full().fill(white)
                .child(render_frame(frame, 100.0, 100.0, 1.0, white, white, false)
                    .pin(Some(32.0), Some(32.0), None, None))
        },
        (164.0, 164.0),
        rune::Env::new(false, 1.0),
    );
    runtime.frame(0.0);
    let pixels = runtime.capture_subtree_pixels("shadow-test").unwrap();
    let (width, _) = pixels.size();
    let rgba = pixels.rgba();
    let red = |x: usize, y: usize| rgba[4 * (y * width as usize + x)];
    assert!(red(82, 135) < red(82, 82), "no shadow below the frame");
    // The frame starts at (32, 32). Along y=50, the two boxes span x=42..62 and 74..94.
    let filled: Vec<_> = (32..132).filter(|&x| red(x, 50) < 128).collect();
    assert_eq!(filled, (42..62).chain(74..94).collect::<Vec<_>>());
}

impl CanvasEditorState {
    fn can_persist(&self) -> bool {
        !self.read_only && !self.active_work_id.is_empty() && self.active_work_id != "work-local"
    }

    // The RPC accepts at most 48 patches. Only send the edited frame, so a
    // resize also leaves other frames and the camera of a live editor alone.
    pub fn frame_patch(&self, id: &str) -> Option<Value> {
        let page = self.active_page()?;
        let frame = page.frames.iter().find(|f| f.id == id)?;
        Some(serde_json::json!({
            "workId": self.active_work_id,
            "pageId": page.id,
            "frames": [{
                "id": id, "x": frame.x, "y": frame.y, "hidden": frame.hidden,
                "width": frame.width.round() as i64,
                "height": frame.height.round() as i64,
            }],
        }))
    }

    fn persist_frame(&mut self, id: &str) {
        self.record_preview();
        if self.can_persist() {
            if let Some(payload) = self.frame_patch(id) {
                crate::commands::send(crate::commands::ShellCommand::CanvasSaveLayout(payload));
            }
        }
    }

    fn persist_viewport(&mut self) {
        self.viewport_due = None;
        if !self.can_persist() {
            return;
        }
        if let Some(page) = self.active_page() {
            let vp = &page.viewport;
            let payload = serde_json::json!({
                "workId": self.active_work_id, "pageId": page.id,
                "viewport": {"x": vp.x, "y": vp.y, "zoom": vp.zoom},
            });
            crate::commands::send(crate::commands::ShellCommand::CanvasSaveLayout(payload));
        }
    }

    fn flush_viewport(&mut self) {
        if self.viewport_due.is_some() {
            self.persist_viewport();
        }
    }

    pub fn poll_viewport(&mut self, clock: f64, tx: &mut rune::Tx) {
        let Some(due) = self.viewport_due else { return };
        if self.drag_frame_origin.is_some() {
            return;
        }
        if clock >= due {
            self.persist_viewport();
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64(due - clock));
        }
    }
}

pub fn apply_stage_pan(
    cs: &mut CanvasEditorState,
    phase: rune::Phase,
    dx: f32,
    dy: f32,
) {
    match phase {
        rune::Phase::Down => {
            if let Some(pg) = cs.active_page() {
                cs.drag_pan_origin = Some((pg.viewport.x, pg.viewport.y));
            }
        }
        rune::Phase::Move => {
            let Some((ox, oy)) = cs.drag_pan_origin else {
                return;
            };
            if let Some(pg) = cs.active_page_mut() {
                pg.viewport.x = ox + dx as f64;
                pg.viewport.y = oy + dy as f64;
            }
        }
        rune::Phase::Up => {
            if cs.drag_pan_origin.take().is_some() {
                cs.persist_viewport();
            }
        }
    }
}

pub fn apply_stage_wheel(
    cs: &mut CanvasEditorState,
    dx: f32,
    dy: f32,
    x: f32,
    y: f32,
    zoom_mod: bool,
) -> bool {
    if let Some(pg) = cs.active_page_mut() {
        if zoom_mod {
            let factor = (1.0 - (dy as f64) * 0.004).clamp(0.5, 2.0);
            let next_zoom = pg.viewport.zoom * factor;
            pg.viewport = zoom_design_canvas(&pg.viewport, x as f64, y as f64, next_zoom);
        } else {
            pg.viewport.x += dx as f64;
            pg.viewport.y += dy as f64;
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
pub fn export_page_png(page:&CanvasPage, out_path:&std::path::Path) -> Result<(u32,u32),String> {
    use image::GenericImageView;
    let data = export::page_png(page.clone())?;
    std::fs::write(out_path, &data).map_err(|e|e.to_string())?;
    Ok(image::load_from_memory(&data).map_err(|e|e.to_string())?.dimensions())
}

fn canvas_bounds(frames: &[DesignFrame], page: bool) -> (f64, f64, f64, f64) {
    let padding = if page { 32. } else { 0. };
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for f in frames {
        if f.hidden {
            continue;
        }
        min_x = min_x.min(f.x);
        min_y = min_y.min(f.y);
        max_x = max_x.max(f.x + f.width);
        max_y = max_y.max(f.y + f.height);
    }
    if min_x.is_finite() {
        (min_x - padding, min_y - padding, max_x - min_x + 2.0 * padding, max_y - min_y + 2.0 * padding)
    } else {
        (0.0, 0.0, 800.0, 600.0)
    }
}

fn raster_canvas(frames: Vec<DesignFrame>, scale: f64, page: bool) -> Result<image::RgbaImage, String> {
    const MAX_SIDE: f64 = 8192.0;
    const MAX_PIXELS: f64 = 16_000_000.0;
    let (ox, oy, width, height) = canvas_bounds(&frames, page);
    let (logical_w, logical_h, scale) = if page {
        let scale = scale.min(MAX_SIDE / width.max(height)).min((MAX_PIXELS / (width * height)).sqrt());
        ((width * scale).floor(), (height * scale).floor(), scale)
    } else {
        let scale = scale.min(16_000. / width.max(height));
        ((width * scale).round(), (height * scale).round(), scale)
    };
    let logical_w = logical_w.max(1.) as f32;
    let logical_h = logical_h.max(1.) as f32;

    let mut rt = rune::Runtime::new(
        (frames, [ox, oy, scale], page),
        |(frames, transform, page): &(Vec<DesignFrame>, [f64; 3], bool), _cx: &mut rune::Cx<_>| {
            let [ox, oy, scale] = *transform;
            let bg = if *page { crate::theme::c("#f5f5f4") } else { Color::TRANSPARENT };
            let fg = crate::theme::c("#111111");
            let layer = crate::theme::c("#ffffff");
            let mut root = el().key("dc-export-root").w_full().h_full().fill(bg);
            for f in frames {
                if f.hidden {
                    continue;
                }
                let w = (f.width * scale) as f32;
                let h = (f.height * scale) as f32;
                let fbox = render_frame(f, w, h, scale as f32, layer, fg, false)
                    .pin(Some(((f.x - ox) * scale) as f32), Some(((f.y - oy) * scale) as f32), None, None);
                root = root.child(fbox);
            }
            root
        },
        (logical_w, logical_h),
        rune::Env::new(false, 1.0),
    );
    for font in crate::bundled_fonts() {
        rt.add_font(*font);
    }
    rt.set_font_families(".AppleSystemUIFont", "ui-monospace");
    rt.frame(0.0);
    let px = rt.capture_subtree_pixels("dc-export-root").map_err(|e| e.to_string())?;
    let (w, h) = px.size();
    image::RgbaImage::from_raw(w, h, px.rgba())
        .ok_or_else(|| "failed to assemble RGBA buffer".to_string())
}

/// Full Paper-style Synara Design workspace (top bar + Layers/Pages/Comments left panel
/// + infinite zoomable frame canvas + floating toolbar + right inspector).
pub fn design_editor_surface(s: &ShellState, k: &Kit, width: f32, win_h: f32, scale: f32) -> El {
    let cs = &s.canvas;
    let Some(page) = cs.active_page() else {
        return col().key("design-editor-empty").grow(1.0).fill(k.c.bg_base).into();
    };
    let vp = &page.viewport;
    let zoom_f = vp.zoom as f32;
    let zoom_pct = (vp.zoom * 100.0).round() as i32;
    let accent = crate::theme::c("#3478ff");
    let surface_bg = if s.ui_dark_theme() { k.c.layer_01 } else { crate::theme::c("#ffffff") };
    let canvas_bg = crate::theme::c(if s.ui_dark_theme() { "#1e1e1e" } else { "#f5f5f5" });
    let preview = cs.active_work_id == "work-local";
    let docked = chrome::docked(s);
    let left_width = (width * 0.35).clamp(228.0, 358.0);
    let right_width = if docked { chrome::DOCK_INSPECTOR_WIDTH } else { (width * 0.25).clamp(208.0, 280.0) };
    let show_inspector = if docked { width >= chrome::INSPECTOR_MIN_PANE_WIDTH && cs.dock_inspector } else { width >= 580. };

    // In-memory preview keeps the local actions in a separate bar.
    let topbar = row().key("dc-topbar")
        .w_full()
        .h(40.0)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .fill(surface_bg)
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(text(cs.active_work_title.clone()).font(type_::label_medium()).color(k.c.text_base).truncate())
        .child(text("/").font(type_::body()).color(k.c.text_faint))
        .child(text(page.title.clone()).font(type_::body()).color(k.c.text_muted))
        .child(
            if cs.status_msg.is_empty() && !cs.read_only {
                el().key("dc-tb-status-empty")
            } else {
                el().key("dc-tb-status")
                    .px(8.0)
                    .py(2.0)
                    .radius(6.0)
                    .fill(k.c.layer_01)
                    .child(text(if cs.read_only { "Read only".into() } else { cs.status_msg.clone() }).font(type_::mono_caption()).color(k.c.text_muted))
            },
        )
        .child(el().key("dc-tb-sp1").grow(1.0))
        .child(
            el().key("dc-add-frame")
                .role("button")
                .disabled(cs.read_only)
                .label("New frame")
                .px(10.0)
                .py(4.0)
                .radius(7.0)
                .fill(k.c.layer_02)
                .hover_fill(k.c.border_base)
                .child(text("+ Frame").font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.canvas.set_tool("frame");
                }),
        )
        .child(chrome::export_button(k))
        .child(
            row().key("dc-zoom-group")
                .gap(2.0)
                .px(4.0)
                .py(2.0)
                .radius(7.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .items_center()
                .child(
                    el().key("dc-zoom-out")
                        .role("button")
                        .label("Zoom out")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .hover_fill(k.c.layer_02)
                        .child(text("-").font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            if let Some(p) = s.canvas.active_page_mut() {
                                p.viewport = zoom_design_canvas(&p.viewport, 320.0, 240.0, p.viewport.zoom * 0.85);
                            }
                            s.canvas.persist_viewport();
                        }),
                )
                .child(text(format!("{zoom_pct}%")).font(type_::mono_caption()).color(k.c.text_muted))
                .child(
                    el().key("dc-zoom-in")
                        .role("button")
                        .label("Zoom in")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .hover_fill(k.c.layer_02)
                        .child(text("+").font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            if let Some(p) = s.canvas.active_page_mut() {
                                p.viewport = zoom_design_canvas(&p.viewport, 320.0, 240.0, p.viewport.zoom * 1.15);
                            }
                            s.canvas.persist_viewport();
                        }),
                )
                .child(
                    el().key("dc-zoom-fit")
                        .role("button")
                        .label("Fit canvas")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .hover_fill(k.c.layer_02)
                        .child(text("Fit").font(type_::mono_caption()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            if let Some(p) = s.canvas.active_page_mut() {
                                p.viewport = fit_design_canvas(&p.frames, 640.0, 560.0, 48.0);
                            }
                            s.canvas.persist_viewport();
                        }),
                ),
        );

    // Left panel: Layers / Pages / Comments
    let mut left_tabs = row().key("dc-left-tabs").w_full().px(8.0).py(6.0).gap(4.0);
    let tabs = if preview {
        [("layers", "Layers"), ("pages", "Pages"), ("comments", "Comments")]
    } else {
        [("chat", "Chat"), ("layers", "Layers"), ("comments", "Comments")]
    };
    for (tid, tlabel) in tabs {
        let active = cs.left_tab == tid;
        let tid_s = tid.to_string();
        left_tabs = left_tabs.child(
            el().key(format!("dc-ltab-{tid}"))
                .role("button")
                .label(tlabel)
                .focusable(true).press_on_return()
                .px(10.0).h(28.0).center()
                .radius(6.0)
                .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                .child(text(tlabel).font(type_::body()).color(if active { k.c.text_base } else { k.c.text_muted }))
                .on_press(move |s: &mut ShellState| {
                    s.canvas.left_tab = tid_s.clone();
                }),
        );
    }

    let mut left_body = col().key("dc-left-body").grow(1.0).w_full().px(8.0).py(4.0).gap(3.0);
    match cs.left_tab.as_str() {
        _ if docked => {}
        "chat" => {
            let chat_active = cs.chat_id.is_some() && cs.chat_id == s.selected_thread;
            let title = cs.chat_id.as_ref().and_then(|id| s.threads.iter().find(|t| t.id == *id))
                .map(|t| t.title.as_str()).unwrap_or("New chat");
            left_body = col().key("dc-chat").grow(1.0).min_h(0.0).w_full()
                .child(row().key("dc-chat-header").h(34.0).w_full().px(12.0).gap(5.0).items_center()
                    .border_sides([0.0,0.0,0.0,1.0],k.c.border_base)
                    .child(chrome::chat_picker(cs, title, k))
                    .child(el().key("dc-chat-spacer").grow(1.0))
                    .child(el().key("dc-new-chat").role("button").label("New chat")
                        .disabled(cs.sending || cs.read_only).focusable(true).press_on_return().size(24.0,24.0).center()
                        .child(rune::icon(&crate::central_icons::CI_PLUS,16.0).color(k.c.text_muted))
                        .on_press_tx(|s:&mut ShellState,tx| {
                            s.canvas.chat_id = None;
                            tx.focus("prompt",false);
                        })));
            if chat_active && !s.messages.is_empty() {
                left_body = left_body.child(crate::transcript(s,k,win_h).h(0.0).grow(1.0).min_h(0.0))
                    .child(crate::composer::composer_wrap(s,&crate::theme::of(s.ui_dark_theme())));
            } else {
                left_body = left_body.child(crate::hero(s,k,left_width,win_h-74.0,scale));
            }
        }
        "pages" => left_body = pages::panel(cs,left_body.min_h(0.).scroll(rune::ScrollSpec::default()),k),
        "comments" => left_body = comments::panel(cs, page, left_body, k),
        _ => left_body = layers::panel(cs, page, left_body, k),
    }

    let left_panel = col().key("dc-left-panel")
        .w(left_width)
        .clip_rounded(0.0)
        .h_full()
        .fill(surface_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .child(left_tabs)
        .child(left_body);

    // Center infinite canvas stage (drag to pan, scroll/pinch to pan/zoom)
    let mut stage = el().key("dc-stage")
        .pointer_buttons([rune::PointerButton::Secondary])
        .on_secondary_press(|s: &mut ShellState, point, tx| {
            s.canvas.context_menu(None, point, tx);
        })
        .on_key_up(|s: &mut ShellState, ev, _| {
            if s.canvas.space_held && matches!(&ev.key, rune::Key::Text(ch) if ch == " ") {
                s.canvas.space_held = false;
                return true;
            }
            false
        })
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .clip_rounded(0.0)
        .fill(canvas_bg)
        .on_drop_files(|s: &mut ShellState, paths, tx| {
            if let Some(file) = paths.first() {
                let point = tx.drop_point().map(|pt| [pt.x as f64, pt.y as f64]);
                s.canvas.place_image(Some(file.clone()), point);
            }
        })
        .on_layout(move |s: &mut ShellState, rect| {
            let cs = &mut s.canvas;
            cs.stage_origin = [rect[0], rect[1]];
            cs.layout_stage([rect[2] as f64, rect[3] as f64], docked.then_some(show_inspector && !cs.ui_hidden));
        })
        .on_drag(|s: &mut ShellState, drag: &mut rune::Drag, tx: &mut rune::Tx| {
            if s.canvas.tool == "select" {
                s.canvas.marquee(drag, tx.mods());
            } else {
                s.canvas.stage_drag(drag, tx.mods());
            }
        })
        .on_wheel(|s: &mut ShellState, ev: rune::WheelEvent, tx: &mut rune::Tx| {
            if s.canvas.drawing.is_some() || s.canvas.drag_frame_origin.is_some() || s.canvas.inspector.resize.is_some() { return true; }
            let moved = apply_stage_wheel(&mut s.canvas, ev.dx, ev.dy, ev.x, ev.y, ev.mods.ctrl || ev.mods.cmd);
            if moved && s.canvas.can_persist() {
                s.canvas.viewport_due = Some(tx.clock() + 0.2);
                tx.wake_after(std::time::Duration::from_millis(200));
            }
            moved
        });

    if page.frames.is_empty() {
        stage = stage.child(el().key("dc-stage-empty").pin(Some(0.0),Some(0.0),Some(0.0),Some(0.0))
            .center()
            .child(text("Press F to draw a frame, or ask the agent in the chat.")
                .font(type_::body()).color(k.c.text_muted).wrap()));
    }
    let mut outlines = Vec::new();
    let mut bounds = Vec::new();
    for f in &page.frames {
        if f.hidden {
            continue;
        }
        let f = cs.display_frame(f);
        let sx = (vp.x + f.x * vp.zoom) as f32;
        let sy = (vp.y + f.y * vp.zoom) as f32;
        let sw = (f.width * vp.zoom).max(1.0) as f32;
        let sh = (f.height * vp.zoom).max(1.0) as f32;
        let selected = cs.selection.contains(&f.id, None);
        let fid_sel = f.id.clone();
        let locked = f.locked;
        let frame_box = render_frame(f, sw, sh, zoom_f, k.c.layer_01, k.c.text_base, true);

        let fid_drag = f.id.clone();
        let context_item = Item::new(&f.id, None);
        let frame_wrap = col().key(format!("dc-frame-{}", f.id))
            .pointer_buttons([rune::PointerButton::Secondary])
            .on_secondary_press(move |s: &mut ShellState, point, tx| {
                s.canvas.context_menu(Some(context_item.clone()), point, tx);
            })
            .role("button")
            .label(f.title.clone())
            .size(sw, sh)
            .pin(Some(sx), Some(sy), None, None)
            .child(text(f.title.clone()).font(type_::ui_sm())
                .color(if selected { accent } else { k.c.text_muted })
                .pin(Some(0.0), Some(-21.0), None, None))
            .children((sw >= 120.0).then(|| {
                text(format!("{:.0} × {:.0}", f.width, f.height))
                    .font(type_::ui_sm()).color(k.c.text_muted)
                    .pin(None, Some(-21.0), Some(0.0), None)
            }))
            .child(frame_box)
            .on_drag(move |s: &mut ShellState, drag: &mut rune::Drag, tx: &mut rune::Tx| {
                s.canvas.drag_on_frame(&fid_drag, drag, tx.mods());
            })
            .on_press_tx(move |s: &mut ShellState, tx| {
                // Keyboard and accessibility activation have no pointer gesture.
                if !locked && !tx.mods().shift && !tx.mods().cmd && !tx.mods().ctrl && !tx.mods().logo {
                    s.canvas.selection.set(Some(Item::new(&fid_sel, None)));
                }
            });

        stage = stage.child(frame_wrap);
        if cs.tool == "select" && !cs.space_held {
            for item in cs.selection.items.iter().filter(|item| item.frame == f.id) {
                let (outline, rect) = inspector::selection(cs, f, item, [sx, sy, sw, sh], zoom_f, accent);
                outlines.push(outline);
                bounds.push(rect);
            }
        }
    }
    stage = stage.children(outlines);
    let moving = cs.drag_frame_origin.as_ref().is_some_and(movement::FrameDrag::in_motion);
    if cs.selection.marquee.is_none() && !moving {
        stage = stage.children(inspector::group_bounds(&bounds, zoom_f, accent));
    }

    stage = comments::pins(cs, page, stage, k);
    if cs.space_held || matches!(cs.tool.as_str(), "frame" | "rectangle" | "text" | "hand" | "comment") {
        stage = stage.child(el().key("dc-draw-target")
            .pin(Some(0.0),Some(0.0),Some(0.0),Some(0.0))
            .cursor(if cs.tool == "hand" || cs.space_held { rune::Cursor::Grab } else { rune::Cursor::Crosshair })
            .on_drag(|s: &mut ShellState, drag, tx| {
                if s.canvas.tool == "comment" && !s.canvas.space_held {
                    if !drag.cancelled() && drag.phase == rune::Phase::Up {
                        s.canvas.start_comment(drag.x as f64, drag.y as f64, tx);
                    }
                } else {
                    s.canvas.stage_drag(drag, tx.mods());
                }
            }));
    }
    if let Some(drawing) = &cs.drawing {
        stage = stage.child(drawing.preview(accent));
    }

    if let Some([x, y, w, h]) = cs.selection.marquee {
        stage = stage.child(el().key("dc-marquee").absolute(x, y).size(w, h)
            .border(1.0, accent).fill(accent.alpha(0.1)));
    }
    let hide_toolbar = cs.ui_hidden || moving || cs.inspector.resize.is_some()
        || cs.selection.marquee.is_some() || cs.drawing.is_some() || cs.drag_pan_origin.is_some();
    stage = stage.children((!hide_toolbar).then(||
        row().key("dc-toolbar-wrap")
            .w_full()
            .justify_center()
            .pin(Some(0.0), None, Some(0.0), Some(16.0))
            .child(chrome::toolbar(cs, k))
    ));

    // Right inspector
    let selected_frame = cs.selection.single()
        .and_then(|item| page.frames.iter().find(|f| f.id == item.frame))
        .map(|frame| cs.display_frame(frame));

    let mut inspector = col().key("dc-inspector")
        .scroll(rune::ScrollSpec::default())
        .w(right_width)
        .clip_rounded(0.0)
        .h_full()
        .px(12.0)
        .py(10.0)
        .gap(10.0)
        .fill(surface_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(text(if cs.selection.items.len() > 1 {
            format!("{} selected", cs.selection.items.len())
        } else if selected_frame.is_some() { "Layout".into() } else { "Page".into() })
            .font(type_::body()).color(k.c.text_muted));

    if cs.selection.items.len() > 1 {
        inspector = inspector.child(arrange::controls(cs, k));
    }
    if let Some(fr) = selected_frame {
        inspector = inspector.child(inspector::fields(cs, fr, k));
    }
    if !cs.selection.items.is_empty() {
        inspector = inspector.child(export::controls(cs, page, k));
    }
    if let Some(fr) = selected_frame.filter(|_| cs.selection.layer().is_none()) {
        inspector = inspector
            .child(
                el().key("dc-insp-delete")
                    .role("button")
                    .disabled(cs.read_only || fr.locked)
                    .label("Delete frame")
                    .px(10.0)
                    .py(5.0)
                    .radius(7.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base)
                    .child(text("Delete frame").font(type_::ui_sm()).color(accent))
                    .on_press(|s: &mut ShellState| s.canvas.edit(edits::Edit::Delete)),
            );
    } else if cs.selection.items.is_empty() {
        inspector = inspector.child(
            row().key("dc-page-fill").w_full().h(24.0).radius(6.0).px(6.0).gap(7.0)
                .fill(k.c.layer_02).items_center()
                .child(el().key("dc-page-color").size(16.0,16.0).radius(4.0)
                    .fill(canvas_bg).border(1.0,k.c.border_base))
                .child(text(if s.ui_dark_theme() {"1E1E1E"} else {"F5F5F5"}).font(type_::body()).color(k.c.text_base))
                .child(el().key("dc-fill-spacer").grow(1.0))
                .child(text("100%").font(type_::body()).color(k.c.text_muted)),
        );
    }

    col().key("design-editor")
        .grow(1.0)
        .w_full()
        .h_full()
        .children((preview && !cs.ui_hidden).then_some(topbar))
        .child(
            row().key("dc-workspace")
                .grow(1.0)
                .w_full()
                .min_h(0.0)
                .children((!docked && width >= 820.0 && !cs.ui_hidden).then_some(left_panel))
                .child(stage)
                .children((show_inspector && !cs.ui_hidden).then_some(inspector)),
        )
        .into()
}
