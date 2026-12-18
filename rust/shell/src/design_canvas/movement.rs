use super::*;
use rune::Phase;
use serde_json::json;

// Keep the document intact until release (Preview) or the layout reply (Alto).
// Derive each preview from the original positions, even after reversing a drag.
#[derive(Clone)]
pub(crate) struct FrameDrag {
    pressed: String,
    frames: Vec<DesignFrame>,
    moving: bool,
    saving: bool,
}

impl FrameDrag {
    pub(super) fn in_motion(&self) -> bool {
        self.moving && !self.saving
    }

    pub(super) fn preview(&self, frame: &DesignFrame) -> Option<&DesignFrame> {
        self.frames.iter().find(|f| f.id == frame.id)
    }
}

impl CanvasEditorState {
    pub(super) fn cancel_frame_drag(&mut self) -> bool {
        self.drag_frame_origin
            .take_if(|drag| !drag.saving)
            .is_some()
    }

    fn begin_frame_drag(&mut self, id: &str) {
        if self.drag_frame_origin.is_some() {
            return;
        }
        if !self.selection.contains(id, None) {
            self.selection.set(Some(Item::new(id, None)));
        }
        let Some(page) = self.active_page() else {
            return;
        };
        let frames: Vec<_> = page
            .frames
            .iter()
            .filter(|f| !f.locked && !f.hidden && self.selection.contains(&f.id, None))
            .cloned()
            .collect();
        if self.read_only || !frames.iter().any(|f| f.id == id) {
            return;
        }
        if self.can_persist() && frames.len() > 48 {
            self.status_msg = "Select up to 48 frames to move together.".into();
            return;
        }
        self.drag_frame_origin = Some(FrameDrag {
            pressed: id.to_owned(),
            frames,
            moving: false,
            saving: false,
        });
    }

    fn finish_frame_drag(&mut self, mut drag: FrameDrag) {
        if !drag.moving {
            self.selection.set(Some(Item::new(&drag.pressed, None)));
            return;
        }
        let Some(page) = self.active_page() else {
            return;
        };
        drag.frames.retain(|moved| {
            page.frames
                .iter()
                .any(|f| f.id == moved.id && (f.x, f.y) != (moved.x, moved.y))
        });
        if drag.frames.is_empty() {
            return;
        }
        if self.can_persist() {
            let patches: Vec<_> = drag
                .frames
                .iter()
                .map(|f| json!({"id": f.id, "x": f.x, "y": f.y}))
                .collect();
            let payload = json!({
                "workId": self.active_work_id, "pageId": page.id, "frames": patches,
                "expectedUpdatedAt": self.history.updated_at(),
            });
            drag.saving = true;
            self.drag_frame_origin = Some(drag);
            crate::commands::send(crate::commands::ShellCommand::CanvasSaveLayout(payload));
        } else {
            for frame in &mut self.pages[self.active_page_idx].frames {
                if let Some(moved) = drag.preview(frame) {
                    (frame.x, frame.y) = (moved.x, moved.y);
                }
            }
            self.record_preview();
        }
    }
}

pub fn apply_frame_drag(cs: &mut CanvasEditorState, id: &str, phase: Phase, dx: f32, dy: f32) {
    cs.move_frames(id, phase, dx, dy, false);
}

impl CanvasEditorState {
    pub(super) fn move_frames(
        &mut self,
        id: &str,
        phase: Phase,
        mut dx: f32,
        mut dy: f32,
        shift: bool,
    ) {
        if phase == Phase::Down {
            self.begin_frame_drag(id);
            return;
        }
        let Some(drag) = self.drag_frame_origin.as_mut() else {
            return;
        };
        if drag.saving || drag.pressed != id {
            return;
        }
        drag.moving |= dx.hypot(dy) >= 5.0;
        if drag.moving {
            if shift {
                if dx.abs() >= dy.abs() {
                    dy = 0.0;
                } else {
                    dx = 0.0;
                }
            }
            let page = &self.pages[self.active_page_idx];
            let zoom = page.viewport.zoom.max(DESIGN_CANVAS_MIN_ZOOM);
            for moved in &mut drag.frames {
                if let Some(origin) = page.frames.iter().find(|f| f.id == moved.id) {
                    // Math.round in Chromium rounds negative ties toward positive infinity.
                    moved.x = (origin.x + f64::from(dx) / zoom + 0.5).floor();
                    moved.y = (origin.y + f64::from(dy) / zoom + 0.5).floor();
                }
            }
        }
        if phase == Phase::Up {
            if let Some(drag) = self.drag_frame_origin.take() {
                self.finish_frame_drag(drag);
            }
        }
    }
}

#[test]
fn persisted_group_survives_camera_ack_and_rejects_oversized_selection() {
    let mut cs = CanvasEditorState::default();
    let frames: Vec<_> = (0..49)
        .map(|i| json!({"id": format!("frame-{i}"), "x": i, "y":0}))
        .collect();
    let mut document = json!({"work":{"id":"work","pages":[{"id":"page","frames":frames}]}});
    document["work"]["assets"] = json!([{"id":"asset","sha256":"test-hash"}]);
    document["work"]["pages"][0]["frames"][1]["layers"] = json!({
        "roots":["photo"],"nodes":[{"id":"photo","type":"element","tag":"img","attributes":{"src":"synara-asset:asset"}}]
    });
    cs.load_document(&document);
    cs.select_siblings(false);
    cs.begin_frame_drag("frame-1");
    assert!(cs.drag_frame_origin.is_none());
    cs.selection.items.pop();
    cs.begin_frame_drag("frame-1");
    document["work"]["pages"][0]["viewport"] = json!({"x":4,"y":6,"zoom":1.0});
    cs.load_document(&document);
    assert_eq!(cs.drag_frame_origin.as_ref().unwrap().frames.len(), 48);
    document["work"]["pages"][0]["frames"][1]["locked"] = json!(true);
    cs.load_document(&document);
    assert!(cs.drag_frame_origin.is_none());
}

#[test]
fn axis_lock_uses_screen_threshold_and_excludes_locked_and_hidden_frames() {
    let mut cs = CanvasEditorState::default();
    let page = &mut cs.pages[0];
    page.viewport.zoom = 2.0;
    page.frames[1].locked = true;
    let mut hidden = page.frames[0].clone();
    hidden.id = "hidden".into();
    hidden.hidden = true;
    page.frames.push(hidden);
    let before = page.frames.clone();
    cs.selection.items = before.iter().map(|f| Item::new(&f.id, None)).collect();
    cs.move_frames("frame-hero", Phase::Down, 0., 0., false);
    cs.move_frames("frame-hero", Phase::Up, 3., 4., true);
    assert_eq!(cs.pages[0].frames[0].x, before[0].x);
    assert_eq!(cs.pages[0].frames[0].y, before[0].y + 2.);
    assert_eq!(cs.pages[0].frames[1..], before[1..]);
}

#[test]
fn group_drag_commits_once_and_cancels_without_changing_the_document() {
    let mut cs = CanvasEditorState::default();
    cs.pages[0].viewport.zoom = 2.;
    let before = cs.pages[0].frames.clone();
    cs.select_siblings(false);
    let drag =
        |cs: &mut CanvasEditorState, phase, x, y| apply_frame_drag(cs, "frame-hero", phase, x, y);
    drag(&mut cs, Phase::Down, 0., 0.);
    drag(&mut cs, Phase::Move, 80., -41.);
    for f in &before {
        let moved = cs.display_frame(f);
        assert_eq!((moved.x, moved.y), (f.x + 40., f.y - 20.));
    }
    assert!(cs.cancel_frame_drag());
    assert_eq!(cs.pages[0].frames, before);
    assert!(!cs.can_replay(false));
    drag(&mut cs, Phase::Down, 0., 0.);
    drag(&mut cs, Phase::Move, 12., 10.);
    drag(&mut cs, Phase::Up, -60., 22.);
    let after = cs.pages[0].frames.clone();
    assert_eq!(cs.selection.items.len(), 2);
    for (old, new) in before.iter().zip(&after) {
        assert_eq!((new.x, new.y), (old.x - 30., old.y + 11.));
    }
    cs.replay(false);
    assert_eq!(cs.pages[0].frames, before);
    assert!(!cs.can_replay(false));
    cs.replay(true);
    assert_eq!(cs.pages[0].frames, after);
    drag(&mut cs, Phase::Down, 0., 0.);
    drag(&mut cs, Phase::Up, 3., 2.);
    assert_eq!(cs.selection.items.len(), 1);
    assert_eq!(cs.pages[0].frames, after);
}
