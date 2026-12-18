use super::*;
use serde_json::json;

#[derive(Default, Clone, Copy)]
pub(super) struct Style {
    size: Option<f32>,
    weight: Option<f32>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    spacing: Option<f32>,
    height: Option<f32>,
    align: Option<&'static str>,
}

impl Style {
    pub(super) fn parse(&mut self, key: &str, value: &str) {
        match key {
            "font-style" => self.italic = Some(matches!(value, "italic" | "oblique")),
            "text-decoration" | "text-decoration-line" => {
                self.underline = Some(value.contains("underline"));
                self.strike = Some(value.contains("line-through"));
            }
            "line-height" => self.height = parse_px(value),
            "letter-spacing" => self.spacing = parse_px(value),
            "text-align" => {
                self.align = Some(match value {
                    "center" => "center",
                    "right" | "end" => "right",
                    "justify" => "justify",
                    _ => "left",
                })
            }
            _ => {}
        }
    }

    pub(super) fn cascade(self, css: &InlineStyle) -> Self {
        let local = css.typography;
        Self {
            size: css.font_size.or(self.size),
            weight: css.font_weight.or(self.weight),
            italic: local.italic.or(self.italic),
            underline: local.underline.or(self.underline),
            strike: local.strike.or(self.strike),
            spacing: local.spacing.or(self.spacing),
            height: local.height.or(self.height),
            align: local.align.or(self.align),
        }
    }

    pub(super) fn render(self, body: &str, zoom: f32, color: Color) -> El {
        let mut font = rune::TextStyle::new(
            (self.size.unwrap_or(13.) * zoom).max(1.),
            self.weight.unwrap_or(400.),
        );
        font.italic = self.italic.unwrap_or_default();
        font.tracking = self.spacing.unwrap_or_default() * zoom;
        font.line_height = self.height.unwrap_or_default() * zoom;
        let mut label = text(body.to_owned()).font(font).color(color);
        if self.underline == Some(true) {
            label = label.spans(vec![rune::Span::new(0, body.len()).underline(color)]);
        }
        if self.strike == Some(true) {
            label = label.strike(0, body.len(), Some(color));
        }
        match self.align {
            Some("center") => label.w_full().align(rune::Align::Center),
            Some("right") => label.w_full().align(rune::Align::End),
            Some("justify") => label.w_full().wrap().justify(),
            _ => label,
        }
    }

    pub(super) fn fields(self) -> [(&'static str, f32); 4] {
        let size = self.size.unwrap_or(13.);
        [
            ("Size", size),
            ("Weight", self.weight.unwrap_or(400.)),
            (
                "Line height",
                self.height.unwrap_or((size * 12.).round() / 10.),
            ),
            ("Letter spacing", self.spacing.unwrap_or_default()),
        ]
    }

    pub(super) fn controls(self, disabled: bool, k: &Kit) -> El {
        use Action::*;
        let mut group = col().key("dc-text-format").gap(4.).w_full();
        for controls in [
            [
                ("Bold", "B", Bold),
                ("Italic", "I", Italic),
                ("Underline", "U", Underline),
                ("Strikethrough", "S", Strike),
            ],
            [
                ("Align text left", "Left", Align("left")),
                ("Center text", "Center", Align("center")),
                ("Align text right", "Right", Align("right")),
                ("Justify text", "Justify", Align("justify")),
            ],
        ] {
            let mut buttons = row().w_full().gap(2.);
            for (name, label, action) in controls {
                let mut font = type_::ui_sm();
                font.italic = matches!(action, Italic);
                if matches!(action, Bold) {
                    font.weight = 700.;
                }
                let mut caption = text(label).font(font).color(k.c.text_base);
                if matches!(action, Underline) {
                    caption = caption.spans(vec![
                        rune::Span::new(0, label.len()).underline(k.c.text_base)
                    ]);
                } else if matches!(action, Strike) {
                    caption = caption.strike(0, label.len(), Some(k.c.text_base));
                }
                buttons = buttons.child(
                    chrome::button(name, k)
                        .grow(1.)
                        .px(3.)
                        .disabled(disabled)
                        .fill(if action.active(self) {
                            k.c.layer_02
                        } else {
                            Color::TRANSPARENT
                        })
                        .child(caption)
                        .on_press(move |s: &mut ShellState| {
                            s.canvas.edit(edits::Edit::Text(action))
                        }),
                );
            }
            group = group.child(buttons);
        }
        group
    }

    pub(super) fn computed(frame: &DesignFrame, id: &str) -> Self {
        let mut path = vec![id];
        while path.len() < frame.layers.nodes.len() {
            let Some(parent) = frame.layers.parent(path.last().unwrap()) else {
                break;
            };
            path.push(parent);
        }
        let base = Self::default().cascade(&parse_inline_style(&frame.style));
        path.into_iter().rev().fold(base, |style, node| {
            style.cascade(&parse_inline_style(frame.styles(Some(node))))
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Bold,
    Italic,
    Underline,
    Strike,
    Align(&'static str),
    Size(f32),
    Weight(f32),
    Height(f32),
    Spacing(f32),
}

pub(super) fn shortcut(command: bool, mods: rune::Mods, key: Option<char>) -> Option<Action> {
    use Action::*;
    let key = key?;
    let delta = if key == '.' { 1. } else { -1. };
    Some(match (command, mods.alt, mods.shift, key) {
        (true, false, false, 'b') => Bold,
        (true, false, false, 'i') => Italic,
        (true, false, false, 'u') => Underline,
        (true, false, true, 'x') => Strike,
        (true, true, false, 'l') => Align("left"),
        (true, true, false, 't') => Align("center"),
        (true, true, false, 'r') => Align("right"),
        (true, true, false, 'j') => Align("justify"),
        (true, false, true, '.' | ',') => Size(delta),
        (true, true, false, '.' | ',') => Weight(delta),
        (false, true, true, '.' | ',') => Height(delta),
        (false, true, false, '.' | ',') => Spacing(delta),
        _ => return None,
    })
}

impl Action {
    fn active(self, style: Style) -> bool {
        match self {
            Self::Bold => style.weight.unwrap_or(400.) >= 600.,
            Self::Italic => style.italic == Some(true),
            Self::Underline => style.underline == Some(true),
            Self::Strike => style.strike == Some(true),
            Self::Align(value) => style.align.unwrap_or("left") == value,
            _ => false,
        }
    }

    fn patch(self, style: Style, on: bool) -> Value {
        use Action::*;
        let size = style.size.unwrap_or(13.);
        match self {
            Bold => json!({"font-weight":if on {"400"}else{"700"}}),
            Italic => json!({"font-style":if on {"normal"}else{"italic"}}),
            Underline | Strike => {
                let mut lines = Vec::new();
                if matches!(self, Underline) && !on
                    || matches!(self, Strike) && style.underline == Some(true)
                {
                    lines.push("underline");
                }
                if matches!(self, Strike) && !on
                    || matches!(self, Underline) && style.strike == Some(true)
                {
                    lines.push("line-through");
                }
                json!({"text-decoration":null,"text-decoration-line":(!lines.is_empty()).then(||lines.join(" "))})
            }
            Align(value) => json!({"text-align":value}),
            Size(d) => json!({"font-size":format!("{}px",(size.round()+d).max(1.))}),
            Weight(d) => {
                json!({"font-weight":format!("{}",((style.weight.unwrap_or(400.)/100.).round()+d).clamp(1.,9.)*100.)})
            }
            Height(d) => {
                json!({"line-height":format!("{}px",(style.height.unwrap_or(size*1.2).round()+d).max(1.))})
            }
            Spacing(d) => {
                json!({"letter-spacing":format!("{}px",((style.spacing.unwrap_or(0.)+d*0.5)*10.).round()/10.)})
            }
        }
    }
}

pub(super) fn apply(frames: &mut [DesignFrame], items: &[Item], action: Action) {
    let mut targets = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        let mut scope = std::collections::HashSet::new();
        for item in items.iter().filter(|item| item.frame == frame.id) {
            if let Some(root) = &item.layer {
                scope.extend(frame.layers.subtree(root));
            } else {
                scope.extend(frame.layers.nodes.iter().map(|node| node.id().to_owned()));
                break;
            }
        }
        for id in scope {
            if frame.child_text(&id).is_some() && frame.layers.selectable(&id) {
                let style = Style::computed(frame, &id);
                targets.push((index, id, style));
            }
        }
    }
    let on = targets.iter().all(|(_, _, style)| action.active(*style));
    for (index, id, style) in targets {
        frames[index].patch_styles(Some(&id), &action.patch(style, on));
    }
}

#[test]
fn frame_formatting_preserves_other_decorations_and_locked_descendants() {
    use super::edits::Edit;
    let mut cs = CanvasEditorState::default();
    cs.pages[0].frames[0]
        .layers
        .locked
        .insert("l-cta-row".into());
    for action in [
        Action::Strike,
        Action::Underline,
        Action::Strike,
        Action::Size(1.),
    ] {
        cs.edit(Edit::Text(action));
    }
    let frame = &cs.pages[0].frames[0];
    let title = Style::computed(frame, "l-title");
    assert_eq!(title.underline, Some(true));
    assert_eq!(title.strike, Some(false));
    assert_eq!(title.size, Some(25.));
    assert_eq!(Style::computed(frame, "l-btn-sec").underline, None);
    cs.replay(false);
    assert_eq!(
        Style::computed(&cs.pages[0].frames[0], "l-title").size,
        Some(24.)
    );
}
