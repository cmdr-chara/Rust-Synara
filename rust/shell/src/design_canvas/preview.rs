use super::*;

#[derive(Clone)]
pub(super) struct Selection {
    page: String,
    frame: String,
    layer: Option<String>,
}

impl CanvasEditorState {
    pub(crate) fn chat_selection(&self) -> Option<&str> {
        let page = self.active_page()?;
        let frame = self.selected_frame_id.as_deref()?;
        let dismissed = self.dismissed.get(&self.chat_id).is_some_and(|item| {
            item.page == page.id && item.frame == frame && item.layer == self.selected_layer_id
        });
        (!dismissed).then_some(frame)
    }

    pub(super) fn dismiss_selection(&mut self) {
        let (Some(page), Some(frame)) = (self.active_page(), self.selected_frame_id.as_ref())
        else {
            return;
        };
        let selection = Selection {
            page: page.id.clone(),
            frame: frame.clone(),
            layer: self.selected_layer_id.clone(),
        };
        self.dismissed.insert(self.chat_id.clone(), selection);
    }

    // Use the stage's laid-out bounds for auto-sized text and flex children.
    // On the first layout pass fall back to the declared position and size.
    pub(super) fn selection_geometry(&self, frame: &DesignFrame) -> [f64; 4] {
        let layer = self.selected_layer_id.as_deref();
        if let (Some(page), Some((fid, lid, rect))) = (self.active_page(), &self.measured_layer) {
            if fid == &frame.id && Some(lid.as_str()) == layer && rect[2] > 0.0 && rect[3] > 0.0 {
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
}

pub(super) fn tile(cs: &CanvasEditorState, frame: &DesignFrame, t: &crate::theme::Synara) -> El {
    let width = frame.width.max(1.0) as f32;
    let height = frame.height.max(1.0) as f32;
    let content = render_frame(frame, width, height, 1.0, t.card, t.foreground, None)
        .key(format!("dc-preview-box-{}", frame.id))
        .origin(0.0, 0.0);
    let tile = el()
        .key("canvas-selection-preview")
        .a11y_hidden()
        .size(40.0, 40.0)
        .clip_rounded(10.0)
        .fill(t.chip_fill)
        .center();
    if cs.selected_layer_id.is_some() {
        let [x, y, w, h] = cs.selection_geometry(frame).map(|v| v as f32);
        if w > 0.0 && h > 0.0 {
            let scale = (32.0 / w.max(h)).min(2.0);
            let left = 20.0 - (x + w * 0.5) * scale;
            let top = 20.0 - (y + h * 0.5) * scale;
            return tile.child(content.absolute(left, top).scale(scale));
        }
    }
    let scale = 38.0 / width.max(height);
    // Paint the one-point ring outside the clipped frame. An outline on the
    // clip itself is discarded by the native renderer.
    let ring = if t.card.luminance() > 0.5 {
        crate::theme::c("#dedddd")
    } else {
        crate::theme::c("#3e3e3e")
    };
    tile.child(
        el().size(width * scale + 2.0, height * scale + 2.0)
            .radius(7.0)
            .fill(ring)
            .center()
            .child(
                el().size(width * scale, height * scale)
                    .clip_rounded(6.0)
                    .child(content.absolute(0.0, 0.0).scale(scale)),
            ),
    )
}

#[test]
fn preview_scales_the_frame_and_centres_a_selected_child() {
    let mut cs = CanvasEditorState::default();
    cs.active_page_mut().unwrap().frames = vec![parse_frame(
        &serde_json::json!({
            "width":200, "height":100, "style":"background:#ff0000",
            "layers":{"roots":["blue"], "nodes":[{"id":"blue","type":"element","tag":"div",
                "attributes":{"style":"position:absolute;left:140px;top:30px;width:40px;height:40px;background:#0000ff"}}]}
        }),
        "demo".into(),
    )];
    cs.selected_frame_id = Some("demo".into());
    let sample = |cs: CanvasEditorState, x: usize| {
        let mut rt = rune::Runtime::new(
            cs,
            |cs: &CanvasEditorState, _: &mut rune::Cx<_>| {
                tile(
                    cs,
                    &cs.active_page().unwrap().frames[0],
                    &crate::theme::of(false),
                )
            },
            (40.0, 40.0),
            rune::Env::new(false, 1.0),
        );
        rt.frame(0.0);
        let pixels = rt
            .capture_subtree_pixels("canvas-selection-preview")
            .unwrap();
        let offset = (20 * pixels.size().0 as usize + x) * 4;
        pixels.rgba()[offset..offset + 3].to_vec()
    };
    assert_eq!(sample(cs.clone(), 20), [255, 0, 0]);
    assert_eq!(sample(cs.clone(), 31), [0, 0, 255]);
    assert_eq!(sample(cs.clone(), 0), [222, 221, 221]);
    cs.selected_layer_id = Some("blue".into());
    assert_eq!(sample(cs.clone(), 20), [0, 0, 255]);
    cs.dismiss_selection();
    assert_eq!(cs.chat_selection(), None);
    assert_eq!(cs.selected_layer_id.as_deref(), Some("blue"));
    cs.selected_layer_id = None;
    assert_eq!(cs.chat_selection(), Some("demo"));
}
