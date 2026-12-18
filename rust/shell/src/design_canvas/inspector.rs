use super::*;
use serde_json::json;

#[derive(Clone, Default)]
pub(super) struct Editor {
    target: Option<(String, Option<String>, &'static str)>,
    input: rune::TextEdit,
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

    fn geometry(&self, layer: Option<&str>) -> [f64; 4] {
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
        self.selected_frame_id = Some(frame_id);
        self.selected_layer_id = layer;
        self.status_msg = "Saved".into();
        if let Some((id, body)) = text_layer {
            self.selected_layer_id = Some(id);
            self.begin_edit("Text", body, tx);
        }
    }

    fn begin_edit(&mut self, key: &'static str, value: String, tx: &mut rune::Tx) {
        let Some(id) = self.selected_frame_id.clone() else {
            return;
        };
        let mut input = rune::TextEdit::new(value);
        input.set_selection(0, input.text.len());
        self.inspector = Editor {
            target: Some((id, self.selected_layer_id.clone(), key)),
            input,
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
        let persistent = self.can_persist();
        let Some(frame) = self
            .active_page_mut()
            .and_then(|p| p.frames.iter_mut().find(|f| f.id == id && !f.locked))
        else {
            return;
        };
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
        let Some((property, css)) = style_value(field, &value, numeric) else {
            return;
        };
        if persistent {
            let styles = json!({(property):css});
            let operation = match layer {
                Some(node) => json!({"type":"set_styles","nodeId":node,"styles":styles}),
                None => json!({"type":"set_frame_styles","styles":styles}),
            };
            self.edit_layer(&id, operation);
        } else {
            let style = match layer {
                Some(node) => {
                    let Some(DesignLayer::Element { style, .. }) =
                        frame.layers.nodes.iter_mut().find(|n| n.id() == node)
                    else {
                        return;
                    };
                    style
                }
                None => &mut frame.style,
            };
            style.push_str(&format!(";{property}:{css}"));
        }
    }
}

fn style_value(field: &str, value: &str, number: Option<f64>) -> Option<(&'static str, String)> {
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
        "Shadow" => {
            let blur = number?.round().clamp(0.0, 256.0);
            (
                "box-shadow",
                if blur == 0.0 {
                    "none".into()
                } else {
                    format!("0px 4px {blur}px #00000040")
                },
            )
        }
        "Opacity" => ("opacity", (number?.clamp(0.0, 100.0) / 100.0).to_string()),
        "Size" => ("font-size", pixels(number?.clamp(1.0, 512.0))),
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
            id == &frame.id && layer == &cs.selected_layer_id && *key == label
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
        .disabled(cs.read_only || frame.locked)
        .child(
            text(value.clone())
                .font(type_::body())
                .color(k.c.text_base)
                .truncate(),
        )
        .on_press_tx(move |s: &mut ShellState, tx| s.canvas.begin_edit(label, value.clone(), tx))
}

pub(super) fn fields(cs: &CanvasEditorState, frame: &DesignFrame, k: &Kit) -> El {
    let layer = cs.selected_layer_id.as_deref();
    let [x, y, w, h] = frame.geometry(layer).map(|v| format!("{v:.0}"));
    let mut result = col().key("dc-fields").gap(8.0).w_full();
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
    let style = layer
        .and_then(|id| {
            frame.layers.nodes.iter().find_map(|n| match n {
                DesignLayer::Element {
                    id: node, style, ..
                } if node == id => Some(style),
                _ => None,
            })
        })
        .unwrap_or(&frame.style);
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
        .child(field(
            cs,
            frame,
            "Opacity",
            format!("{:.0}", css.opacity.unwrap_or(1.0) * 100.0),
            k,
        ));
    if let Some((_, body)) = layer.and_then(|id| frame.child_text(id)) {
        result = result
            .child(section("Text"))
            .child(field(cs, frame, "Text", body.to_owned(), k))
            .child(field(
                cs,
                frame,
                "Size",
                css.font_size.unwrap_or(13.0).to_string(),
                k,
            ))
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
    result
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
            css.shadow.map_or(0.0, |(_, blur, _)| blur).to_string(),
            k,
        ))
}

pub(super) fn selection(
    cs: &CanvasEditorState,
    f: &DesignFrame,
    rect: [f32; 4],
    zoom: f32,
    accent: Color,
) -> Option<El> {
    if cs.tool != "select" || cs.read_only {
        return None;
    }
    let [mut x, mut y, mut w, mut h] = rect;
    let layer = cs.selected_layer_id.as_deref();
    let [left, top, width, height] = f.geometry(layer);
    if layer.is_some() {
        x += left as f32 * zoom;
        y += top as f32 * zoom;
        w = width as f32 * zoom;
        h = height as f32 * zoom;
    }
    let mut outline = el()
        .key("dc-selection")
        .pin(Some(x), Some(y), None, None)
        .size(w, h)
        .border(1.0, accent);
    if layer.is_none() {
        for (index, (dx, dy)) in [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)]
            .into_iter()
            .enumerate()
        {
            outline = outline.child(
                el().key(format!("dc-corner-{index}"))
                    .pin(Some(dx - 4.0), Some(dy - 4.0), None, None)
                    .size(7.0, 7.0)
                    .border(1.0, accent)
                    .fill(crate::theme::c("#ffffff")),
            );
        }
        outline = outline.child(
            row()
                .key("dc-dimensions")
                .pin(Some(0.0), Some(h + 8.0), Some(0.0), None)
                .justify_center()
                .child(
                    el().px(4.0).py(1.0).radius(3.0).fill(accent).child(
                        text(format!("{width:.0} × {height:.0}"))
                            .font(type_::ui_sm())
                            .color(crate::theme::c("#ffffff")),
                    ),
                ),
        );
    }
    Some(outline)
}
