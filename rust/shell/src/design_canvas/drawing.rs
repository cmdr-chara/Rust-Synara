use super::*;
use rune::Phase;

#[derive(Clone, Copy, Debug)]
pub(super) struct Drawing {
    start: [f64; 2],
    end: [f64; 2],
    mods: rune::Mods,
}

impl Drawing {
    fn bounds(&self) -> [f64; 4] {
        let [x, y] = self.start;
        let mut dx = self.end[0] - x;
        let mut dy = self.end[1] - y;
        if self.mods.shift {
            let side = dx.abs().max(dy.abs());
            dx = side.copysign(dx);
            dy = side.copysign(dy);
        }
        if self.mods.alt {
            [x - dx.abs(), y - dy.abs(), 2.0 * dx.abs(), 2.0 * dy.abs()]
        } else {
            [x + dx.min(0.0), y + dy.min(0.0), dx.abs(), dy.abs()]
        }
    }

    fn world_rect(self, camera: &DesignViewport) -> [f64; 4] {
        let [x, y, w, h] = self.bounds();
        let zoom = camera.zoom;
        // A click places a 100-unit square centered on the pointer at any zoom.
        if (self.end[0] - self.start[0]).abs() < 4.0 && (self.end[1] - self.start[1]).abs() < 4.0 {
            [
                (self.start[0] - camera.x) / zoom - 50.0,
                (self.start[1] - camera.y) / zoom - 50.0,
                100.0,
                100.0,
            ]
        } else {
            [
                (x - camera.x) / zoom,
                (y - camera.y) / zoom,
                w / zoom,
                h / zoom,
            ]
        }
    }

    pub(super) fn preview(&self, accent: Color) -> El {
        let [x, y, w, h] = self.bounds().map(|v| v as f32);
        el().key("dc-draw-preview")
            .pin(Some(x), Some(y), None, None)
            .size(w, h)
            .fill(crate::theme::c("#ffffff").alpha(0.45))
            .border(1.0, accent)
    }
}

impl CanvasEditorState {
    pub(super) fn set_tool(&mut self, tool: &str) {
        self.cancel_frame_drag();
        self.inspector.resize = None;
        self.drawing = None;
        self.selection.marquee = None;
        self.tool = tool.into();
    }

    pub(super) fn stage_drag(&mut self, drag: &rune::Drag, mods: rune::Mods) {
        if drag.cancelled() {
            self.drawing = None;
            if let Some((x, y)) = self.drag_pan_origin.take() {
                if let Some(page) = self.active_page_mut() {
                    page.viewport.x = x;
                    page.viewport.y = y;
                }
            }
            return;
        }
        if self.space_held || !matches!(self.tool.as_str(), "frame" | "rectangle" | "text") {
            if self.space_held || self.tool == "hand" {
                apply_stage_pan(self, drag.phase, drag.dx, drag.dy);
            }
            return;
        }
        if self.read_only {
            return;
        }
        let point = [drag.x as f64, drag.y as f64];
        if let Some(drawing) = &mut self.drawing {
            drawing.mods = mods;
        }
        self.draw_at(drag.phase, point);
    }

    fn draw_at(&mut self, phase: Phase, point: [f64; 2]) {
        match phase {
            Phase::Down => {
                self.drawing = Some(Drawing {
                    start: point,
                    end: point,
                    mods: Default::default(),
                });
            }
            Phase::Move => {
                if let Some(drawing) = &mut self.drawing {
                    drawing.end = point;
                }
            }
            Phase::Up => {
                let Some(mut drawing) = self.drawing.take() else {
                    return;
                };
                if self.read_only {
                    return;
                }
                drawing.end = point;
                self.commit_drawing(drawing);
                self.record_preview();
                self.set_tool("select");
            }
        }
    }

    fn commit_drawing(&mut self, drawing: Drawing) {
        let Some(page) = self.active_page() else {
            return;
        };
        let camera = &page.viewport;
        let origin_x = (drawing.start[0] - camera.x) / camera.zoom;
        let origin_y = (drawing.start[1] - camera.y) / camera.zoom;
        // Hit-test the press point, even for reversed drags ending outside a frame.
        let parent = page.frames.iter().rev().find(|f| {
            !f.hidden
                && !f.locked
                && (f.x..=f.x + f.width).contains(&origin_x)
                && (f.y..=f.y + f.height).contains(&origin_y)
        });
        let [mut x, mut y, mut width, mut height] = drawing.world_rect(camera);
        let round = |v: f64| (v + 0.5).floor();
        let text = self.tool == "text";
        let text_style =
            "margin:0;font-size:16px;line-height:1.4;color:#111111;white-space:pre-wrap";
        if text {
            x = origin_x;
            y = origin_y;
        }
        if let Some(frame) = parent {
            let left = round(x - frame.x);
            let top = round(y - frame.y);
            let position = format!("position:absolute;left:{left}px;top:{top}px;");
            let (tag, style) = if text {
                ("p", format!("{position}{text_style}"))
            } else {
                let fill = if self.tool == "rectangle" {
                    "#d9d9d9"
                } else {
                    "#ffffff"
                };
                (
                    "div",
                    format!(
                        "{position}width:{}px;height:{}px;background:{fill}",
                        round(width),
                        round(height)
                    ),
                )
            };
            let id = frame.id.clone();
            self.insert_layer(id, tag, style);
            return;
        }
        x = round(x);
        y = round(y);
        width = round(width).clamp(16.0, 4096.0);
        height = round(height).clamp(16.0, 16384.0);
        let title = format!("Frame {}", page.frames.len() + 1);
        let style = "background:#ffffff";
        let html = if text {
            width = 240.0;
            height = 48.0;
            format!("<p style='{text_style};padding:8px'>Text</p>")
        } else {
            String::new()
        };
        if self.can_persist() {
            let payload = serde_json::json!({
                "workId":self.active_work_id,"pageId":page.id,"title":title,"style":style,
                "html":html, "x":x, "y":y,"width":width as i64,"height":height as i64,
            });
            self.flush_viewport();
            crate::commands::send(crate::commands::ShellCommand::CanvasPutFrame(payload));
            return;
        }
        self.next_id += 1;
        let id = format!("frame-{}", self.next_id);
        let mut layers = DesignLayerTree::default();
        if !html.is_empty() {
            let text_id = format!("{id}-text");
            layers.roots.push(text_id.clone());
            layers.nodes.push(DesignLayer::Text {
                id: text_id,
                text: "Text".into(),
            });
        }
        if let Some(page) = self.active_page_mut() {
            page.frames.push(DesignFrame {
                id: id.clone(),
                title,
                x,
                y,
                width,
                height,
                revision: 1,
                style: style.into(),
                layers,
                hidden: false,
                locked: false,
            });
        }
        self.selection.set(Some(Item { frame: id, layer: None }));
    }

    fn insert_layer(&mut self, frame_id: String, tag: &str, style: String) {
        let is_text = tag == "p";
        if self.can_persist() {
            let body = if is_text { "Text" } else { "" };
            let html = format!("<{tag} style='{style}'>{body}</{tag}>");
            self.flush_viewport();
            self.edit_layer(
                &frame_id,
                serde_json::json!({"type":"insert_html", "html":html}),
            );
            return;
        }
        let id = format!("layer-{}", uuid::Uuid::new_v4());
        let Some(frame) = self
            .active_page_mut()
            .and_then(|p| p.frames.iter_mut().find(|f| f.id == frame_id))
        else {
            return;
        };
        let mut children = Vec::new();
        if is_text {
            let child = format!("{id}-text");
            children.push(child.clone());
            frame.layers.nodes.push(DesignLayer::Text {
                id: child,
                text: "Text".into(),
            });
        }
        frame.layers.roots.push(id.clone());
        frame.layers.nodes.push(DesignLayer::Element {
            id: id.clone(),
            tag: tag.into(),
            style,
            children,
        });
        self.selection.set(Some(Item { frame: frame_id, layer: Some(id) }));
    }

    pub(super) fn edit_layer(&self, frame: &str, operation: Value) {
        crate::commands::send(crate::commands::ShellCommand::CanvasEditLayers(
            serde_json::json!({
                "workId":self.active_work_id,"frameId":frame,"mutationId":uuid::Uuid::new_v4().to_string(),
                "operations":[operation]
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reverse_draw_supports_square_and_center() {
        let mut drawing = Drawing { start: [50.,60.], end: [30.,70.], mods: Default::default() };
        drawing.mods.shift = true;
        assert_eq!(drawing.bounds(), [30.,60.,20.,20.]);
        drawing.mods.alt = true;
        assert_eq!(drawing.bounds(), [30.,40.,40.,40.]);
        drawing.mods.shift = false;
        assert_eq!(drawing.bounds(), [30.,50.,40.,20.]);
    }

    use super::*;

    #[test]
    fn drag_preview_uses_release_point_and_camera_in_both_directions() {
        let mut cs = CanvasEditorState::default();
        cs.active_page_mut().unwrap().frames.clear();
        cs.active_page_mut().unwrap().viewport = DesignViewport {
            x: 400.0,
            y: 300.0,
            zoom: 2.0,
        };
        let before = cs.active_page().unwrap().frames.len();
        cs.set_tool("frame");
        cs.draw_at(Phase::Down, [500.0, 400.0]);
        cs.draw_at(Phase::Move, [20.0, 25.0]);
        assert_eq!(cs.drawing.unwrap().bounds(), [20.0, 25.0, 480.0, 375.0]);
        assert_eq!(cs.active_page().unwrap().frames.len(), before);
        cs.draw_at(Phase::Up, [100.0, 160.0]);
        let frame = cs.active_page().unwrap().frames.last().unwrap();
        assert_eq!(
            [frame.x, frame.y, frame.width, frame.height],
            [-150.0, -70.0, 200.0, 120.0]
        );
        assert!(frame.layers.nodes.is_empty());
        assert_eq!(cs.tool, "select");
        for tool in ["rectangle", "text"] {
            cs.set_tool(tool);
            cs.draw_at(Phase::Down, [400.0, 300.0]);
            cs.draw_at(Phase::Up, [401.0, 302.0]);
        }
        let page = cs.active_page().unwrap();
        assert_eq!(page.frames.len(), 1);
        let frame = &page.frames[0];
        assert_eq!(frame.layers.roots.len(), 2);
        let DesignLayer::Element { style, .. } = &frame.layers.nodes[0] else {
            panic!()
        };
        assert_eq!(
            style,
            "position:absolute;left:100px;top:20px;width:100px;height:100px;background:#d9d9d9"
        );
        assert_eq!(frame.child_text(&frame.layers.roots[1]).unwrap().1, "Text");
        cs.set_tool("frame");
        cs.draw_at(Phase::Down, [600.0, 500.0]);
        cs.draw_at(Phase::Up, [601.0, 502.0]);
        let frame = cs.active_page().unwrap().frames.last().unwrap();
        assert_eq!(
            [frame.x, frame.y, frame.width, frame.height],
            [50.0, 50.0, 100.0, 100.0]
        );
        cs.set_tool("frame");
        cs.draw_at(Phase::Down, [0.0, 0.0]);
        cs.set_tool("select");
        cs.draw_at(Phase::Up, [500.0, 400.0]);
        assert_eq!(cs.active_page().unwrap().frames.len(), before + 2);
    }
}
