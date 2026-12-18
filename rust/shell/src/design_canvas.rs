//! Synara Design — native Paper-style infinite design canvas for Rune.
//!
//! Mirrors upstream `packages/contracts/src/designCanvas.ts`,
//! `packages/contracts/src/canvasLibrary.ts`, and `apps/web/src/components/canvas/*`:
//! - Infinite pan/zoom camera (`DesignViewport` clamped to `[0.05, 8.0]`)
//! - Frames (`DesignFrame`) with nested HTML/CSS-style layer trees (`DesignLayer`)
//! - Multi-page works (`CanvasPage`, `CanvasWork`), pinned comments, and live inspector
//! - Non-blocking WS-RPC sync (`canvas.list`, `canvas.get`, `canvas.create`, `canvas.layout`)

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

#[derive(Clone, Debug, PartialEq)]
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
    pub roots: Vec<String>,
    pub nodes: Vec<DesignLayer>,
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
    pub id: String,
    pub title: String,
    pub viewport: DesignViewport,
    pub frames: Vec<DesignFrame>,
    pub comments: Vec<CanvasComment>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanvasWorkSummary {
    pub id: String,
    pub title: String,
    pub page_count: usize,
    pub frame_count: usize,
    pub folder_id: Option<String>,
    pub updated_at: String,
    pub preview: Option<DesignFrame>,
}

#[derive(Clone, Debug)]
pub struct CanvasEditorState {
    pub unlocked_local: bool,
    pub read_only: bool,
    pub active_work_id: String,
    pub active_work_title: String,
    pub pages: Vec<CanvasPage>,
    pub active_page_idx: usize,
    pub selected_frame_id: Option<String>,
    pub selected_layer_id: Option<String>,
    pub left_tab: String, // "layers" | "pages" | "comments"
    pub tool: String,     // "select" | "frame" | "rect" | "text" | "comment"
    pub status_msg: String,
    pub next_id: u64,
    viewport_due: Option<f64>,
    pub drag_pan_origin: Option<(f64, f64)>,
    pub drag_frame_origin: Option<(String, f64, f64)>,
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
        };

        let page1 = CanvasPage {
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
                frame_id: "frame-hero".into(),
                author: "Agent".into(),
                text: "CTA contrast ratio verified against #161616 surface.".into(),
                resolved: false,
                x: 24.0,
                y: 24.0,
            }],
        };

        Self {
            unlocked_local: false,
            read_only: false,
            active_work_id: "work-local".into(),
            active_work_title: "Synara Design Workspace".into(),
            pages: vec![page1],
            active_page_idx: 0,
            selected_frame_id: Some("frame-hero".into()),
            selected_layer_id: None,
            left_tab: "layers".into(),
            tool: "select".into(),
            status_msg: String::new(),
            next_id: 10,
            viewport_due: None,
            drag_pan_origin: None,
            drag_frame_origin: None,
        }
    }

    pub fn active_page(&self) -> Option<&CanvasPage> {
        self.pages.get(self.active_page_idx)
    }

    pub fn active_page_mut(&mut self) -> Option<&mut CanvasPage> {
        self.pages.get_mut(self.active_page_idx)
    }

    pub fn load_document(&mut self, work: &Value) -> bool {
        let Some(id) = work.pointer("/work/id").and_then(Value::as_str) else { return false };
        let Some((title, mut pages)) = parse_canvas_work(work) else { return false };
        if pages.is_empty() {
            return false;
        }
        let same_work = self.active_work_id == id;
        let current = self.active_page().filter(|_| same_work);
        let page_idx = current.and_then(|p| pages.iter().position(|page| page.id == p.id));
        self.read_only = work["work"]["readOnly"].as_bool().unwrap_or(false);
        if page_idx.is_none() || self.read_only {
            self.viewport_due = None;
            self.drag_frame_origin = None;
            self.drag_pan_origin = None;
        } else if self.viewport_due.is_some() || self.drag_pan_origin.is_some() {
            // A live edit arriving during a gesture must not reset the local camera.
            if let (Some(idx), Some(current)) = (page_idx, self.active_page()) {
                pages[idx].viewport = current.viewport.clone();
            }
        }
        self.active_page_idx = page_idx.unwrap_or(0);
        let page = &pages[self.active_page_idx];
        let selection_exists = page_idx.is_some() && page.frames.iter()
            .any(|f| Some(&f.id) == self.selected_frame_id.as_ref());
        if !selection_exists {
            self.selected_frame_id = page.frames.first().map(|f| f.id.clone());
            self.selected_layer_id = None;
        }
        self.active_work_id = id.to_owned();
        self.active_work_title = title;
        self.pages = pages;
        true
    }

    pub fn add_frame(&mut self) {
        if self.read_only {
            return;
        }
        self.next_id += 1;
        let id = format!("frame-{}", self.next_id);
        let n = self.active_page().map(|p| p.frames.len()).unwrap_or(0);
        let x = (n as f64) * 320.0;
        if self.active_work_id != "work-local" {
            if let Some(page) = self.active_page() {
                let payload = serde_json::json!({
                    "workId": self.active_work_id, "pageId": page.id,
                    "title": format!("Frame {}", n + 1),
                    "html": format!("<div style='color:#fcfcfc;font-size:16px;font-weight:600'>Frame {}</div>", n + 1),
                    "style": "background:#171717; border-radius:12px; padding:20px; gap:8px;",
                    "x": x, "y": 40, "width": 300, "height": 200,
                });
                crate::commands::send(crate::commands::ShellCommand::CanvasPutFrame(payload));
            }
            return;
        }
        let title_id = format!("l-{}-t", self.next_id);
        let text_id = format!("l-{}-txt", self.next_id);
        let frame = DesignFrame {
            id: id.clone(),
            title: format!("Frame {}", n + 1),
            x,
            y: 40.0,
            width: 300.0,
            height: 200.0,
            revision: 1,
            style: "background:#171717; border-radius:12px; padding:20px; gap:8px;".into(),
            layers: DesignLayerTree {
                roots: vec![title_id.clone()],
                nodes: vec![
                    DesignLayer::Element {
                        id: title_id,
                        tag: "div".into(),
                        style: "color:#fcfcfc; font-size:16px; font-weight:600;".into(),
                        children: vec![text_id.clone()],
                    },
                    DesignLayer::Text {
                        id: text_id,
                        text: format!("Frame {}", n + 1),
                    },
                ],
            },
            hidden: false,
            locked: false,
        };
        if let Some(page) = self.active_page_mut() {
            page.frames.push(frame);
        }
        self.selected_frame_id = Some(id);
        self.selected_layer_id = None;
    }

    pub fn add_page(&mut self) {
        if self.read_only {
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
            crate::commands::send(crate::commands::ShellCommand::CanvasAddPage(payload));
            return;
        }
        self.pages.push(CanvasPage {
            id: format!("page-{}", self.next_id),
            title: format!("Page {}", idx + 1),
            viewport: DesignViewport::default(),
            frames: Vec::new(),
            comments: Vec::new(),
        });
        self.active_page_idx = idx;
        self.selected_frame_id = None;
        self.selected_layer_id = None;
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
    let visible: Vec<&DesignFrame> = frames.iter().filter(|f| !f.hidden).collect();
    if visible.is_empty() || view_w <= 0.0 || view_h <= 0.0 {
        return DesignViewport::default();
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for f in visible {
        min_x = min_x.min(f.x);
        min_y = min_y.min(f.y);
        max_x = max_x.max(f.x + f.width);
        max_y = max_y.max(f.y + f.height);
    }
    let bw = (max_x - min_x).max(1.0);
    let bh = (max_y - min_y).max(1.0);
    let avail_w = (view_w - pad * 2.0).max(32.0);
    let avail_h = (view_h - pad * 2.0).max(32.0);
    let zoom = (avail_w / bw).min(avail_h / bh).clamp(DESIGN_CANVAS_MIN_ZOOM, 1.5);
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
            Some(CanvasWorkSummary { id, title, page_count, frame_count, folder_id, updated_at, preview })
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
        let vp_v = p.get("viewport");
        let viewport = DesignViewport {
            x: vp_v.and_then(|x| x.get("x")).and_then(Value::as_f64).unwrap_or(64.0),
            y: vp_v.and_then(|x| x.get("y")).and_then(Value::as_f64).unwrap_or(80.0),
            zoom: vp_v
                .and_then(|x| x.get("zoom"))
                .and_then(Value::as_f64)
                .unwrap_or(0.5)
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
        pages.push(CanvasPage { id: pid, title: ptitle, viewport, frames, comments: Vec::new() });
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
                            let tag = n.get("tag").and_then(Value::as_str).unwrap_or("div").to_string();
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
    DesignLayerTree { roots, nodes }
}

/// Lightweight inline CSS parser for frame & layer rendering.
#[derive(Default)]
struct InlineStyle {
    bg: Option<Color>,
    fg: Option<Color>,
    radius: Option<f32>,
    px: Option<f32>,
    py: Option<f32>,
    gap: Option<f32>,
    row_dir: bool,
    font_size: Option<f32>,
    font_weight: Option<f32>,
}

fn parse_px(raw: &str) -> Option<f32> {
    raw.trim().trim_end_matches("px").parse::<f32>().ok()
}

fn parse_inline_style(css: &str) -> InlineStyle {
    let mut out = InlineStyle::default();
    for decl in css.split(';') {
        let Some((k, v)) = decl.split_once(':') else { continue };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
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
            "flex-direction" => {
                out.row_dir = val.eq_ignore_ascii_case("row");
            }
            "font-size" => {
                out.font_size = parse_px(val);
            }
            "font-weight" => {
                out.font_weight = val.parse::<f32>().ok();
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
            _ => {}
        }
    }
    out
}

fn render_layer_node(
    tree: &DesignLayerTree,
    id: &str,
    zoom: f32,
    inherited_fg: Color,
    inherited_size: f32,
    inherited_weight: f32,
    depth: usize,
) -> Option<El> {
    if depth > 24 {
        return None;
    }
    let node = tree.nodes.iter().find(|n| n.id() == id)?;
    match node {
        DesignLayer::Text { id, text: body } => Some(
            el().key(format!("dl-txt-{id}"))
                .child(
                    text(body.clone())
                        .font(rune::TextStyle::new((inherited_size * zoom).max(7.0), inherited_weight))
                        .color(inherited_fg),
                ),
        ),
        DesignLayer::Element { id, style, children, .. } => {
            let st = parse_inline_style(style);
            let fg = st.fg.unwrap_or(inherited_fg);
            let fsize = st.font_size.unwrap_or(inherited_size);
            let fweight = st.font_weight.unwrap_or(inherited_weight);
            let mut box_el = if st.row_dir {
                row().key(format!("dl-el-{id}")).items_center()
            } else {
                col().key(format!("dl-el-{id}"))
            };
            if let Some(bg) = st.bg {
                box_el = box_el.fill(bg);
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
                if let Some(ch) = render_layer_node(tree, cid, zoom, fg, fsize, fweight, depth + 1) {
                    box_el = box_el.child(ch);
                }
            }
            Some(box_el.into())
        }
    }
}

pub fn frame_content(f: &DesignFrame, sw: f32, sh: f32, zoom_f: f32, k: &Kit) -> El {
    let fst = parse_inline_style(&f.style);
    let mut frame_box = col().key(format!("dc-frame-box-{}", f.id))
        .w(sw)
        .h(sh)
        .fill(fst.bg.unwrap_or(k.c.layer_01))
        .px(fst.px.unwrap_or(16.0) * zoom_f)
        .py(fst.py.unwrap_or(16.0) * zoom_f)
        .gap(fst.gap.unwrap_or(8.0) * zoom_f)
        .clip_rounded(fst.radius.unwrap_or(10.0) * zoom_f);

    for rid in &f.layers.roots {
        if let Some(child_el) = render_layer_node(&f.layers, rid, zoom_f, k.c.text_base, 13.0, 400.0, 0) {
            frame_box = frame_box.child(child_el);
        }
    }

    frame_box.into()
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

    fn persist_frame(&self, id: &str) {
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
        if clock >= due {
            self.persist_viewport();
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64(due - clock));
        }
    }
}

pub fn apply_frame_drag(
    cs: &mut CanvasEditorState,
    frame_id: &str,
    phase: rune::Phase,
    dx: f32,
    dy: f32,
) {
    match phase {
        rune::Phase::Down => {
            cs.selected_frame_id = Some(frame_id.to_string());
            cs.selected_layer_id = None;
            if cs.read_only { return; }
            if let Some(pg) = cs.active_page() {
                if let Some(f) = pg.frames.iter().find(|x| x.id == frame_id && !x.locked) {
                    cs.drag_frame_origin = Some((frame_id.to_string(), f.x, f.y));
                }
            }
        }
        rune::Phase::Move => {
            let Some((orig_id, ox, oy)) = cs.drag_frame_origin.clone() else {
                return;
            };
            if orig_id != frame_id {
                return;
            }
            if let Some(pg) = cs.active_page_mut() {
                let z = pg.viewport.zoom.max(DESIGN_CANVAS_MIN_ZOOM);
                if let Some(f) = pg.frames.iter_mut().find(|x| x.id == frame_id && !x.locked) {
                    f.x = ox + (dx as f64) / z;
                    f.y = oy + (dy as f64) / z;
                }
            }
        }
        rune::Phase::Up => {
            if let Some((id, _, _)) = cs.drag_frame_origin.take() {
                cs.persist_frame(&id);
            }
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

/// Render the active canvas page natively at 2x Retina into a PNG file on disk.
pub fn export_page_png(
    page: &CanvasPage,
    dark: bool,
    out_path: &std::path::Path,
) -> Result<(u32, u32), String> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for f in &page.frames {
        if f.hidden {
            continue;
        }
        min_x = min_x.min(f.x);
        min_y = min_y.min(f.y);
        max_x = max_x.max(f.x + f.width);
        max_y = max_y.max(f.y + f.height);
    }
    if !min_x.is_finite() {
        min_x = 0.0;
        min_y = 0.0;
        max_x = 800.0;
        max_y = 500.0;
    }
    let pad = 32.0;
    let logical_w = ((max_x - min_x) + pad * 2.0).clamp(320.0, 2400.0) as f32;
    let logical_h = ((max_y - min_y) + pad * 2.0).clamp(240.0, 1800.0) as f32;
    let page_clone = page.clone();
    let ox = min_x - pad;
    let oy = min_y - pad;

    let mut rt = rune::Runtime::new(
        (page_clone, dark, ox, oy),
        |state: &(CanvasPage, bool, f64, f64), _cx: &mut rune::Cx<_>| {
            let (pg, is_dark, ox, oy) = state;
            let bg = crate::theme::c(if *is_dark { "#0e0e0e" } else { "#ebebeb" });
            let fg = crate::theme::c(if *is_dark { "#f5f5f5" } else { "#111111" });
            let border = crate::theme::c(if *is_dark { "#2a2a2a" } else { "#d4d4d4" });
            let layer = crate::theme::c(if *is_dark { "#161616" } else { "#ffffff" });
            let mut root = el().key("dc-export-root").w_full().h_full().fill(bg);
            for f in &pg.frames {
                if f.hidden {
                    continue;
                }
                let fst = parse_inline_style(&f.style);
                let mut fbox = col()
                    .key(format!("dc-exp-{}", f.id))
                    .w(f.width as f32)
                    .h(f.height as f32)
                    .fill(fst.bg.unwrap_or(layer))
                    .radius(fst.radius.unwrap_or(10.0))
                    .px(fst.px.unwrap_or(16.0))
                    .py(fst.py.unwrap_or(16.0))
                    .gap(fst.gap.unwrap_or(8.0))
                    .border(1.0, border)
                    .pin(Some((f.x - ox) as f32), Some((f.y - oy) as f32), None, None);
                for rid in &f.layers.roots {
                    if let Some(ch) = render_layer_node(&f.layers, rid, 1.0, fg, 13.0, 400.0, 0) {
                        fbox = fbox.child(ch);
                    }
                }
                root = root.child(fbox);
            }
            root
        },
        (logical_w, logical_h),
        rune::Env::new(dark, 2.0),
    );
    for font in crate::bundled_fonts() {
        rt.add_font(*font);
    }
    rt.set_font_families(".AppleSystemUIFont", "ui-monospace");
    rt.frame(0.0);
    let px = rt.capture_subtree_pixels("dc-export-root").map_err(|e| e.to_string())?;
    let (w, h) = px.size();
    let img = image::RgbaImage::from_raw(w, h, px.rgba())
        .ok_or_else(|| "failed to assemble RGBA buffer".to_string())?;
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    img.save(out_path).map_err(|e| e.to_string())?;
    Ok((w, h))
}

/// Full Paper-style Synara Design workspace (top bar + Layers/Pages/Comments left panel
/// + infinite zoomable frame canvas + floating toolbar + right inspector).
pub fn design_editor_surface(s: &ShellState, k: &Kit) -> El {
    let cs = &s.canvas;
    let Some(page) = cs.active_page() else {
        return col().key("design-editor-empty").grow(1.0).fill(k.c.bg_base).into();
    };
    let vp = &page.viewport;
    let zoom_f = vp.zoom as f32;
    let zoom_pct = (vp.zoom * 100.0).round() as i32;
    let accent = crate::theme::c(if s.ui_dark_theme() { "#f2612d" } else { "#c74614" });
    let surface_bg = crate::theme::c(if s.ui_dark_theme() { "#151515" } else { "#f5f5f5" });
    let canvas_bg = crate::theme::c(if s.ui_dark_theme() { "#0e0e0e" } else { "#ebebeb" });

    // Top toolbar
    let topbar = row().key("dc-topbar")
        .w_full()
        .h(40.0)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .fill(surface_bg)
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .children((cs.active_work_id != "work-local").then(|| {
            el().key("dc-back")
                .role("button")
                .label("Back to library")
                .px(8.0)
                .py(4.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("Library").font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.canvas.flush_viewport();
                    s.canvas_library.show(s.canvas_library.section);
                })
        }))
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
                    s.canvas.add_frame();
                }),
        )
        .child(
            el().key("dc-export-png")
                .role("button")
                .label("Export PNG")
                .px(10.0)
                .py(4.0)
                .radius(7.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .child(text("Export PNG").font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    if let Some(pg) = s.canvas.active_page().cloned() {
                        s.canvas.status_msg = "Exporting PNG…".into();
                        crate::commands::send(crate::commands::ShellCommand::CanvasExportPng {
                            page: pg,
                            dark: s.ui_dark_theme(),
                        });
                    }
                }),
        )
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
    for (tid, tlabel) in [("layers", "Layers"), ("pages", "Pages"), ("comments", "Comments")] {
        let active = cs.left_tab == tid;
        let tid_s = tid.to_string();
        left_tabs = left_tabs.child(
            el().key(format!("dc-ltab-{tid}"))
                .role("button")
                .label(tlabel)
                .px(8.0)
                .py(4.0)
                .radius(6.0)
                .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                .child(text(tlabel).font(type_::mono_caption()).color(if active { k.c.text_base } else { k.c.text_muted }))
                .on_press(move |s: &mut ShellState| {
                    s.canvas.left_tab = tid_s.clone();
                }),
        );
    }

    let mut left_body = col().key("dc-left-body").grow(1.0).w_full().px(8.0).py(4.0).gap(3.0);
    match cs.left_tab.as_str() {
        "pages" => {
            for (idx, pg) in cs.pages.iter().enumerate() {
                let active = idx == cs.active_page_idx;
                left_body = left_body.child(
                    row().key(format!("dc-pg-{}", pg.id))
                        .role("button")
                        .label(pg.title.clone())
                        .w_full()
                        .px(8.0)
                        .py(6.0)
                        .radius(6.0)
                        .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                        .child(text(pg.title.clone()).font(type_::body()).color(if active { k.c.text_base } else { k.c.text_muted }))
                        .on_press(move |s: &mut ShellState| {
                            s.canvas.flush_viewport();
                            s.canvas.active_page_idx = idx;
                            s.canvas.selected_frame_id = s.canvas.pages[idx].frames.first().map(|f| f.id.clone());
                            s.canvas.selected_layer_id = None;
                        }),
                );
            }
            left_body = left_body.child(
                el().key("dc-add-page")
                    .role("button")
                    .disabled(cs.read_only)
                    .label("New page")
                    .px(8.0)
                    .py(6.0)
                    .radius(6.0)
                    .hover_fill(k.c.layer_02)
                    .child(text("+ New page").font(type_::mono_caption()).color(k.c.text_muted))
                    .on_press(|s: &mut ShellState| {
                        s.canvas.add_page();
                    }),
            );
        }
        "comments" => {
            if page.comments.is_empty() {
                left_body = left_body.child(text("No comments on this page").font(type_::mono_caption()).color(k.c.text_faint));
            } else {
                for cmt in &page.comments {
                    let cid = cmt.id.clone();
                    left_body = left_body.child(
                        col().key(format!("dc-cmt-{}", cmt.id))
                            .w_full()
                            .px(8.0)
                            .py(7.0)
                            .gap(3.0)
                            .radius(8.0)
                            .fill(k.c.layer_01)
                            .border(1.0, k.c.border_base)
                            .child(
                                row().key(format!("dc-cmt-h-{}", cmt.id))
                                    .w_full()
                                    .items_center()
                                    .child(text(cmt.author.clone()).font(type_::mono_caption()).color(accent))
                                    .child(el().key(format!("dc-cmt-sp-{}", cmt.id)).grow(1.0))
                                    .child(
                                        el().key(format!("dc-cmt-res-{}", cmt.id))
                                            .role("button")
                                            .label("Toggle resolve")
                                            .px(5.0)
                                            .py(1.0)
                                            .radius(4.0)
                                            .fill(k.c.layer_02)
                                            .child(text(if cmt.resolved { "Resolved" } else { "Resolve" }).font(type_::mono_caption()).color(k.c.text_muted))
                                            .on_press(move |s: &mut ShellState| {
                                                if let Some(pg) = s.canvas.active_page_mut() {
                                                    if let Some(c) = pg.comments.iter_mut().find(|x| x.id == cid) {
                                                        c.resolved = !c.resolved;
                                                    }
                                                }
                                            }),
                                    ),
                            )
                            .child(
                                text(cmt.text.clone())
                                    .w(188.0)
                                    .wrap()
                                    .font(type_::body())
                                    .color(k.c.text_base),
                            ),
                    );
                }
            }
        }
        _ => {
            for f in &page.frames {
                let selected = cs.selected_frame_id.as_deref() == Some(f.id.as_str());
                let fid = f.id.clone();
                let fid_vis = f.id.clone();
                left_body = left_body.child(
                    row().key(format!("dc-lyr-f-{}", f.id))
                        .role("button")
                        .label(f.title.clone())
                        .w_full()
                        .px(8.0)
                        .py(6.0)
                        .gap(6.0)
                        .radius(6.0)
                        .items_center()
                        .fill(if selected { k.c.layer_02 } else { Color::TRANSPARENT })
                        .child(text("#").font(type_::mono_caption()).color(if selected { accent } else { k.c.text_faint }))
                        .child(text(f.title.clone()).font(type_::body()).color(if f.hidden { k.c.text_faint } else { k.c.text_base }))
                        .child(el().key(format!("dc-lyr-sp-{}", f.id)).grow(1.0))
                        .child(
                            el().key(format!("dc-lyr-eye-{}", f.id))
                                .role("button")
                                .disabled(cs.read_only)
                                .label("Toggle visibility")
                                .px(4.0)
                                .child(text(if f.hidden { "off" } else { "on" }).font(type_::mono_caption()).color(k.c.text_faint))
                                .on_press(move |s: &mut ShellState| {
                                    if let Some(pg) = s.canvas.active_page_mut() {
                                        if let Some(fr) = pg.frames.iter_mut().find(|x| x.id == fid_vis) {
                                            fr.hidden = !fr.hidden;
                                        }
                                    }
                                    s.canvas.persist_frame(&fid_vis);
                                }),
                        )
                        .on_press(move |s: &mut ShellState| {
                            s.canvas.selected_frame_id = Some(fid.clone());
                            s.canvas.selected_layer_id = None;
                        }),
                );
                for root_id in &f.layers.roots {
                    if let Some(DesignLayer::Element { id, tag, .. }) = f.layers.nodes.iter().find(|n| n.id() == root_id) {
                        let fid2 = f.id.clone();
                        let lid2 = id.clone();
                        let lsel = selected && cs.selected_layer_id.as_deref() == Some(id.as_str());
                        left_body = left_body.child(
                            row().key(format!("dc-lyr-n-{}-{}", f.id, id))
                                .role("button")
                                .label(format!("{tag} {id}"))
                                .w_full()
                                .pl(22.0)
                                .pr(8.0)
                                .py(4.0)
                                .radius(5.0)
                                .fill(if lsel { k.c.layer_02 } else { Color::TRANSPARENT })
                                .child(text(format!("<{tag}>")).font(type_::mono_caption()).color(k.c.text_muted))
                                .on_press(move |s: &mut ShellState| {
                                    s.canvas.selected_frame_id = Some(fid2.clone());
                                    s.canvas.selected_layer_id = Some(lid2.clone());
                                }),
                        );
                    }
                }
            }
        }
    }

    let left_panel = col().key("dc-left-panel")
        .w(216.0)
        .h_full()
        .fill(surface_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .child(left_tabs)
        .child(el().key("dc-left-div").w_full().h(1.0).fill(k.c.border_base))
        .child(left_body);

    // Center infinite canvas stage (drag to pan, scroll/pinch to pan/zoom)
    let mut stage = el().key("dc-stage")
        .grow(1.0)
        .h_full()
        .fill(canvas_bg)
        .on_drag(|s: &mut ShellState, drag: &mut rune::Drag, _tx: &mut rune::Tx| {
            apply_stage_pan(&mut s.canvas, drag.phase, drag.dx, drag.dy);
        })
        .on_wheel(|s: &mut ShellState, ev: rune::WheelEvent, tx: &mut rune::Tx| {
            let moved = apply_stage_wheel(&mut s.canvas, ev.dx, ev.dy, ev.x, ev.y, ev.mods.ctrl || ev.mods.cmd);
            if moved && s.canvas.can_persist() {
                s.canvas.viewport_due = Some(tx.clock() + 0.2);
                tx.wake_after(std::time::Duration::from_millis(200));
            }
            moved
        });

    for f in &page.frames {
        if f.hidden {
            continue;
        }
        let sx = (vp.x + f.x * vp.zoom) as f32;
        let sy = (vp.y + f.y * vp.zoom) as f32;
        let sw = (f.width * vp.zoom).max(24.0) as f32;
        let sh = (f.height * vp.zoom).max(24.0) as f32;
        let selected = cs.selected_frame_id.as_deref() == Some(f.id.as_str());
        let fid_sel = f.id.clone();

        let frame_box = frame_content(f, sw, sh, zoom_f, k)
            .border(if selected { 1.5 } else { 1.0 }, if selected { accent } else { k.c.border_base });

        let fid_drag = f.id.clone();
        let frame_wrap = col().key(format!("dc-frame-{}", f.id))
            .role("button")
            .label(f.title.clone())
            .gap(4.0)
            .pin(Some(sx), Some(sy), None, None)
            .child(
                text(format!("{}  {}×{}", f.title, f.width as i32, f.height as i32))
                    .font(type_::mono_caption())
                    .color(if selected { accent } else { k.c.text_muted }),
            )
            .child(frame_box)
            .on_drag(move |s: &mut ShellState, drag: &mut rune::Drag, _tx: &mut rune::Tx| {
                apply_frame_drag(&mut s.canvas, &fid_drag, drag.phase, drag.dx, drag.dy);
            })
            .on_press(move |s: &mut ShellState| {
                s.canvas.selected_frame_id = Some(fid_sel.clone());
                s.canvas.selected_layer_id = None;
            });

        stage = stage.child(frame_wrap);
    }

    // Floating bottom tool pill
    let mut toolbar = row().key("dc-floating-toolbar")
        .px(6.0)
        .py(5.0)
        .gap(4.0)
        .radius(12.0)
        .fill(surface_bg)
        .border(1.0, k.c.border_base)
        .items_center();
    for (tool_id, label) in [
        ("select", "Select"),
        ("frame", "Frame"),
        ("text", "Text"),
        ("comment", "Comment"),
    ] {
        let active = cs.tool == tool_id;
        let tid = tool_id.to_string();
        toolbar = toolbar.child(
            el().key(format!("dc-tool-{tool_id}"))
                .role("button")
                .disabled(cs.read_only && tool_id != "select")
                .label(label)
                .px(10.0)
                .py(5.0)
                .radius(8.0)
                .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                .child(text(label).font(type_::mono_caption()).color(if active { k.c.text_base } else { k.c.text_muted }))
                .on_press(move |s: &mut ShellState| {
                    s.canvas.tool = tid.clone();
                    if tid == "frame" {
                        s.canvas.add_frame();
                        s.canvas.tool = "select".into();
                    }
                }),
        );
    }
    stage = stage.child(
        row().key("dc-toolbar-wrap")
            .w_full()
            .justify_center()
            .pin(Some(0.0), None, Some(0.0), Some(16.0))
            .child(toolbar),
    );

    // Right inspector
    let selected_frame = cs
        .selected_frame_id
        .as_deref()
        .and_then(|id| page.frames.iter().find(|f| f.id == id));

    let mut inspector = col().key("dc-inspector")
        .w(224.0)
        .h_full()
        .px(12.0)
        .py(10.0)
        .gap(10.0)
        .fill(surface_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(text("Inspector").font(rune::TextStyle::new(12.5, 600.0)).color(k.c.text_base));

    if let Some(fr) = selected_frame {
        let fid_w = fr.id.clone();
        let fid_h = fr.id.clone();
        let fid_del = fr.id.clone();
        inspector = inspector
            .child(
                col().key("dc-insp-meta")
                    .gap(4.0)
                    .child(text(fr.title.clone()).font(type_::body()).color(k.c.text_base))
                    .child(
                        text(format!("X {} · Y {}", fr.x as i32, fr.y as i32))
                            .font(type_::mono_caption())
                            .color(k.c.text_muted),
                    )
                    .child(
                        text(format!("W {} · H {}", fr.width as i32, fr.height as i32))
                            .font(type_::mono_caption())
                            .color(k.c.text_muted),
                    ),
            )
            .child(
                row().key("dc-insp-size-btns")
                    .gap(6.0)
                    .child(
                        el().key("dc-insp-w-plus")
                            .role("button")
                            .disabled(cs.read_only)
                            .label("Widen frame")
                            .px(8.0)
                            .py(4.0)
                            .radius(6.0)
                            .fill(k.c.layer_02)
                            .child(text("W +40").font(type_::mono_caption()).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                if let Some(pg) = s.canvas.active_page_mut() {
                                    if let Some(f) = pg.frames.iter_mut().find(|x| x.id == fid_w) {
                                        f.width = (f.width + 40.0).min(4096.0);
                                    }
                                }
                                s.canvas.persist_frame(&fid_w);
                            }),
                    )
                    .child(
                        el().key("dc-insp-h-plus")
                            .role("button")
                            .disabled(cs.read_only)
                            .label("Grow height")
                            .px(8.0)
                            .py(4.0)
                            .radius(6.0)
                            .fill(k.c.layer_02)
                            .child(text("H +40").font(type_::mono_caption()).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                if let Some(pg) = s.canvas.active_page_mut() {
                                    if let Some(f) = pg.frames.iter_mut().find(|x| x.id == fid_h) {
                                        f.height = (f.height + 40.0).min(16384.0);
                                    }
                                }
                                s.canvas.persist_frame(&fid_h);
                            }),
                    ),
            )
            .child(
                col().key("dc-insp-fills")
                    .gap(5.0)
                    .child(text("Surface fill").font(type_::mono_caption()).color(k.c.text_muted))
                    .child({
                        let mut swatches = row().key("dc-insp-swatches").gap(6.0);
                        for hex in ["#161616", "#1e1b2e", "#14221d", "#261a14", "#f5f5f5"] {
                            let fid_c = fr.id.clone();
                            let h = hex.to_string();
                            swatches = swatches.child(
                                el().key(format!("dc-sw-{hex}"))
                                    .role("button")
                                    .disabled(cs.read_only)
                                    .label(format!("Fill {hex}"))
                                    .size(22.0, 22.0)
                                    .radius(6.0)
                                    .fill(crate::theme::c(hex))
                                    .border(1.0, k.c.border_base)
                                    .on_press(move |s: &mut ShellState| {
                                        if s.canvas.active_work_id != "work-local" {
                                            crate::commands::send(crate::commands::ShellCommand::CanvasFill {
                                                work: s.canvas.active_work_id.clone(),
                                                frame: fid_c.clone(),
                                                color: h.clone(),
                                            });
                                        } else if let Some(pg) = s.canvas.active_page_mut() {
                                            if let Some(f) = pg.frames.iter_mut().find(|x| x.id == fid_c) {
                                                f.style = format!("background:{h}; border-radius:14px; padding:24px; gap:10px;");
                                            }
                                        }
                                    }),
                            );
                        }
                        swatches
                    }),
            )
            .child(
                el().key("dc-insp-delete")
                    .role("button")
                    .disabled(cs.read_only)
                    .label("Delete frame")
                    .px(10.0)
                    .py(5.0)
                    .radius(7.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base)
                    .child(text("Delete frame").font(type_::mono_caption()).color(accent))
                    .on_press(move |s: &mut ShellState| {
                        if s.canvas.active_work_id != "work-local" {
                            if let Some(page) = s.canvas.active_page() {
                                let payload = serde_json::json!({
                                    "workId": s.canvas.active_work_id, "pageId": page.id,
                                    "frames": [{"id": fid_del, "remove": true}],
                                });
                                crate::commands::send(crate::commands::ShellCommand::CanvasSaveLayout(payload));
                            }
                            return;
                        }
                        if let Some(pg) = s.canvas.active_page_mut() {
                            pg.frames.retain(|x| x.id != fid_del);
                        }
                        s.canvas.selected_frame_id = None;
                        s.canvas.selected_layer_id = None;
                    }),
            );
    } else {
        inspector = inspector.child(
            text("Select a frame on the canvas to inspect size, fill, and layers.")
                .font(type_::mono_caption())
                .color(k.c.text_faint),
        );
    }

    col().key("design-editor")
        .grow(1.0)
        .w_full()
        .h_full()
        .child(topbar)
        .child(
            row().key("dc-workspace")
                .grow(1.0)
                .w_full()
                .min_h(0.0)
                .child(left_panel)
                .child(stage)
                .child(inspector),
        )
        .into()
}
