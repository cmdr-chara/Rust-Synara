use super::*;
use serde_json::json;

impl InlineStyle {
    pub(super) fn container(&self) -> El {
        let mut container = if self.row_dir { row() } else { col() };
        if !self.flex {
            return container;
        }
        if self.wrap {
            container = container.flex_wrap();
        }
        container = match self.justify.as_str() {
            "space-between" => container.justify_between(),
            "space-around" => container.justify_around(),
            "space-evenly" => container.justify_evenly(),
            "center" => container.justify_center(),
            "end" | "flex-end" => container.justify_end(),
            _ => container.justify_start(),
        };
        match self.align.as_str() {
            "start" | "flex-start" => container.items_start(),
            "center" => container.items_center(),
            "end" | "flex-end" => container.items_end(),
            _ => container.items_stretch(),
        }
    }
}

pub(super) fn controls(
    cs: &CanvasEditorState,
    frame: &DesignFrame,
    css: &InlineStyle,
    k: &Kit,
) -> El {
    let button = |title: &'static str, selected: bool, patch: Value| {
        let id = frame.id.clone();
        let layer = cs.selection.layer().map(str::to_owned);
        el().key(format!("dc-flex-{title}"))
            .role("button")
            .label(title)
            .focusable(true)
            .press_on_return()
            .disabled(cs.read_only || frame.locked)
            .h(24.0)
            .grow(1.0)
            .min_w(0.0)
            .center()
            .radius(6.0)
            .fill(if selected {
                k.c.text_base
            } else {
                k.c.layer_02
            })
            .child(text(title).font(type_::ui_sm()).color(if selected {
                k.c.layer_01
            } else {
                k.c.text_base
            }))
            .on_press(move |s: &mut ShellState| {
                s.canvas.apply_styles(&id, layer.clone(), patch.clone())
            })
    };
    let mut group = col().key("dc-flex").w_full().gap(6.0);
    if cs.selection.layer().is_some() && parse_inline_style(&frame.style).flex {
        group = group.child(if css.absolute {
            button(
                "Move into flow",
                false,
                json!({"position":null, "left":null, "top":null}),
            )
        } else {
            let [x, y, _, _] = cs.selection_geometry(frame);
            button(
                "Absolute position",
                false,
                json!({"position":"absolute", "left":format!("{x}px"), "top":format!("{y}px")}),
            )
        });
    }
    if !css.flex {
        return group.child(button(
            "Add flex",
            false,
            json!({"display":"flex","flex-direction":"column"}),
        ));
    }
    let reset = json!({"display":null,"flex-direction":null,"flex-wrap":null,"flex-flow":null,
        "justify-content":null,"align-items":null,"align-content":null,"gap":null,"row-gap":null,"column-gap":null});
    let wrap = if css.wrap { "nowrap" } else { "wrap" };
    group = group.child(
        row()
            .w_full()
            .gap(4.0)
            .child(button("Row", css.row_dir, json!({"flex-direction":"row"})))
            .child(button(
                "Column",
                !css.row_dir,
                json!({"flex-direction":"column"}),
            ))
            .child(button("Wrap", css.wrap, json!({"flex-wrap":wrap})))
            .child(button("Remove flex", false, reset)),
    );
    let mut alignment = row().w_full().gap(4.0);
    for (title, value) in [
        ("Start", "flex-start"),
        ("Center", "center"),
        ("End", "flex-end"),
        ("Spread", "space-between"),
    ] {
        let selected = css.justify == value || (css.justify.is_empty() && value == "flex-start");
        alignment = alignment.child(button(title, selected, json!({"justify-content":value})));
    }
    let mut cross = row().w_full().gap(4.0);
    for (title, value) in [
        ("Align start", "flex-start"),
        ("Middle", "center"),
        ("Align end", "flex-end"),
        ("Stretch", "stretch"),
    ] {
        let selected = css.align == value || (css.align.is_empty() && value == "stretch");
        cross = cross.child(button(title, selected, json!({"align-items":value})));
    }
    group.child(alignment).child(cross)
}
