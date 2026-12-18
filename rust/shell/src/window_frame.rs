use crate::{El, ShellState, el, row};

#[derive(Clone, Copy)]
enum WinCaption {
    Minimize,
    Maximize,
    Close,
}

fn win_quad(x: f32, y: f32, w: f32, h: f32, pt: f32) -> Vec<[f32; 2]> {
    vec![
        [x * pt, y * pt],
        [(x + w) * pt, y * pt],
        [(x + w) * pt, (y + h) * pt],
        [x * pt, (y + h) * pt],
    ]
}

fn win_rounded([l, t, r, b]: [f32; 4], radii: [f32; 4], pt: f32) -> Vec<[f32; 2]> {
    let corners = [
        ([l, t], radii[0], 180.0),
        ([r, t], radii[1], 270.0),
        ([r, b], radii[2], 0.0),
        ([l, b], radii[3], 90.0),
    ];
    corners.iter().flat_map(|&([x, y], radius, start)| {
        let (dx, dy) = match start as i32 {
            180 => (1.0, 1.0),
            270 => (-1.0, 1.0),
            0 => (-1.0, -1.0),
            _ => (1.0, -1.0),
        };
        let centre = [x + dx * radius, y + dy * radius];
        let steps = if radius > 0.0 { 4 } else { 0 };
        (0..=steps).map(move |i| {
            let a = (start + 90.0 * i as f32 / steps.max(1) as f32).to_radians();
            [
                (centre[0] + radius * a.cos()) * pt,
                (centre[1] + radius * a.sin()) * pt,
            ]
        })
    }).collect()
}

fn win_restore_shape(g: f32, stroke: f32, scale: f32, ink: rune::Color) -> rune::Shape {
    let pt = 1.0 / scale;
    let sep = 2.0 * scale;
    let r = (1.5 * scale).floor();
    let half = stroke / 2.0;
    let front = [half, sep + half, g - sep - half, g - half];
    let behind = [front[0] + sep, front[1] - sep, front[2] + sep, front[3] - sep];
    let back = win_rounded(behind, [r, 2.0 * r, r, r], pt);
    let clear = |p: &[f32; 2]| p[1] < (front[1] - half) * pt || p[0] > (front[2] + half) * pt;
    let visible: Vec<[f32; 2]> = back.into_iter().filter(clear).collect();
    rune::Shape::new()
        .stroke_with(win_rounded(front, [r; 4], pt), true, stroke * pt, rune::LineCap::Round, ink)
        .stroke_with(visible, false, stroke * pt, rune::LineCap::Round, ink)
}

fn win_caption_shape(button: WinCaption, maximized: bool, ink: rune::Color, scale: f32) -> (rune::Shape, f32, f32) {
    let g = (10.0 * scale).round();
    let stroke = scale.round().max(1.0);
    let pt = 1.0 / scale;
    let shape = match button {
        WinCaption::Minimize => {
            let top = (g / 2.0).floor();
            rune::Shape::new().fill(win_quad(0.0, top, g, stroke, pt), ink)
        }
        WinCaption::Maximize if maximized => win_restore_shape(g, stroke, scale, ink),
        WinCaption::Maximize => {
            let r = (1.5 * scale).floor();
            rune::Shape::new().stroke_with(
                win_rounded(
                    [stroke / 2.0, stroke / 2.0, g - stroke / 2.0, g - stroke / 2.0],
                    [r; 4],
                    pt,
                ),
                true,
                stroke * pt,
                rune::LineCap::Round,
                ink,
            )
        }
        WinCaption::Close => {
            let scaled = |p: [f32; 2]| [p[0] * pt, p[1] * pt];
            rune::Shape::new()
                .line(scaled([0.0, 0.0]), scaled([g, g]), stroke * pt * 1.05, rune::LineCap::Butt, ink)
                .line(scaled([g, 0.0]), scaled([0.0, g]), stroke * pt * 1.05, rune::LineCap::Butt, ink)
        }
    };
    (shape, g, pt)
}

fn win_caption_symbol(
    button: WinCaption,
    maximized: bool,
    ink: rune::Color,
    scale: f32,
    hover_layer: bool,
) -> El {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let (shape, g, pt) = win_caption_shape(button, maximized, ink, scale);
    let (bw, bh) = ((46.0 * scale).round(), (44.0 * scale).round());
    let (x, y) = (((bw - g) / 2.0).floor(), ((bh - g) / 2.0).floor());
    let layer = el().absolute(x * pt, y * pt).size(g * pt, g * pt).shape(shape).a11y_hidden();
    if hover_layer {
        layer.group_opacity(0.0, 1.0)
    } else if matches!(button, WinCaption::Close) {
        layer.group_opacity(1.0, 0.0)
    } else {
        layer
    }
}

fn win_caption_button(
    key: &'static str,
    label: &'static str,
    button: WinCaption,
    maximized: bool,
    symbol: rune::Color,
    scale: f32,
    action: fn(&mut rune::Tx),
) -> El {
    let close = matches!(button, WinCaption::Close);
    let hover = if close {
        crate::theme::c("#e81123")
    } else {
        symbol.alpha(symbol.a * (0x1A as f32 / 255.0))
    };
    let press = if close {
        crate::theme::c("#e81123").alpha(0x98 as f32 / 255.0)
    } else {
        symbol.alpha(symbol.a * (0x33 as f32 / 255.0))
    };
    let normal = win_caption_symbol(button, maximized, symbol, scale, false);
    let face = el().key(key)
        .role("button")
        .label(label)
        .w(46.0)
        .h_full()
        .hover_group()
        .hover_fill(hover)
        .press_fill(press)
        .child(normal);
    let face = if close {
        face.child(win_caption_symbol(button, maximized, rune::Color::WHITE, scale, true))
    } else {
        face
    };
    face.on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| action(tx))
}

pub(crate) fn windows_caption_buttons(symbol: rune::Color, maximized: bool, scale: f32) -> El {
    row().key("window-caption-buttons")
        .w(138.0)
        .h_full()
        .child(win_caption_button("rune-caption-minimize", "Minimize", WinCaption::Minimize, maximized, symbol, scale, |tx| tx.minimize()))
        .child(win_caption_button("rune-caption-maximize", if maximized { "Restore" } else { "Maximize" }, WinCaption::Maximize, maximized, symbol, scale, |tx| tx.toggle_maximized()))
        .child(win_caption_button("rune-caption-close", "Close", WinCaption::Close, maximized, symbol, scale, |tx| tx.close_window()))
}

fn windows_resize_edge(key: &'static str, edge: rune::ResizeEdge, left: Option<f32>, top: Option<f32>, right: Option<f32>, bottom: Option<f32>, w: Option<f32>, h: Option<f32>) -> El {
    let mut strip = el().key(key).pin(left, top, right, bottom).window_resize(edge).a11y_hidden();
    if let Some(w) = w {
        strip = strip.w(w);
    }
    if let Some(h) = h {
        strip = strip.h(h);
    }
    strip
}

fn windows_resize_edges() -> Vec<El> {
    const EDGE: f32 = 6.0;
    const CORNER: f32 = 12.0;
    vec![
        windows_resize_edge("resize-n", rune::ResizeEdge::North, Some(CORNER), Some(0.0), Some(CORNER), None, None, Some(EDGE)),
        windows_resize_edge("resize-s", rune::ResizeEdge::South, Some(CORNER), None, Some(CORNER), Some(0.0), None, Some(EDGE)),
        windows_resize_edge("resize-w", rune::ResizeEdge::West, Some(0.0), Some(CORNER), None, Some(CORNER), Some(EDGE), None),
        windows_resize_edge("resize-e", rune::ResizeEdge::East, None, Some(CORNER), Some(0.0), Some(CORNER), Some(EDGE), None),
        windows_resize_edge("resize-nw", rune::ResizeEdge::NorthWest, Some(0.0), Some(0.0), None, None, Some(CORNER), Some(CORNER)),
        windows_resize_edge("resize-ne", rune::ResizeEdge::NorthEast, None, Some(0.0), Some(0.0), None, Some(CORNER), Some(CORNER)),
        windows_resize_edge("resize-sw", rune::ResizeEdge::SouthWest, Some(0.0), None, None, Some(0.0), Some(CORNER), Some(CORNER)),
        windows_resize_edge("resize-se", rune::ResizeEdge::SouthEast, None, None, Some(0.0), Some(0.0), Some(CORNER), Some(CORNER)),
    ]
}

fn windows_frame_root(root: El, symbol: rune::Color, maximized: bool, scale: f32) -> El {
    let frame = el().key("windows-frame-hitboxes").w_full().h_full().child(root);
    let frame = if maximized {
        frame
    } else {
        frame.children(windows_resize_edges())
    };
    let frame = frame.child(
        el().key("windows-caption-overlay")
            .pin(None, Some(0.0), Some(0.0), None)
            .w(138.0)
            .h(44.0)
            .child(windows_caption_buttons(symbol, maximized, scale)),
    );
    let radius = if maximized { 0.0 } else { 8.0 };
    let frame = frame.corners([radius; 4]).clip_rounded(radius);
    if maximized {
        frame
    } else {
        frame.border(1.0, symbol.alpha(symbol.a * 0.29))
    }
}

pub(super) fn frame_root_for_platform(root: El, symbol: rune::Color, maximized: bool, scale: f32) -> El {
    let root = root.chain_on_layout_tx(|s: &mut ShellState, [_, _, w, h], _tx: &mut rune::Tx| {
        if (s.window_viewport_size[0] - w).abs() > 0.5 || (s.window_viewport_size[1] - h).abs() > 0.5 {
            s.window_viewport_size = [w, h];
        }
    });
    if cfg!(target_os = "windows") {
        windows_frame_root(root, symbol, maximized, scale)
    } else {
        root
    }
}
