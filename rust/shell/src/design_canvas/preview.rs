use super::*;

impl CanvasEditorState {
    pub(super) fn chat_selection(&self) -> &[Item] {
        let Some(page) = self.active_page() else {
            return &[];
        };
        if self
            .dismissed
            .get(&self.chat_id)
            .is_some_and(|(id, items)| id == &page.id && items == &self.selection.items)
        {
            return &[];
        }
        &self.selection.items
    }

    pub(crate) fn chat_items(&self) -> Vec<Value> {
        self.chat_selection()
            .iter()
            .take(50)
            .map(|item| serde_json::json!({"frameId": item.frame, "layerId": item.layer}))
            .collect()
    }

    pub(super) fn dismiss_selection(&mut self) {
        if let Some(page) = self.active_page() {
            self.dismissed.insert(
                self.chat_id.clone(),
                (page.id.clone(), self.selection.items.clone()),
            );
        }
    }
}

pub(super) fn tile(cs: &CanvasEditorState, frame: &DesignFrame, t: &crate::theme::Synara) -> El {
    let tile = el()
        .key("canvas-selection-preview")
        .a11y_hidden()
        .size(40.0, 40.0)
        .clip_rounded(10.0)
        .fill(t.chip_fill)
        .center();
    let items = cs.chat_selection();
    if items.len() <= 1 {
        return tile.child(thumbnail(cs, frame, cs.selection.layer(), t, false));
    }
    let Some(page) = cs.active_page() else {
        return tile;
    };
    let mut stack = el().size(34.0, 32.0);
    for (i, item) in items.iter().take(3).enumerate() {
        let Some(frame) = page.frames.iter().find(|f| f.id == item.frame) else {
            continue;
        };
        stack = stack.child(
            el().key(format!("dc-preview-{i}"))
                .absolute(i as f32 * 5.0, i as f32 * 4.0)
                .size(24.0, 24.0)
                .clip_rounded(6.0)
                .fill(t.card)
                .border(1.0, t.border)
                .center()
                .child(thumbnail(cs, frame, item.layer.as_deref(), t, true)),
        );
    }
    tile.child(stack)
}

fn thumbnail(
    cs: &CanvasEditorState,
    frame: &DesignFrame,
    layer: Option<&str>,
    t: &crate::theme::Synara,
    stacked: bool,
) -> El {
    let width = frame.width.max(1.0) as f32;
    let height = frame.height.max(1.0) as f32;
    let content = render_frame(frame, width, height, 1.0, t.card, t.foreground, false)
        .key(format!(
            "dc-preview-box-{}-{}",
            frame.id,
            layer.unwrap_or_default()
        ))
        .origin(0.0, 0.0);
    let size = if stacked { 22.0 } else { 40.0 };
    let tile = el()
        .size(size, size)
        .clip_rounded(if stacked { 5.0 } else { 10.0 })
        .center();
    if layer.is_some() {
        let [x, y, w, h] = cs.geometry_for(frame, layer).map(|v| v as f32);
        if w > 0.0 && h > 0.0 {
            let fit = if stacked { 18.0 } else { 32.0 };
            let scale = (fit / w.max(h)).min(2.0);
            let left = size * 0.5 - (x + w * 0.5) * scale;
            let top = size * 0.5 - (y + h * 0.5) * scale;
            return tile.child(content.absolute(left, top).scale(scale));
        }
    }
    let scale = (if stacked { 18.0 } else { 38.0 }) / width.max(height);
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
    cs.selection.set(Some(Item::new("demo", None)));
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
    cs.selection.set(Some(Item::new("demo", Some("blue"))));
    assert_eq!(sample(cs.clone(), 20), [0, 0, 255]);
    cs.dismiss_selection();
    assert!(cs.chat_items().is_empty());
    assert_eq!(cs.selection.layer(), Some("blue"));
    cs.selection.set(Some(Item::new("demo", None)));
    assert_eq!(cs.chat_items()[0]["frameId"], "demo");
}

#[test]
fn stacked_previews_follow_selection_order_and_chat_limits() {
    use serde_json::json;
    let mut cs = CanvasEditorState::default();
    let colors = ["#ff0000", "#00ff00", "#0000ff", "#000000"];
    cs.pages[0].frames = (0..51)
        .map(|i| {
            parse_frame(
                &json!({"width":80,"height":80,"style":format!("background:{}", colors[i%4])}),
                format!("f{i}"),
            )
        })
        .collect();
    cs.pick_row(Item::new("f0", None), Default::default());
    cs.pick_row(
        Item::new("f3", None),
        rune::Mods {
            shift: true,
            ..Default::default()
        },
    );
    assert_eq!(cs.chat_items().len(), 4);
    let mut rt = rune::Runtime::new(
        cs.clone(),
        |cs: &CanvasEditorState, _: &mut rune::Cx<_>| {
            tile(cs, &cs.pages[0].frames[0], &crate::theme::of(false))
        },
        (40.0, 40.0),
        rune::Env::new(false, 1.0),
    );
    rt.frame(0.0);
    let pixels = rt
        .capture_subtree_pixels("canvas-selection-preview")
        .unwrap();
    let rgba = pixels.rgba();
    for (x, color) in [(7, [255, 0, 0]), (12, [0, 255, 0]), (25, [0, 0, 255])] {
        let pos = (18 * pixels.size().0 as usize + x) * 4;
        assert_eq!(rgba[pos..pos + 3], color, "stack x={x}");
    }
    cs.dismiss_selection();
    assert!(cs.chat_items().is_empty());
    assert_eq!(cs.selection.items.len(), 4);
    cs.pick_row(
        Item::new("f1", None),
        rune::Mods {
            cmd: true,
            ..Default::default()
        },
    );
    assert_eq!(cs.chat_items()[1], json!({"frameId":"f2","layerId":null}));
    cs.select_siblings(true);
    assert_eq!(cs.chat_items().len(), 48);
    cs.select_siblings(false);
    assert_eq!(cs.selection.items.len(), 51);
    assert_eq!(cs.chat_items().len(), 50);
    assert_eq!(cs.chat_items()[49]["frameId"], "f49");
    cs.pages[0].frames.truncate(2);
    cs.selection.sync(&cs.pages[0].frames, false);
    assert_eq!(cs.chat_items().len(), 2);
}
