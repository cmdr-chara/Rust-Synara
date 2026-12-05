//! GPUI rendering of inline visual specs (`synara_show_visual`). The source
//! document is a JSON object with a `blocks` array; blocks render natively in
//! reading order. Block types that need interactivity or richer geometry
//! (charts, tabs, compare, calculator, choices) are skipped until their
//! stages land; unknown types are skipped for forward compatibility.

use super::*;
use gpui_kit::component::{h_flex, text::TextView, Theme};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Spec {
    #[serde(default)]
    blocks: Vec<Block>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum Block {
    #[serde(rename = "markdown")]
    Markdown { text: String },
    #[serde(rename = "callout")]
    Callout {
        #[serde(default)]
        tone: Option<String>,
        #[serde(default)]
        title: Option<String>,
        text: String,
    },
    #[serde(rename = "stats")]
    Stats {
        #[serde(default)]
        items: Vec<StatItem>,
    },
    #[serde(rename = "table")]
    Table {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        columns: Vec<TableColumn>,
        #[serde(default)]
        rows: Vec<Vec<serde_json::Value>>,
        #[serde(default, rename = "highlightRow")]
        highlight_row: Option<usize>,
    },
    #[serde(rename = "list")]
    List {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        style: Option<String>,
        #[serde(default)]
        items: Vec<ListItem>,
    },
    // Parsed so unknown-but-known blocks are skipped rather than failing the
    // whole spec; rendering lands in later stages.
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct StatItem {
    label: String,
    value: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    trend: Option<String>,
    #[serde(default)]
    tone: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TableColumn {
    label: String,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListItem {
    title: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    tone: Option<String>,
}

fn tone_color(tone: Option<&str>, theme: &Theme) -> Hsla {
    match tone {
        Some("accent") => theme.accent,
        Some("success") => theme.success,
        Some("warning") => theme.warning,
        Some("danger") => theme.danger,
        _ => theme.muted_foreground,
    }
}

fn cell_text(value: &serde_json::Value, format: Option<&str>) -> String {
    if value.is_null() {
        return "—".to_string();
    }
    let text = match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => {
            let raw = n.to_string();
            raw.strip_suffix(".0").unwrap_or(raw.as_str()).to_string()
        }
        other => other.to_string(),
    };
    if format == Some("percent") {
        format!("{text}%")
    } else {
        text
    }
}

fn is_numeric(format: Option<&str>) -> bool {
    matches!(format, Some("number") | Some("percent"))
}

/// Render a visual source document. Returns None when the source is not a
/// parseable spec (the caller treats it as an HTML document or a failure).
pub fn render_visual(source: &str, theme: &Theme) -> Option<AnyElement> {
    let spec: Spec = serde_json::from_str(source.trim()).ok()?;
    let mut col = v_flex().w_full().gap(px(10.));
    let mut any = false;
    for (idx, block) in spec.blocks.iter().enumerate() {
        if let Some(el) = render_block(block, theme, idx) {
            col = col.child(el);
            any = true;
        }
    }
    if !any {
        return None;
    }
    Some(col.into_any_element())
}

fn render_block(block: &Block, theme: &Theme, idx: usize) -> Option<AnyElement> {
    match block {
        Block::Markdown { text } => Some(
            div()
                .w_full()
                .text_size(px(13.))
                .line_height(relative(1.625))
                .child(
                    TextView::markdown(
                        ElementId::Name(format!("vis-md-{idx}").into()),
                        text.clone(),
                    )
                    .style(markdown_style(theme.is_dark()))
                    .selectable(true),
                )
                .into_any_element(),
        ),
        Block::Callout { tone, title, text } => {
            let color = tone_color(tone.as_deref(), theme);
            let mut inner = v_flex().gap(px(2.));
            if let Some(t) = title {
                inner = inner.child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t.clone()),
                );
            }
            inner = inner.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.foreground)
                    .child(text.clone()),
            );
            Some(
                div()
                    .w_full()
                    .border_l_2()
                    .border_color(color)
                    .pl(px(10.))
                    .py(px(2.))
                    .child(inner)
                    .into_any_element(),
            )
        }
        Block::Stats { items } => {
            if items.is_empty() {
                return None;
            }
            let mut row = div().w_full().flex().flex_wrap().gap(px(12.));
            for item in items {
                let value_color = if item.tone.is_some() {
                    tone_color(item.tone.as_deref(), theme)
                } else {
                    theme.foreground
                };
                let mut value_row = h_flex().gap(px(3.));
                if let Some(trend) = item.trend.as_deref() {
                    let (glyph, color) = match trend {
                        "up" => ("▲", theme.success),
                        "down" => ("▼", theme.danger),
                        _ => ("■", theme.muted_foreground),
                    };
                    value_row =
                        value_row.child(div().text_size(px(10.)).text_color(color).child(glyph));
                }
                value_row = value_row.child(
                    div()
                        .text_size(px(16.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(value_color)
                        .child(item.value.clone()),
                );
                let mut tile = v_flex().gap(px(1.)).min_w(px(72.));
                tile = tile.child(value_row);
                tile = tile.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(item.label.clone()),
                );
                if let Some(detail) = &item.detail {
                    tile = tile.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.muted_foreground)
                            .child(detail.clone()),
                    );
                }
                row = row.child(tile);
            }
            Some(row.into_any_element())
        }
        Block::Table {
            title,
            columns,
            rows,
            highlight_row,
        } => {
            if columns.is_empty() {
                return None;
            }
            let mut col = v_flex().w_full().gap(px(4.));
            if let Some(t) = title {
                col = col.child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t.clone()),
                );
            }
            let mut body = v_flex().w_full();
            let mut header = h_flex()
                .w_full()
                .items_start()
                .pb(px(3.))
                .border_b_1()
                .border_color(theme.border.opacity(0.5));
            for column in columns {
                let mut cell = div()
                    .flex_1()
                    .min_w_0()
                    .px(px(4.))
                    .text_size(px(11.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child(column.label.clone());
                if is_numeric(column.format.as_deref()) {
                    cell = cell.text_right();
                }
                header = header.child(cell);
            }
            body = body.child(header);
            for (ri, row) in rows.iter().enumerate() {
                let mut row_div = h_flex()
                    .w_full()
                    .items_start()
                    .py(px(4.))
                    .border_b_1()
                    .border_color(theme.border.opacity(0.35));
                if *highlight_row == Some(ri) {
                    row_div = row_div.bg(theme.accent.opacity(0.08)).rounded(px(4.));
                }
                for (ci, column) in columns.iter().enumerate() {
                    let value = row.get(ci).cloned().unwrap_or(serde_json::Value::Null);
                    let mut cell = div()
                        .flex_1()
                        .min_w_0()
                        .px(px(4.))
                        .text_size(px(12.))
                        .text_color(theme.foreground)
                        .child(cell_text(&value, column.format.as_deref()));
                    if is_numeric(column.format.as_deref()) {
                        cell = cell.text_right();
                    }
                    row_div = row_div.child(cell);
                }
                body = body.child(row_div);
            }
            col = col.child(body);
            Some(col.into_any_element())
        }
        Block::List {
            title,
            style,
            items,
        } => {
            if items.is_empty() {
                return None;
            }
            let style = style.as_deref().unwrap_or("bullets");
            let mut col = v_flex().w_full().gap(px(6.));
            if let Some(t) = title {
                col = col.child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t.clone()),
                );
            }
            let mut list = v_flex().w_full().gap(px(4.));
            for (i, item) in items.iter().enumerate() {
                let (prefix, prefix_color) = match style {
                    "numbered" => (format!("{}.", i + 1), theme.muted_foreground),
                    "checklist" | "steps" => match item.status.as_deref() {
                        Some("done") => ("✓".to_string(), theme.success),
                        Some("current") => ("▸".to_string(), theme.accent),
                        Some("failed") => ("✗".to_string(), theme.danger),
                        _ => ("○".to_string(), theme.muted_foreground),
                    },
                    _ => ("•".to_string(), theme.muted_foreground),
                };
                let title_color = if item.tone.is_some() {
                    tone_color(item.tone.as_deref(), theme)
                } else {
                    theme.foreground
                };
                let mut text = v_flex().flex_1().min_w_0().gap(px(1.));
                text = text.child(
                    div()
                        .text_size(px(12.))
                        .text_color(title_color)
                        .child(item.title.clone()),
                );
                if let Some(detail) = &item.detail {
                    text = text.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.muted_foreground)
                            .child(detail.clone()),
                    );
                }
                list = list.child(
                    h_flex()
                        .w_full()
                        .items_start()
                        .gap(px(6.))
                        .child(
                            div()
                                .min_w(px(12.))
                                .flex_shrink_0()
                                .text_size(px(12.))
                                .text_color(prefix_color)
                                .child(prefix),
                        )
                        .child(text),
                );
            }
            col = col.child(list);
            Some(col.into_any_element())
        }
        _ => None,
    }
}
