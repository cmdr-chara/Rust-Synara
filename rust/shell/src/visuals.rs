// Inline visual rendering: native rune blocks for the `visual.shown` activity
// payloads. Layout follows the upstream contract: borderless on the chat
// background, left-aligned with the reply text, reply-column wide, blocks in
// author order. HTML-format visuals cannot render (rune has no webview) and
// fall back to the raw spec text in a muted note.

use crate::state::ShellState;
use crate::{el, row, col, text, type_, Kit};
use rune::{Color, El};
use serde_json::Value;

fn tone_color(tone: &str, k: &Kit) -> Color {
    match tone {
        "success" => crate::theme::c("#10b981"),
        "warning" => crate::theme::c("#f59e0b"),
        "danger" => crate::theme::c("#ef4444"),
        "accent" => k.c.text_accent,
        _ => k.c.text_muted,
    }
}

fn fmt_cell(v: &Value) -> String {
    match v {
        Value::Null => "—".into(),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    format!("{}", f as i64)
                } else {
                    format!("{f:.2}")
                }
            } else {
                String::new()
            }
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn render_markdown(block: &Value, key: &str, k: &Kit) -> El {
    let text_body = block.get("text").and_then(Value::as_str).unwrap_or("");
    el().key(format!("{key}-md"))
        .w(690.0)
        .child(rune_kit::Markdown::new(text_body.to_string()).build(k))
        .into()
}

fn render_stats(block: &Value, key: &str, k: &Kit) -> El {
    let mut tiles = row().key(format!("{key}-stats")).gap(24.0).py(6.0);
    if let Some(items) = block.get("items").and_then(Value::as_array) {
        for (i, item) in items.iter().enumerate() {
            let label = item.get("label").and_then(Value::as_str).unwrap_or("");
            let value = item.get("value").and_then(Value::as_str).map(str::to_string)
                .or_else(|| item.get("value").map(|v| fmt_cell(v))).unwrap_or_default();
            let detail = item.get("detail").and_then(Value::as_str).unwrap_or("");
            let trend = item.get("trend").and_then(Value::as_str).unwrap_or("");
            let tone = item.get("tone").and_then(Value::as_str).unwrap_or("neutral");
            let arrow = match trend {
                "up" => "↑ ",
                "down" => "↓ ",
                _ => "",
            };
            tiles = tiles.child(
                col().key(format!("{key}-stat-{i}"))
                    .gap(2.0)
                    .child(text(label.to_string()).font(type_::mono_caption()).color(k.c.text_muted).truncate())
                    .child(
                        row().key(format!("{key}-stat-{i}-val")).gap(4.0).items_center()
                            .child(text(format!("{arrow}{value}")).font(rune::TextStyle::new(18.0, 600.0)).color(if tone == "neutral" { k.c.text_base } else { tone_color(tone, k) })),
                    )
                    .child(text(detail.to_string()).font(type_::mono_caption()).color(k.c.text_faint).truncate()),
            );
        }
    }
    tiles.into()
}

fn render_bar_chart(block: &Value, key: &str, k: &Kit) -> El {
    let title = block.get("title").and_then(Value::as_str).unwrap_or("");
    let mut chart = rune_kit::BarChart::new(format!("{key}-bars")).horizontal();
    if !title.is_empty() {
        chart = chart.label(title);
    }
    if let Some(items) = block.get("items").and_then(Value::as_array) {
        for item in items {
            let label = item.get("label").and_then(Value::as_str).unwrap_or("");
            let value = item.get("value").and_then(Value::as_f64).unwrap_or(0.0) as f32;
            chart = chart.bar(label, value);
        }
    }
    el().key(format!("{key}-barwrap")).w(690.0).child(chart.build(k)).into()
}

fn render_line_chart(block: &Value, key: &str, k: &Kit) -> El {
    let title = block.get("title").and_then(Value::as_str).unwrap_or("");
    let mut chart = rune_kit::LineChart::new(format!("{key}-line"));
    if !title.is_empty() {
        chart = chart.label(title);
    }
    if let Some(labels) = block.get("labels").and_then(Value::as_array) {
        chart = chart.labels(labels.iter().filter_map(|l| l.as_str().map(str::to_string)));
    }
    if let Some(series) = block.get("series").and_then(Value::as_array) {
        for s in series {
            let name = s.get("name").and_then(Value::as_str).unwrap_or("");
            let values: Vec<f32> = s.get("values").and_then(Value::as_array)
                .map(|vs| vs.iter().map(|v| v.as_f64().unwrap_or(0.0) as f32).collect())
                .unwrap_or_default();
            chart = chart.series(name, values);
        }
    }
    el().key(format!("{key}-linewrap")).w(690.0).child(chart.build(k)).into()
}

fn render_table(block: &Value, key: &str, k: &Kit) -> El {
    let columns: Vec<&str> = block.get("columns").and_then(Value::as_array)
        .map(|cs| cs.iter().filter_map(|c| c.get("label").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    let rows_json: Vec<&Vec<Value>> = block.get("rows").and_then(Value::as_array)
        .map(|rs| rs.iter().filter_map(|r| r.as_array()).collect())
        .unwrap_or_default();
    let ncols = columns.len().max(1);
    let col_w = (690.0 - 16.0) / ncols as f32;

    let mut grid = col().key(format!("{key}-table")).w(690.0).py(2.0);
    if let Some(title) = block.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            grid = grid.child(
                el().key(format!("{key}-table-title")).pb(4.0)
                    .child(text(title.to_string()).font(type_::body()).color(k.c.text_base)),
            );
        }
    }
    let mut header = row().key(format!("{key}-thead")).w_full().py(3.0);
    for (ci, c) in columns.iter().enumerate() {
        header = header.child(
            el().key(format!("{key}-th-{ci}")).w(col_w)
                .child(text((*c).to_string()).font(type_::mono_caption()).color(k.c.text_muted).truncate()),
        );
    }
    grid = grid.child(header);
    grid = grid.child(el().key(format!("{key}-trule")).w_full().h(1.0).fill(k.c.border_base));
    for (ri, r) in rows_json.iter().enumerate() {
        let mut tr = row().key(format!("{key}-tr-{ri}")).w_full().py(3.0).items_center();
        for ci in 0..ncols {
            let cell = r.get(ci).map(fmt_cell).unwrap_or_default();
            tr = tr.child(
                el().key(format!("{key}-td-{ri}-{ci}")).w(col_w)
                    .child(text(cell).font(type_::body()).color(k.c.text_base).truncate()),
            );
        }
        grid = grid.child(tr);
        if ri + 1 < rows_json.len() {
            grid = grid.child(el().key(format!("{key}-thr-{ri}")).w_full().h(1.0).fill(k.c.border_base));
        }
    }
    grid.into()
}

fn render_list(block: &Value, key: &str, k: &Kit) -> El {
    let style = block.get("style").and_then(Value::as_str).unwrap_or("bullets");
    let mut list = col().key(format!("{key}-list")).gap(4.0).py(2.0);
    if let Some(title) = block.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            list = list.child(text(title.to_string()).font(type_::body()).color(k.c.text_base));
        }
    }
    if let Some(items) = block.get("items").and_then(Value::as_array) {
        for (i, item) in items.iter().enumerate() {
            let title = item.get("title").and_then(Value::as_str).unwrap_or("");
            let detail = item.get("detail").and_then(Value::as_str).unwrap_or("");
            let status = item.get("status").and_then(Value::as_str).unwrap_or("");
            let tone = item.get("tone").and_then(Value::as_str).unwrap_or("neutral");
            let marker = match style {
                "numbered" | "steps" => format!("{}.", i + 1),
                "checklist" => if status == "done" { "☑".into() } else { "☐".into() },
                _ => "•".into(),
            };
            let color = if status == "failed" {
                crate::theme::c("#ef4444")
            } else if status == "done" {
                k.c.text_faint
            } else if tone == "neutral" {
                k.c.text_base
            } else {
                tone_color(tone, k)
            };
            let mut item_col = col().key(format!("{key}-li-{i}"));
            let mut line = row().key(format!("{key}-li-{i}-row")).gap(8.0).items_center();
            line = line.child(
                el().key(format!("{key}-li-{i}-mark")).w(14.0)
                    .child(text(marker).font(type_::body()).color(k.c.text_muted)),
            );
            line = line.child(
                el().key(format!("{key}-li-{i}-txt")).w(640.0)
                    .child(text(title.to_string()).font(type_::body()).color(color).wrap()),
            );
            item_col = item_col.child(line);
            if !detail.is_empty() {
                item_col = item_col.child(
                    row().key(format!("{key}-li-{i}-detail")).pl(22.0)
                        .child(el().w(640.0).child(text(detail.to_string()).font(type_::mono_caption()).color(k.c.text_faint).wrap())),
                );
            }
            list = list.child(item_col);
        }
    }
    list.into()
}

fn render_callout(block: &Value, key: &str, k: &Kit) -> El {
    let tone = block.get("tone").and_then(Value::as_str).unwrap_or("info");
    let title = block.get("title").and_then(Value::as_str).unwrap_or("");
    let body = block.get("text").and_then(Value::as_str).unwrap_or("");
    let accent = tone_color(tone, k);
    let mut card = col().key(format!("{key}-callout-inner"))
        .w(690.0)
        .px(12.0)
        .py(8.0)
        .gap(3.0)
        .radius(8.0)
        .fill(k.c.layer_01);
    if !title.is_empty() {
        card = card.child(text(title.to_string()).font(type_::body()).color(accent));
    }
    card = card.child(el().w(660.0).child(text(body.to_string()).font(type_::body()).color(k.c.text_base).wrap()));
    card.into()
}

fn render_compare(block: &Value, key: &str, k: &Kit) -> El {
    let mut wrap = row().key(format!("{key}-compare")).gap(12.0).py(4.0);
    if let Some(options) = block.get("options").and_then(Value::as_array) {
        let n = options.len().max(1) as f32;
        let w = ((690.0 - 12.0 * (n - 1.0)) / n).max(1.0);
        let label_w = (w - 80.0).max(0.0);
        for (oi, opt) in options.iter().enumerate() {
            let title = opt.get("title").and_then(Value::as_str).unwrap_or("");
            let subtitle = opt.get("subtitle").and_then(Value::as_str).unwrap_or("");
            let highlight = opt.get("highlight").and_then(Value::as_bool).unwrap_or(false);
            let mut card = col().key(format!("{key}-cmp-{oi}"))
                .w(w)
                .px(10.0)
                .py(8.0)
                .gap(3.0)
                .radius(8.0)
                .fill(k.c.layer_01);
            if highlight {
                card = card.border(1.0, k.c.text_accent);
            } else {
                card = card.border(1.0, k.c.border_base);
            }
            card = card.child(text(title.to_string()).font(type_::body()).color(k.c.text_base));
            if !subtitle.is_empty() {
                card = card.child(text(subtitle.to_string()).font(type_::mono_caption()).color(k.c.text_muted));
            }
            if let Some(points) = opt.get("points").and_then(Value::as_array) {
                for (pi, p) in points.iter().enumerate() {
                    let label = p.get("label").and_then(Value::as_str).unwrap_or("");
                    let value = p.get("value").and_then(Value::as_str).map(str::to_string)
                        .or_else(|| p.get("value").map(|v| fmt_cell(v))).unwrap_or_default();
                    card = card.child(
                        row().key(format!("{key}-cmp-{oi}-p{pi}")).w_full().items_center()
                            .child(el().w(label_w).child(text(label.to_string()).font(type_::mono_caption()).color(k.c.text_muted).truncate()))
                            .child(text(value).font(type_::mono_caption()).color(k.c.text_base)),
                    );
                }
            }
            wrap = wrap.child(card);
        }
    }
    wrap.into()
}

fn render_choices(block: &Value, key: &str, k: &Kit) -> El {
    let mut wrap = col().key(format!("{key}-choices")).gap(6.0).py(4.0);
    if let Some(prompt) = block.get("prompt").and_then(Value::as_str) {
        if !prompt.is_empty() {
            wrap = wrap.child(text(prompt.to_string()).font(type_::body()).color(k.c.text_muted));
        }
    }
    if let Some(options) = block.get("options").and_then(Value::as_array) {
        let mut pills = row().key(format!("{key}-choices-row")).gap(8.0);
        for (oi, opt) in options.iter().enumerate() {
            let label = opt.get("label").and_then(Value::as_str).unwrap_or("");
            let message = opt.get("message").and_then(Value::as_str).unwrap_or(label).to_string();
            pills = pills.child(
                el().key(format!("{key}-choice-{oi}"))
                    .role("button")
                    .label(label.to_string())
                    .px(10.0)
                    .py(5.0)
                    .radius(9999.0)
                    .border(1.0, k.c.border_base)
                    .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
                    .on_press(move |_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::SendMessage(message.clone(), Vec::new()));
                    }),
            );
        }
        wrap = wrap.child(pills);
    }
    wrap.into()
}

fn render_calculator(block: &Value, key: &str, k: &Kit) -> El {
    // static rendering of inputs and outputs; live recomputation is a later pass.
    let mut card = col().key(format!("{key}-calc"))
        .w(690.0)
        .px(12.0)
        .py(8.0)
        .gap(6.0)
        .radius(8.0)
        .fill(k.c.layer_01);
    if let Some(title) = block.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            card = card.child(text(title.to_string()).font(type_::body()).color(k.c.text_base));
        }
    }
    if let Some(inputs) = block.get("inputs").and_then(Value::as_array) {
        for (ii, input) in inputs.iter().enumerate() {
            let label = input.get("label").and_then(Value::as_str).unwrap_or("");
            let value = input.get("value").map(fmt_cell).unwrap_or_default();
            let unit = input.get("unit").and_then(Value::as_str).unwrap_or("");
            card = card.child(
                row().key(format!("{key}-calc-in-{ii}")).w_full().items_center()
                    .child(el().w(300.0).child(text(label.to_string()).font(type_::mono_caption()).color(k.c.text_muted).truncate()))
                    .child(text(format!("{value}{unit}")).font(type_::body()).color(k.c.text_base)),
            );
        }
    }
    if let Some(outputs) = block.get("outputs").and_then(Value::as_array) {
        for (oi, out) in outputs.iter().enumerate() {
            let label = out.get("label").and_then(Value::as_str).unwrap_or("");
            let prefix = out.get("prefix").and_then(Value::as_str).unwrap_or("");
            let unit = out.get("unit").and_then(Value::as_str).unwrap_or("");
            card = card.child(
                row().key(format!("{key}-calc-out-{oi}")).w_full().items_center()
                    .child(el().w(300.0).child(text(label.to_string()).font(type_::mono_caption()).color(k.c.text_muted).truncate()))
                    .child(text(format!("{prefix}…{unit}")).font(type_::body()).color(k.c.text_accent)),
            );
        }
    }
    card.into()
}

const MAX_VISUAL_DEPTH: usize = 16;

fn render_tabs(block: &Value, key: &str, s: &ShellState, k: &Kit, depth: usize) -> El {
    let active_key = format!("visual-tab-{}", key);
    let mut wrap = col().key(format!("{key}-tabs")).py(2.0);
    let empty: Vec<Value> = Vec::new();
    let tabs: &Vec<Value> = block.get("tabs").and_then(Value::as_array).unwrap_or(&empty);
    let active = s
        .visual_tab_active
        .get(&active_key)
        .copied()
        .unwrap_or(0usize)
        .min(tabs.len().saturating_sub(1));
    let mut bar = row().key(format!("{key}-tabbar")).gap(2.0).pb(4.0);
    for (ti, tab) in tabs.iter().enumerate() {
        let label = tab.get("label").and_then(Value::as_str).unwrap_or("");
        let is_active = ti == active;
        let akey = active_key.clone();
        bar = bar.child(
            el().key(format!("{key}-tab-{ti}"))
                .role("button")
                .label(label.to_string())
                .px(10.0)
                .py(4.0)
                .radius(7.0)
                .fill(if is_active { k.c.layer_02 } else { Color::TRANSPARENT })
                .child(text(label.to_string()).font(type_::body()).color(if is_active { k.c.text_base } else { k.c.text_muted }))
                .on_press(move |s: &mut ShellState| {
                    s.visual_tab_active.insert(akey.clone(), ti);
                }),
        );
    }
    wrap = wrap.child(bar);
    if depth < MAX_VISUAL_DEPTH {
        if let Some(tab) = tabs.get(active) {
            if let Some(blocks) = tab.get("blocks").and_then(Value::as_array) {
                for (bi, b) in blocks.iter().enumerate() {
                    wrap = wrap.child(render_block_depth(b, &format!("{key}-t{active}-{bi}"), s, k, depth + 1));
                }
            }
        }
    }
    wrap.into()
}

pub fn render_block(block: &Value, key: &str, s: &ShellState, k: &Kit) -> El {
    render_block_depth(block, key, s, k, 0)
}

fn render_block_depth(block: &Value, key: &str, s: &ShellState, k: &Kit, depth: usize) -> El {
    let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
    match ty {
        "markdown" => render_markdown(block, key, k),
        "stats" => render_stats(block, key, k),
        "bar-chart" => render_bar_chart(block, key, k),
        "line-chart" => render_line_chart(block, key, k),
        "table" => render_table(block, key, k),
        "list" => render_list(block, key, k),
        "callout" => render_callout(block, key, k),
        "compare" => render_compare(block, key, k),
        "calculator" => render_calculator(block, key, k),
        "choices" => render_choices(block, key, k),
        "tabs" => render_tabs(block, key, s, k, depth),
        _ => el().key(format!("{key}-unknown"))
            .child(text(format!("Unsupported visual block: {ty}")).font(type_::mono_caption()).color(k.c.text_faint))
            .into(),
    }
}

/// Render one visual's spec source (the JSON spec document). Falls back to a
/// muted note for html-format visuals, which rune cannot host.
pub fn render_visual(spec_source: &str, format: &str, key: &str, s: &ShellState, k: &Kit) -> El {
    if format == "html" {
        return col().key(format!("{key}-htmlvisual"))
            .w(690.0)
            .px(12.0)
            .py(8.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .child(text("Interactive visual — available in the web app.".to_string()).font(type_::body()).color(k.c.text_muted))
            .into();
    }
    let parsed: Result<Value, _> = serde_json::from_str(spec_source);
    match parsed {
        Ok(spec) => {
            let mut wrap = col().key(format!("{key}-visual")).gap(10.0).py(4.0).w(690.0);
            if let Some(blocks) = spec.get("blocks").and_then(Value::as_array) {
                for (bi, b) in blocks.iter().enumerate() {
                    wrap = wrap.child(render_block(b, &format!("{key}-b{bi}"), s, k));
                }
            }
            wrap.into()
        }
        Err(_) => el().key(format!("{key}-badvisual"))
            .child(text("Visual could not be parsed.".to_string()).font(type_::mono_caption()).color(k.c.text_faint))
            .into(),
    }
}


fn is_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b'~')
}

/// upstream renders absolute paths in chat text as inline link chips.
pub(crate) fn path_links(run: &str) -> Vec<rune_kit::markdown::TextLink> {
    let bytes = run.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && (i == 0 || !is_path_byte(bytes[i - 1])) && i + 2 < bytes.len() && bytes[i + 1].is_ascii_alphanumeric() {
            let start = i;
            while i < bytes.len() && is_path_byte(bytes[i]) {
                i += 1;
            }
            let end = i;
            // trim trailing punctuation-ish bytes
            let mut e = end;
            while e > start + 1 && matches!(bytes[e - 1], b'.' | b'/' ) {
                e -= 1;
            }
            if e - start >= 3 {
                out.push(rune_kit::markdown::TextLink::new(start..e, run[start..e].to_string()));
            }
        } else {
            i += 1;
        }
    }
    out
}

fn chat_markdown(src: String) -> rune_kit::Markdown {
    rune_kit::Markdown::new(src).text_links("paths", path_links)
}

/// Upstream transcript tables are open: no outline, no header fill, muted
/// normal-weight header, hairline row rules. Everything else keeps the
/// kit-derived style the markdown builder already uses.
fn chat_md(src: String, k: &rune_kit::Kit, dark: bool) -> rune::El {
    let t = crate::theme::of(dark);
    // Upstream .chat-markdown tokens at the default 13px chat size (index.css):
    // headings are em multiples of the base with weight 600 and 1.1em/0.35em
    // margins, strong is only 500, list gutter is 1.25rem, code blocks use the
    // 12px chat-code size in a 10.4px-radius card with 8/9.6 padding, rules
    // breathe 1.5rem, and quote text is muted.
    let chat_base = 13.0f32;
    let h = |em: f32| rune::TextStyle {
        size: chat_base * em,
        weight: 600.0,
        line_height: chat_base * em * 1.25,
        ..k.ty.body
    };
    let style = rune_kit::markdown::MarkdownStyle::from_kit(k)
        .heading_font(1, h(1.75))
        .heading_font(2, h(1.55))
        .heading_font(3, h(1.35))
        .heading_font(4, h(1.2))
        .heading_margin(1, 25.0, 8.0)
        .heading_margin(2, 22.2, 7.0)
        .heading_margin(3, 19.3, 6.1)
        .heading_margin(4, 17.2, 5.5)
        .strong_weight(500.0)
        .list(20.0, 4.0)
        .rule_margin(24.0, 24.0)
        .quote(t.border, 2.0, 12.8, t.muted_foreground)
        .link(t.accent_orange)
        .inline_code_font(0.923, 400.0)
        .inline_code_bg(t.foreground.alpha(0.03))
        .code_block_font(rune::TextStyle { size: 12.0, line_height: 18.0, ..k.ty.mono })
        .code_block_radius(10.4)
        .code_block_padding(9.6, 8.0)
        .code_margin(10.4, 10.4)
        .paragraph_margin(0.0, 10.4)
        // Live-measured upstream table: borderless rows separated by hairlines
        // (fg 9%, header rule fg 20%), header text muted 65% at weight 500,
        // cell padding 7.2 vertical with no horizontal inset.
        .table_outline(None)
        .table_rules(t.foreground.alpha(0.09))
        .table_header_rule(t.foreground.alpha(0.2))
        .table_column_rules(None)
        .table_cell_padding(16.0, 7.2)
        .table_flush_left(true)
        .table_header_fill(if dark { t.background } else { crate::theme::c("#ffffff") })
        .table_header_text(t.foreground.alpha(0.65))
        .table_header_weight(500.0);
    chat_markdown(src).style(style).build(k).w_full().max_w(704.0).min_w(0.0)
}

/// Assistant message body with ```synara-visual fences expanded into their
/// rendered visuals. A visual whose id never appears in the body is placed
/// above the text, matching upstream's unplaced-visual rule.
pub fn render_assistant_content(
    body: &str,
    visuals: &[crate::state::VisualRow],
    key: &str,
    s: &ShellState,
    k: &Kit,
) -> El {
    let fence = "```synara-visual";
    let mut parts: Vec<El> = Vec::new();
    let mut rest = body;
    let mut seg = 0usize;
    // unplaced visuals go above the reply text
    for v in visuals {
        if v.visual_id.is_empty() || !body.contains(v.visual_id.as_str()) {
            if let Some(spec) = &v.spec {
                parts.push(render_visual(spec, &v.format, &format!("{key}-unplaced-{}", v.visual_id), s, k));
            }
        }
    }
    loop {
        let Some(start) = rest.find(fence) else { break };
        let before = &rest[..start];
        if !before.trim().is_empty() {
            parts.push(el().key(format!("{key}-seg{seg}")).child(chat_md(before.to_string(), k, s.ui_dark_theme())).into());
            seg += 1;
        }
        let after = &rest[start + fence.len()..];
        // fence body: newline, visual id line, closing ```
        let trimmed = after.trim_start_matches('\n');
        let end = trimmed.find("```").unwrap_or(trimmed.len());
        let vid = trimmed[..end].trim().to_string();
        if let Some(v) = visuals.iter().find(|v| v.visual_id == vid) {
            if let Some(spec) = &v.spec {
                parts.push(render_visual(spec, &v.format, &format!("{key}-vis{seg}"), s, k));
            }
        }
        rest = &trimmed[end..].trim_start_matches('`');
    }
    if !rest.trim().is_empty() {
        parts.push(el().key(format!("{key}-seg{seg}")).w_full().min_w(0.0).child(chat_md(rest.to_string(), k, s.ui_dark_theme())).into());
    }
    if parts.is_empty() {
        parts.push(el().key(format!("{key}-segx")).w_full().min_w(0.0).child(chat_md(body.to_string(), k, s.ui_dark_theme())).into());
    }
    let mut wrap = col().key(format!("{key}-content")).gap(6.0).w_full().max_w(704.0).min_w(0.0);
    for (pi, p) in parts.into_iter().enumerate() {
        wrap = wrap.child(el().key(format!("{key}-part{pi}")).w_full().min_w(0.0).child(p));
    }
    wrap.into()
}
