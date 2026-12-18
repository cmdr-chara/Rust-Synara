use super::*;
use serde_json::json;

#[derive(Clone, Default)]
pub(super) struct Editor {
    target: Option<(String, Option<String>, &'static str)>,
    input: rune::TextEdit,
    pub(super) resize: Option<DesignFrame>,
}

impl DesignFrame {
    pub(super) fn layer_name(&self, id: &str, tag: &str) -> String {
        if let Some(name) = self.layers.names.get(id) {
            return name.clone();
        }
        if let Some((_, body)) = self.child_text(id) {
            let text = body.trim();
            if text.encode_utf16().count() > 120 {
                let mut units = 0;
                let prefix: String = text
                    .chars()
                    .take_while(|ch| {
                        units += ch.len_utf16();
                        units <= 119
                    })
                    .collect();
                return format!("{}…", prefix.trim_end());
            }
            if !text.is_empty() {
                return text.into();
            }
        }
        match tag {
            "div" => "Frame",
            "p" => "Paragraph",
            "span" => "Text",
            "img" => "Image",
            "svg" => "SVG",
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "Heading",
            "ul" | "ol" => "List",
            "li" => "Item",
            "a" => "Link",
            "button" => "Button",
            "section" => "Section",
            "header" => "Header",
            "footer" => "Footer",
            "nav" => "Nav",
            "main" => "Main",
            "aside" => "Aside",
            "article" => "Article",
            "input" => "Input",
            "table" => "Table",
            _ => tag,
        }
        .into()
    }

    pub(super) fn child_text(&self, id: &str) -> Option<(&str, &str)> {
        let DesignLayer::Element { children, .. } =
            self.layers.nodes.iter().find(|n| n.id() == id)?
        else {
            return None;
        };
        self.layers.nodes.iter().find_map(|node| match node {
            DesignLayer::Text { id, text } if children.first() == Some(id) => {
                Some((id.as_str(), text.as_str()))
            }
            _ => None,
        })
    }

    pub(super) fn geometry(&self, layer: Option<&str>) -> [f64; 4] {
        if let Some(id) = layer {
            if let Some(DesignLayer::Element { style, .. }) =
                self.layers.nodes.iter().find(|n| n.id() == id)
            {
                let css = parse_inline_style(style);
                let text_width = self
                    .child_text(id)
                    .map_or(30.0, |(_, body)| body.chars().count() as f32 * 7.5);
                return [
                    css.left.unwrap_or(0.0),
                    css.top.unwrap_or(0.0),
                    css.width.unwrap_or(text_width),
                    css.height.unwrap_or(22.0),
                ]
                .map(f64::from);
            }
        }
        [self.x, self.y, self.width, self.height]
    }
}

impl CanvasEditorState {
    pub fn select_created(&mut self, frame_id: String, layer: Option<String>, tx: &mut rune::Tx) {
        let Some(page) = self.active_page() else {
            return;
        };
        let Some(frame) = page.frames.iter().find(|f| f.id == frame_id) else {
            return;
        };
        let text_layer = layer
            .as_ref()
            .or_else(|| frame.layers.roots.first())
            .and_then(|id| {
                frame
                    .child_text(id)
                    .map(|(_, body)| (id.clone(), body.to_owned()))
            });
        self.status_msg = "Saved".into();
        let layer = text_layer.as_ref().map(|(id, _)| id.clone()).or(layer);
        self.selection.set(Some(Item {
            frame: frame_id,
            layer,
        }));
        if let Some((_, body)) = text_layer {
            self.begin_edit("Text", body, tx);
        }
    }

    pub(super) fn edit_selected_text(&mut self, tx: &mut rune::Tx) -> bool {
        let Some(item) = self.selection.single() else {
            return false;
        };
        let Some(id) = item.layer.as_deref() else {
            return false;
        };
        let Some(frame) = self
            .active_page()
            .and_then(|p| p.frames.iter().find(|f| f.id == item.frame && !f.locked))
        else {
            return false;
        };
        let Some((_, body)) = frame.child_text(id) else {
            return false;
        };
        if !frame.layers.selectable(id) || self.ui_hidden || self.stage_size[0] == 0.0 {
            return false;
        }
        self.begin_edit("Text", body.to_owned(), tx);
        true
    }

    pub(super) fn begin_edit(&mut self, key: &'static str, value: String, tx: &mut rune::Tx) {
        let Some(item) = self.selection.single() else {
            return;
        };
        let mut input = rune::TextEdit::new(value);
        input.set_selection(0, input.text.len());
        self.inspector = Editor {
            target: Some((item.frame.clone(), item.layer.clone(), key)),
            input,
            resize: None,
        };
        tx.focus_when_shown("dc-edit", true);
    }

    fn finish_edit(&mut self) {
        let Some((id, layer, field)) = self.inspector.target.take() else {
            return;
        };
        if self.read_only {
            return;
        }
        let value = self.inspector.input.text.clone();
        if field == "Name" {
            let trimmed = value.trim();
            if !trimmed.is_empty() && trimmed.encode_utf16().count() <= 120 {
                self.edit_items(
                    vec![Item { frame: id, layer }],
                    edits::Edit::Rename(trimmed.to_owned()),
                );
            }
            return;
        }
        let persistent = self.can_persist();
        let Some(frame) = self
            .active_page_mut()
            .and_then(|p| p.frames.iter_mut().find(|f| f.id == id && !f.locked))
        else {
            return;
        };
        if layer.as_deref().is_some_and(|id| !frame.layers.selectable(id)) {
            return;
        }
        if field == "Text" {
            let Some((node, old)) = layer.as_deref().and_then(|l| frame.child_text(l)) else {
                return;
            };
            if old == value {
                return;
            }
            let node = node.to_owned();
            if persistent {
                self.edit_layer(&id, json!({"type":"set_text", "nodeId":node, "text":value}));
            } else if let Some(DesignLayer::Text { text, .. }) =
                frame.layers.nodes.iter_mut().find(|n| n.id() == node)
            {
                *text = value;
                self.record_preview();
            }
            return;
        }
        let numeric = value.trim().parse::<f64>().ok().filter(|v| v.is_finite());
        if layer.is_none() && matches!(field, "X" | "Y" | "W" | "H") {
            let Some(number) = numeric.map(f64::round) else {
                return;
            };
            match field {
                "X" => frame.x = number,
                "Y" => frame.y = number,
                "W" => frame.width = number.clamp(16.0, 4096.0),
                "H" => frame.height = number.clamp(16.0, 16384.0),
                _ => unreachable!(),
            }
            self.persist_frame(&id);
            return;
        }
        let style = frame.styles(layer.as_deref());
        let Some((property, css)) = style_value(field, &value, numeric, style) else {
            return;
        };
        self.apply_styles(&id, layer, json!({(property):css}));
    }

    pub(super) fn apply_styles(&mut self, id: &str, layer: Option<String>, styles: Value) {
        if self.read_only {
            return;
        }
        let persistent = self.can_persist();
        let Some(frame) = self
            .active_page_mut()
            .and_then(|p| p.frames.iter_mut().find(|f| f.id == id && !f.locked))
        else {
            return;
        };
        if layer.as_deref().is_some_and(|id| !frame.layers.selectable(id)) {
            return;
        }
        if persistent {
            let operation = match layer {
                Some(node) => json!({"type":"set_styles","nodeId":node,"styles":styles}),
                None => json!({"type":"set_frame_styles","styles":styles}),
            };
            self.edit_layer(id, operation);
        } else {
            frame.patch_styles(layer.as_deref(), &styles);
            self.record_preview();
        }
    }

    pub(super) fn display_frame<'a>(&'a self, frame: &'a DesignFrame) -> &'a DesignFrame {
        if let Some(moved) = self
            .drag_frame_origin
            .as_ref()
            .and_then(|drag| drag.preview(frame))
        {
            return moved;
        }
        self.inspector
            .resize
            .as_ref()
            .filter(|f| f.id == frame.id)
            .unwrap_or(frame)
    }
}

impl DesignFrame {
    pub(super) fn patch_styles(&mut self, layer: Option<&str>, styles: &Value) {
        let style = match layer {
            Some(node) => {
                let Some(DesignLayer::Element { style, .. }) =
                    self.layers.nodes.iter_mut().find(|n| n.id() == node)
                else {
                    return;
                };
                style
            }
            None => &mut self.style,
        };
        let Some(patch) = styles.as_object() else {
            return;
        };
        let mut declarations: Vec<_> = style
            .split(';')
            .filter(|entry| {
                entry
                    .split_once(':')
                    .is_some_and(|(key, _)| !patch.contains_key(&key.trim().to_ascii_lowercase()))
            })
            .map(str::to_owned)
            .collect();
        declarations.extend(
            patch
                .iter()
                .filter_map(|(key, value)| Some(format!("{key}:{}", value.as_str()?))),
        );
        *style = declarations.join(";");
    }

    pub(super) fn styles(&self, layer: Option<&str>) -> &str {
        layer
            .and_then(|id| {
                self.layers.nodes.iter().find_map(|n| match n {
                    DesignLayer::Element {
                        id: node, style, ..
                    } if node == id => Some(style.as_str()),
                    _ => None,
                })
            })
            .unwrap_or(&self.style)
    }
}

fn style_value(
    field: &str,
    value: &str,
    number: Option<f64>,
    style: &str,
) -> Option<(&'static str, String)> {
    let pixels = |v: f64| format!("{}px", v.round());
    Some(match field {
        "X" => ("left", pixels(number?)),
        "Y" => ("top", pixels(number?)),
        "W" => ("width", pixels(number?.clamp(1.0, 4096.0))),
        "H" => ("height", pixels(number?.clamp(1.0, 16384.0))),
        "Radius" => ("border-radius", pixels(number?.clamp(0.0, 999.0))),
        "Padding" => ("padding", pixels(number?.clamp(0.0, 4096.0))),
        "Gap" => ("gap", pixels(number?.clamp(0.0, 4096.0))),
        "Border" => (
            "border",
            format!("{} solid #000000", pixels(number?.clamp(0.0, 128.0))),
        ),
        "Shadow" | "Inner shadow" | "Blur" => effects::edit(field, number?, style),
        _ if color_filters::function(field).is_some() => effects::edit(field, number?, style),
        "Opacity" => ("opacity", (number?.clamp(0.0, 100.0) / 100.0).to_string()),
        "Size" => ("font-size", pixels(number?.clamp(1.0, 512.0))),
        "Weight" => ("font-weight", number?.round().clamp(1., 1000.).to_string()),
        "Line height" => ("line-height", format!("{}px", number?.clamp(0., 4096.))),
        "Letter spacing" => ("letter-spacing", format!("{}px", number?.clamp(-512., 512.))),
        "Fill" | "Color" => {
            let hex = value.trim().trim_start_matches('#');
            if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let property = if field == "Color" {
                "color"
            } else {
                "background"
            };
            (property, format!("#{hex}"))
        }
        _ => return None,
    })
}

fn field(
    cs: &CanvasEditorState,
    frame: &DesignFrame,
    label: &'static str,
    value: String,
    k: &Kit,
) -> El {
    let editing = cs
        .inspector
        .target
        .as_ref()
        .is_some_and(|(id, layer, key)| {
            id == &frame.id && layer.as_deref() == cs.selection.layer() && *key == label
        });
    let control = row()
        .key(format!("dc-field-{label}"))
        .grow(1.0)
        .min_w(0.0)
        .h(24.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .radius(6.0)
        .fill(k.c.layer_02)
        .child(text(label).font(type_::ui_sm()).color(k.c.text_muted));
    let control = if matches!(label, "Fill" | "Color") {
        control.child(
            el().size(15.0, 15.0)
                .radius(4.0)
                .fill(crate::theme::c(&format!("#{value}")))
                .border(1.0, k.c.border_base),
        )
    } else {
        control
    };
    if editing {
        return control.child(
            rune::text_input(&cs.inspector.input, type_::body())
                .key("dc-edit")
                .label(label)
                .grow(1.0)
                .min_w(0.0)
                .color(k.c.text_base)
                .on_edit(|s: &mut ShellState| &mut s.canvas.inspector.input)
                .on_input_key(|s: &mut ShellState, ev: &rune::KeyEvent, tx| {
                    if ev.key == rune::Key::Tab
                        && s.canvas
                            .inspector
                            .target
                            .as_ref()
                            .is_some_and(|(_, _, key)| *key == "Name")
                    {
                        s.canvas.finish_edit();
                        s.canvas.next_name(ev.mods.shift, tx);
                        return true;
                    }
                    if ev.key == rune::Key::Escape {
                        s.canvas.inspector.target = None;
                        tx.blur();
                        return true;
                    }
                    false
                })
                .on_focus_change(|s: &mut ShellState, focused, _| {
                    if !focused {
                        s.canvas.finish_edit();
                    }
                })
                .on_submit(|s: &mut ShellState, tx| {
                    s.canvas.finish_edit();
                    tx.blur();
                }),
        );
    }
    control
        .role("button")
        .label(format!("{label} {value}"))
        .focusable(true)
        .press_on_return()
        .disabled(
            cs.read_only
                || frame.locked
                || cs
                    .selection
                    .layer()
                    .is_some_and(|id| !frame.layers.selectable(id)),
        )
        .child(
            text(value.clone())
                .font(type_::body())
                .color(k.c.text_base)
                .truncate(),
        )
        .on_press_tx(move |s: &mut ShellState, tx| s.canvas.begin_edit(label, value.clone(), tx))
}

pub(super) fn fields(cs: &CanvasEditorState, frame: &DesignFrame, k: &Kit) -> El {
    let layer = cs.selection.layer();
    let [x, y, w, h] = cs.selection_geometry(frame).map(|v| format!("{v:.0}"));
    let mut result = col().key("dc-fields").gap(8.0).w_full();
    if cs
        .inspector
        .target
        .as_ref()
        .is_some_and(|(_, _, key)| *key == "Name")
    {
        result = result.child(field(cs, frame, "Name", String::new(), k));
    }
    for (a, b) in [(("X", x), ("Y", y)), (("W", w), ("H", h))] {
        result = result.child(
            row()
                .key(format!("dc-row-{}", a.0))
                .gap(8.0)
                .w_full()
                .child(el().grow(1.0).w(0.0).child(field(cs, frame, a.0, a.1, k)))
                .child(el().grow(1.0).w(0.0).child(field(cs, frame, b.0, b.1, k))),
        );
    }
    let style = frame.styles(layer);
    let css = parse_inline_style(style);
    let hex_value = |keys: &[&str], fallback: &str| {
        style
            .split(';')
            .rev()
            .filter_map(|decl| decl.split_once(':'))
            .find(|(key, _)| keys.contains(&key.trim()))
            .map(|(_, val)| val.trim().trim_start_matches('#'))
            .unwrap_or(fallback)
            .to_ascii_uppercase()
    };
    let section = |title: &'static str| {
        row()
            .key(format!("dc-heading-{title}"))
            .w_full()
            .pt(8.0)
            .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_base)
            .child(text(title).font(type_::body()).color(k.c.text_muted))
    };
    result = result
        .child(flex::controls(cs, frame, &css, k))
        .child(
            row()
                .key("dc-spacing")
                .gap(8.0)
                .w_full()
                .child(el().grow(1.0).w(0.0).child(field(
                    cs,
                    frame,
                    "Gap",
                    css.gap.unwrap_or(0.0).to_string(),
                    k,
                )))
                .child(el().grow(1.0).w(0.0).child(field(
                    cs,
                    frame,
                    "Padding",
                    css.px.unwrap_or(0.0).to_string(),
                    k,
                ))),
        )
        .child(section("Radius"))
        .child(field(
            cs,
            frame,
            "Radius",
            css.radius.unwrap_or(0.0).to_string(),
            k,
        ))
        .child(section("Blending"))
        .child(
            row()
                .w_full()
                .gap(6.0)
                .child(field(
                    cs,
                    frame,
                    "Opacity",
                    format!("{:.0}", css.opacity.unwrap_or(1.0) * 100.0),
                    k,
                ))
                .children(layer.map(|id| {
                    chrome::blend_picker(
                        css.blend,
                        cs.read_only || frame.locked || !frame.layers.selectable(id),
                        k,
                    )
                })),
        );
    if let Some((id, body)) = layer.and_then(|id| frame.child_text(id).map(|(_, body)| (id,body))) {
        let computed = typography::Style::computed(frame, id);
        result = result
            .child(section("Text"))
            .child(field(cs, frame, "Text", body.to_owned(), k))
            .child(computed.controls(cs.read_only || frame.locked || !frame.layers.selectable(id), k));
        for (label, value) in computed.fields() {
            result = result.child(field(cs, frame, label, value.to_string(), k));
        }
        result = result
            .child(field(
                cs,
                frame,
                "Color",
                hex_value(&["color"], "111111"),
                k,
            ));
    } else {
        result = result.child(section("Fill")).child(field(
            cs,
            frame,
            "Fill",
            hex_value(&["background", "background-color"], "FFFFFF"),
            k,
        ));
    }
    result = result
        .child(section("Border"))
        .child(field(
            cs,
            frame,
            "Border",
            css.border_width.unwrap_or(0.0).to_string(),
            k,
        ))
        .child(section("Shadow"))
        .child(field(
            cs,
            frame,
            "Shadow",
            css.shadows
                .iter()
                .find(|s| !s.inset)
                .map_or(0.0, |s| s.blur)
                .to_string(),
            k,
        ))
        .child(section("Inner shadow"))
        .child(field(
            cs,
            frame,
            "Inner shadow",
            css.shadows
                .iter()
                .find(|s| s.inset)
                .map_or(0.0, |s| s.blur)
                .to_string(),
            k,
        ))
        .child(section("Filters"));
    for pair in [
        ["Blur", "Brightness"],
        ["Contrast", "Saturate"],
        ["Grayscale", "Invert"],
        ["Sepia", "Hue rotate"],
    ] {
        let mut controls = row()
            .key(format!("dc-filters-{}", pair[0]))
            .gap(8.0)
            .w_full();
        for label in pair {
            let amount = if label == "Blur" {
                css.blur
            } else {
                css.filters
                    .iter()
                    .find(|f| f.label == label)
                    .map_or_else(|| color_filters::initial(label), |f| f.amount)
            };
            controls = controls.child(el().grow(1.0).w(0.0).child(field(
                cs,
                frame,
                label,
                amount.to_string(),
                k,
            )));
        }
        result = result.child(controls);
    }
    result
}

// Each component points toward the edge being dragged, or is zero on a fixed axis.
#[derive(Clone, Copy)]
struct Handle(i8, i8);

impl Handle {
    fn resize(self, [x, y, w, h]: [f32; 4], delta: [f32; 2], mods: rune::Mods) -> [f32; 4] {
        let factor = if mods.alt { 2.0 } else { 1.0 };
        let mut width = w + f32::from(self.0) * delta[0] * factor;
        let mut height = h + f32::from(self.1) * delta[1] * factor;
        if mods.shift && w > 0.0 && h > 0.0 {
            if self.1 == 0 || (self.0 != 0 && (width / w).abs() >= (height / h).abs()) {
                height = width * h / w;
            } else {
                width = height * w / h;
            }
        }
        width = width.max(16.);
        height = height.max(16.);
        let offset = |side: i8, difference: f32| {
            if mods.alt {
                difference / 2.
            } else if side < 0 {
                difference
            } else {
                0.
            }
        };
        [
            x + offset(self.0, w - width),
            y + offset(self.1, h - height),
            width,
            height,
        ]
        .map(|n| (n + 0.5).floor())
    }
}

#[test]
fn edges_resize_along_one_axis_and_modifiers_combine() {
    let origin = [20., 30., 100., 50.];
    let mut mods = rune::Mods::default();
    assert_eq!(
        Handle(-1, 0).resize(origin, [10., 80.], mods),
        [30., 30., 90., 50.]
    );
    assert_eq!(
        Handle(0, -1).resize(origin, [40., 100.], mods),
        [20., 64., 100., 16.]
    );
    mods.shift = true;
    assert_eq!(
        Handle(0, 1).resize(origin, [0., 10.], mods),
        [20., 30., 120., 60.]
    );
    mods.alt = true;
    assert_eq!(
        Handle(1, 0).resize(origin, [10., 42.], mods),
        [10., 25., 120., 60.]
    );
    assert_eq!(
        Handle(-1, -1).resize(origin, [-20., -5.], mods),
        [0., 20., 140., 70.]
    );
}

// The drag edits a temporary frame. Commit a single change on release, so
// Escape and lost pointer capture leave the saved document intact.
impl CanvasEditorState {
    fn resize_handle(&mut self, drag: &mut rune::Drag, handle: Handle, mods: rune::Mods) {
        if drag.cancelled() || self.read_only {
            self.inspector.resize = None;
            return;
        }
        let Some(page) = self.active_page() else {
            return;
        };
        let zoom = page.viewport.zoom.max(DESIGN_CANVAS_MIN_ZOOM) as f32;
        let Some(item) = self.selection.single() else {
            return;
        };
        let layer = item.layer.clone();
        if drag.phase == rune::Phase::Down {
            let Some(frame) = page.frames.iter().find(|f| f.id == item.frame && !f.locked) else {
                return;
            };
            let mut rect = self.selection_geometry(frame).map(|n| n as f32);
            // The measured bounds include all ancestors. Offsets are relative to the parent.
            if let Some(id) = layer.as_deref() {
                let style = parse_inline_style(frame.styles(Some(id)));
                if style.absolute {
                    rect[0] = style.left.unwrap_or(0.);
                    rect[1] = style.top.unwrap_or(0.);
                }
            }
            drag.set_data_rect(rect);
            self.inspector.resize = Some(frame.clone());
            return;
        }
        let Some(mut frame) = self.inspector.resize.take() else {
            return;
        };
        if frame.id != item.frame {
            return;
        }
        let [x, y, w, h] = drag.data_rect();
        let [left, top, width, height] =
            handle.resize([x, y, w, h], [drag.dx / zoom, drag.dy / zoom], mods);
        let release = drag.phase == rune::Phase::Up;
        if release && width == w && height == h {
            return;
        }
        if let Some(node) = layer {
            let mut patch = json!({});
            if width != w {
                patch["width"] = json!(format!("{width}px"));
            }
            if height != h {
                patch["height"] = json!(format!("{height}px"));
            }
            if parse_inline_style(frame.styles(Some(&node))).absolute {
                if left != x {
                    patch["left"] = json!(format!("{left}px"));
                }
                if top != y {
                    patch["top"] = json!(format!("{top}px"));
                }
            }
            if release {
                self.apply_styles(&frame.id, Some(node), patch);
                return;
            }
            // Rebuild from the press state so releasing a modifier restores untouched axes.
            if let Some(original) = self
                .active_page()
                .and_then(|p| p.frames.iter().find(|f| f.id == item.frame))
            {
                frame = original.clone();
            }
            frame.patch_styles(Some(&node), &patch);
        } else {
            [frame.x, frame.y, frame.width, frame.height] =
                [left, top, width.min(4096.), height.min(16384.)].map(f64::from);
            if release {
                let id = frame.id.clone();
                if let Some(saved) = self
                    .active_page_mut()
                    .and_then(|p| p.frames.iter_mut().find(|f| f.id == id && !f.locked))
                {
                    *saved = frame;
                    self.persist_frame(&id);
                }
                return;
            }
        }
        self.inspector.resize = Some(frame);
    }
}

pub(super) fn selection(
    cs: &CanvasEditorState,
    f: &DesignFrame,
    item: &Item,
    rect: [f32; 4],
    zoom: f32,
    accent: Color,
) -> (El, [f32; 4]) {
    let [mut x, mut y, mut w, mut h] = rect;
    let layer = item.layer.as_deref();
    let [left, top, width, height] = cs.geometry_for(f, layer);
    if layer.is_some() {
        x += left as f32 * zoom;
        y += top as f32 * zoom;
        w = width as f32 * zoom;
        h = height as f32 * zoom;
    }
    let mut outline = el()
        .key(format!(
            "dc-selection-{}-{}",
            item.frame,
            layer.unwrap_or_default()
        ))
        .pin(Some(x), Some(y), None, None)
        .size(w, h)
        .border(1.0, accent);
    if !cs.read_only
        && !f.locked
        && cs.selection.single().is_some()
        && !layer.is_some_and(|id| f.layers.locked.contains(id))
    {
        for (side, handle, x, y, length, cursor) in [
            ("n", Handle(0, -1), 6., -3., w, rune::Cursor::ResizeNs),
            ("s", Handle(0, 1), 6., h - 3., w, rune::Cursor::ResizeNs),
            ("w", Handle(-1, 0), -3., 6., h, rune::Cursor::ResizeEw),
            ("e", Handle(1, 0), w - 3., 6., h, rune::Cursor::ResizeEw),
        ] {
            if length < 24. {
                continue;
            }
            let (width, height) = if handle.0 == 0 {
                (length - 12., 6.)
            } else {
                (6., length - 12.)
            };
            outline = outline.child(
                el().key(format!("dc-edge-{side}"))
                    .pin(Some(x), Some(y), None, None)
                    .size(width, height)
                    .cursor(cursor)
                    .on_drag(move |s: &mut ShellState, drag, tx| {
                        s.canvas.resize_handle(drag, handle, tx.mods());
                    }),
            );
        }
        for (index, (dx, dy)) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)]
            .into_iter()
            .enumerate()
        {
            outline = outline.child(
                el().key(format!("dc-corner-{index}"))
                    .pin(Some(dx - 6.0), Some(dy - 6.0), None, None)
                    .size(12.0, 12.0)
                    .center()
                    .cursor(if index == 0 || index == 3 {
                        rune::Cursor::ResizeNwse
                    } else {
                        rune::Cursor::ResizeNesw
                    })
                    .child(
                        el().size(7.0, 7.0)
                            .border(1.0, accent)
                            .fill(crate::theme::c("#ffffff")),
                    )
                    .on_drag(move |s: &mut ShellState, drag, tx| {
                        let handle = Handle(
                            if index % 2 == 0 { -1 } else { 1 },
                            if index < 2 { -1 } else { 1 },
                        );
                        s.canvas.resize_handle(drag, handle, tx.mods());
                    }),
            );
        }
        outline = outline.child(dimensions(h, width, height, accent));
    }
    (outline, [x, y, x + w, y + h])
}

fn dimensions(bottom: f32, width: f64, height: f64, accent: Color) -> El {
    row()
        .key("dc-dimensions")
        .pin(Some(0.0), Some(bottom + 7.0), Some(0.0), None)
        .justify_center()
        .child(
            el().px(4.0).py(1.0).radius(3.0).fill(accent).child(
                text(format!("{width:.0} × {height:.0}"))
                    .font(type_::ui_sm())
                    .color(crate::theme::c("#ffffff")),
            ),
        )
        .into()
}

pub(super) fn group_bounds(rects: &[[f32; 4]], zoom: f32, accent: Color) -> Option<El> {
    if rects.len() < 2 {
        return None;
    }
    let [x, y, right, bottom] = rects
        .iter()
        .copied()
        .reduce(|[x, y, r, b], [l, t, x2, y2]| [x.min(l), y.min(t), r.max(x2), b.max(y2)])?;
    let w = right - x;
    let h = bottom - y;
    Some(
        el().key("dc-group-bounds")
            .pin(Some(x), Some(y), None, None)
            .size(w, h)
            .border(1.0, accent.alpha(0.6))
            .child(dimensions(
                h,
                f64::from(w / zoom),
                f64::from(h / zoom),
                accent,
            )),
    )
}
