//! GPUI rendering of inline visual specs (`synara_show_visual`). The source
//! document is a JSON object with a `blocks` array; blocks render natively in
//! reading order. Block types that need interactivity or richer geometry
//! (charts, tabs, compare, calculator, choices) are skipped until their
//! stages land; unknown types are skipped for forward compatibility.

use super::*;
use gpui_kit::component::Theme;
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

/// Render a visual source document. Returns None when the source is not a
/// parseable spec (the caller treats it as an HTML document or a failure).
pub fn render_visual(source: &str, theme: &Theme) -> Option<AnyElement> {
    let spec: Spec = serde_json::from_str(source.trim()).ok()?;
    let mut col = v_flex().w_full().gap(px(10.));
    let mut any = false;
    for block in &spec.blocks {
        if let Some(el) = render_block(block, theme) {
            col = col.child(el);
            any = true;
        }
    }
    if !any {
        return None;
    }
    Some(col.into_any_element())
}

fn render_block(block: &Block, theme: &Theme) -> Option<AnyElement> {
    match block {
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
        // stats, table, list, markdown land in follow-up micro-tasks.
        _ => None,
    }
}
