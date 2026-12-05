//! GPUI rendering of inline visual component specs (`synara_show_visual`).
//! The source document is a JSON object with a `blocks` array
//! (tsref/inlineVisualSpec.ts); blocks render natively in reading order.
//! This stage covers the reading blocks — markdown, stats, table, list,
//! callout, bar-chart, compare and line-chart — plus choices, whose rows send
//! the reader's next message through the composer. Calculator and tabs need
//! interactivity their stages bring, so they render as nothing; unknown types
//! are skipped too, keeping an older shell forward compatible with a newer
//! agent.
//!
//! The look follows the transcript's typography (13px body, muted secondary
//! ink) and the theme's semantic tone tokens, like the synbot activity cards.

use super::*;
use gpui_kit::component::text::TextView;
use serde::Deserialize;

// ---- spec types ---------------------------------------------------------
//
// Every field defaults, so a block missing an optional (or newly added)
// field never takes the whole spec down with it. Small vocabularies (tone,
// trend, format, style, status) stay strings for the same reason.

/// A component spec document. `blocks` is required: that field is what
/// marks the source as a spec rather than an HTML visual (or other JSON).
#[derive(Clone, Debug, Deserialize)]
struct Spec {
    blocks: Vec<Block>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type")]
enum Block {
    #[serde(rename = "markdown")]
    Markdown(MarkdownBlock),
    #[serde(rename = "stats")]
    Stats(StatsBlock),
    #[serde(rename = "table")]
    Table(TableBlock),
    #[serde(rename = "list")]
    List(ListBlock),
    #[serde(rename = "callout")]
    Callout(CalloutBlock),
    #[serde(rename = "bar-chart")]
    BarChart(BarChartBlock),
    #[serde(rename = "compare")]
    Compare(CompareBlock),
    #[serde(rename = "line-chart")]
    LineChart(LineChartBlock),
    #[serde(rename = "choices")]
    Choices(ChoicesBlock),
    #[serde(rename = "tabs")]
    Tabs(TabsBlock),
    #[serde(rename = "calculator")]
    Calculator(CalculatorBlock),
    /// Calculator, tabs, and types this build does not know yet.
    #[serde(other)]
    Unsupported,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct MarkdownBlock {
    text: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct StatsBlock {
    items: Vec<StatItem>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct StatItem {
    label: String,
    value: String,
    /// A short change or context line under the value, such as
    /// "+12% vs last week".
    detail: Option<String>,
    /// "up" | "down" | "flat".
    trend: Option<String>,
    tone: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TableBlock {
    title: Option<String>,
    columns: Vec<TableColumn>,
    rows: Vec<Vec<TableCell>>,
    /// Index of the row to emphasize.
    highlight_row: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct TableColumn {
    label: String,
    /// "text" | "number" | "percent". Numbers right-align; percent appends
    /// "%".
    format: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum TableCell {
    Text(String),
    Number(f64),
    Null,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ListBlock {
    title: Option<String>,
    /// "bullets" | "numbered" | "checklist" | "steps".
    style: Option<String>,
    items: Vec<ListItem>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ListItem {
    title: String,
    detail: Option<String>,
    /// checklist: done starts ticked. steps: the item's state on the rail.
    /// "done" | "current" | "pending" | "failed".
    status: Option<String>,
    tone: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CalloutBlock {
    /// "info" | "success" | "warning" | "danger".
    tone: Option<String>,
    title: Option<String>,
    text: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct BarChartBlock {
    title: Option<String>,
    /// Shown after each value, such as "ms" or "%".
    unit: Option<String>,
    items: Vec<BarChartItem>,
    /// Bars keep the given order unless this is "value", which sorts them
    /// largest first.
    sort: Option<String>,
    /// Legend names for the baseline and value bars, such as "Before" and
    /// "After".
    baseline_label: Option<String>,
    value_label: Option<String>,
    /// Which direction of change is good; colors each item's change from its
    /// baseline. "lower" | "higher".
    better: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct BarChartItem {
    label: String,
    value: f64,
    /// The earlier value ("before") of a before/after comparison, drawn as a
    /// faint bar above the main one.
    baseline: Option<f64>,
    /// The one bar that matters; the rest stay muted.
    highlight: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CompareBlock {
    options: Vec<CompareOption>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CompareOption {
    title: String,
    subtitle: Option<String>,
    /// The recommended option; at most one sets it.
    highlight: Option<bool>,
    points: Vec<ComparePoint>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ComparePoint {
    label: String,
    value: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct LineChartBlock {
    title: Option<String>,
    unit: Option<String>,
    /// X-axis labels; every series has one value (or null for a gap) per
    /// label.
    labels: Vec<String>,
    series: Vec<LineSeries>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct LineSeries {
    name: String,
    values: Vec<Option<f64>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ChoicesBlock {
    /// A question or lead-in above the options.
    prompt: Option<String>,
    options: Vec<ChoiceOption>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct ChoiceOption {
    label: String,
    description: Option<String>,
    /// What a click sends as the reader's next message; defaults to the label.
    message: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct TabsBlock {
    tabs: Vec<TabItem>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct TabItem {
    label: String,
    blocks: Vec<Block>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CalculatorBlock {
    title: Option<String>,
    inputs: Vec<CalculatorInput>,
    outputs: Vec<CalculatorOutput>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CalculatorInput {
    id: String,
    label: String,
    value: f64,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
    unit: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CalculatorOutput {
    id: Option<String>,
    label: String,
    formula: String,
    unit: Option<String>,
    prefix: Option<String>,
    decimals: Option<usize>,
    emphasis: Option<bool>,
}

// ---- entry point --------------------------------------------------------

/// Render a visual source into an element, or None when the source is not a
/// spec document (an HTML visual, or a spec that failed to parse). A spec
/// whose blocks are all unimplemented still renders — as an empty column —
/// so unknown block types skip silently.
pub fn render_visual(
    source: &str,
    theme: &Theme,
    tab_state: &std::collections::HashMap<String, usize>,
    calc_state: &std::collections::HashMap<String, f64>,
    cx: &mut Context<Native>,
) -> Option<AnyElement> {
    let spec: Spec = serde_json::from_str(source.trim()).ok()?;
    // Keyed by source so two visuals never share one TextView's keyed state
    // while re-renders of the same visual keep theirs.
    let tag = source_tag(source);
    let mut column = v_flex().w_full().min_w_0().gap(px(10.));
    for (index, block) in spec.blocks.iter().enumerate() {
        let element = render_block_dispatch(block, theme, tag, index, tab_state, calc_state, cx);
        if let Some(element) = element {
            column = column.child(element);
        }
    }
    Some(column.into_any_element())
}

fn source_tag(source: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

/// Dispatch one block to its renderer. Shared by the top level and by tabs,
/// whose panes hold leaf blocks of the same shapes.
fn render_block_dispatch(
    block: &Block,
    theme: &Theme,
    tag: u64,
    index: usize,
    tab_state: &std::collections::HashMap<String, usize>,
    calc_state: &std::collections::HashMap<String, f64>,
    cx: &mut Context<Native>,
) -> Option<AnyElement> {
    match block {
        Block::Markdown(block) => render_markdown(block, theme, tag, index),
        Block::Stats(block) => render_stats(block, theme),
        Block::Table(block) => render_table(block, theme),
        Block::List(block) => render_list(block, theme),
        Block::Callout(block) => render_callout(block, theme),
        Block::BarChart(block) => render_bar_chart(block, theme),
        Block::Compare(block) => render_compare(block, theme),
        Block::LineChart(block) => render_line_chart(block, theme),
        Block::Choices(block) => render_choices(block, theme, tag, index, cx),
        Block::Tabs(block) => render_tabs(block, theme, tag, index, tab_state, calc_state, cx),
        Block::Calculator(block) => render_calculator(block, theme, tag, index, calc_state, cx),
        Block::Unsupported => None,
    }
}

// ---- blocks -------------------------------------------------------------

fn render_markdown(
    block: &MarkdownBlock,
    theme: &Theme,
    tag: u64,
    index: usize,
) -> Option<AnyElement> {
    if block.text.trim().is_empty() {
        return None;
    }
    // Same renderer and style as transcript markdown, so block typography
    // matches the reply it sits in.
    Some(
        div()
            .w_full()
            .text_size(px(13.))
            .line_height(relative(1.625))
            .child(
                TextView::markdown(
                    ElementId::Name(format!("vis-md-{tag:016x}-{index}").into()),
                    block.text.clone(),
                )
                .style(markdown_style_with_heading(theme.is_dark(), None))
                .selectable(true),
            )
            .into_any_element(),
    )
}

fn render_stats(block: &StatsBlock, theme: &Theme) -> Option<AnyElement> {
    if block.items.is_empty() {
        return None;
    }
    let mut row = crate::rtl::h_flex_dir()
        .w_full()
        .items_stretch()
        .flex_wrap()
        .gap(px(8.));
    for item in &block.items {
        let ink = item
            .tone
            .as_deref()
            .map(|tone| tone_color(tone, theme))
            .unwrap_or(theme.foreground);
        let mut tile = v_flex()
            .flex_basis(px(112.))
            .flex_grow_1()
            .flex_shrink_1()
            .min_w(px(96.))
            .gap(px(1.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .bg(theme.secondary)
            .child(
                div()
                    .text_size(px(19.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink)
                    .child(item.value.clone()),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child(item.label.clone()),
            );
        // Trend arrows stay minimal: direction only, tone carries the color.
        let trend = match item.trend.as_deref() {
            Some("up") => Some("\u{25b2}"),
            Some("down") => Some("\u{25bc}"),
            Some("flat") => Some("\u{25a0}"),
            _ => None,
        };
        if trend.is_some() || item.detail.is_some() {
            let mut line = crate::rtl::h_flex_dir().gap(px(3.));
            if let Some(trend) = trend {
                line = line.child(div().text_size(px(9.)).text_color(ink).child(trend));
            }
            if let Some(detail) = &item.detail {
                line = line.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(detail.clone()),
                );
            }
            tile = tile.child(line);
        }
        row = row.child(tile);
    }
    Some(row.into_any_element())
}

fn render_table(block: &TableBlock, theme: &Theme) -> Option<AnyElement> {
    if block.columns.is_empty() {
        return None;
    }
    let mut column = v_flex().w_full().min_w_0();
    if let Some(title) = &block.title {
        column = column.child(
            div()
                .pb(px(5.))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title.clone()),
        );
    }
    let mut header = crate::rtl::h_flex_dir()
        .w_full()
        .gap(px(8.))
        .px(px(6.))
        .py(px(4.))
        .border_b_1()
        .border_color(theme.border);
    for definition in &block.columns {
        let mut cell = div()
            .flex_1()
            .min_w_0()
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground);
        if is_numeric_format(definition.format.as_deref()) {
            cell = cell.text_right();
        }
        header = header.child(cell.child(definition.label.clone()));
    }
    column = column.child(header);
    for (row_index, row) in block.rows.iter().enumerate() {
        let mut row_el = crate::rtl::h_flex_dir()
            .w_full()
            .gap(px(8.))
            .px(px(6.))
            .py(px(5.));
        if block.highlight_row == Some(row_index as i64) {
            row_el = row_el.bg(theme.accent.opacity(0.10)).rounded(px(4.));
        }
        let empty = TableCell::Null;
        for (cell_index, definition) in block.columns.iter().enumerate() {
            let cell = row.get(cell_index).unwrap_or(&empty);
            let mut cell_el = div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5))
                .text_color(theme.foreground)
                .child(table_cell_text(cell, definition.format.as_deref()));
            if is_numeric_format(definition.format.as_deref()) {
                cell_el = cell_el.text_right();
            }
            row_el = row_el.child(cell_el);
        }
        if row_index + 1 < block.rows.len() {
            row_el = row_el.border_b_1().border_color(theme.border.opacity(0.5));
        }
        column = column.child(row_el);
    }
    Some(column.into_any_element())
}

fn render_list(block: &ListBlock, theme: &Theme) -> Option<AnyElement> {
    if block.items.is_empty() {
        return None;
    }
    let style = block.style.as_deref().unwrap_or("bullets");
    let numbered = matches!(style, "numbered" | "steps");
    let mut column = v_flex().w_full().min_w_0().gap(px(6.));
    if let Some(title) = &block.title {
        column = column.child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title.clone()),
        );
    }
    for (index, item) in block.items.iter().enumerate() {
        let status = item.status.as_deref();
        let status_ink = match status {
            Some("done") => Some(theme.success),
            Some("current") => Some(theme.accent),
            Some("failed") => Some(theme.danger),
            _ => None,
        };
        let tone_ink = item.tone.as_deref().map(|tone| tone_color(tone, theme));
        let (marker, marker_ink) = match style {
            "checklist" => (
                match status {
                    Some("done") => "\u{2713}",
                    Some("current") => "\u{25b8}",
                    Some("failed") => "\u{2717}",
                    _ => "\u{25cb}",
                }
                .to_string(),
                status_ink.unwrap_or(theme.muted_foreground),
            ),
            "steps" => (
                format!("{}.", index + 1),
                status_ink.unwrap_or(theme.muted_foreground),
            ),
            "numbered" => (
                format!("{}.", index + 1),
                tone_ink.unwrap_or(theme.muted_foreground),
            ),
            _ => (
                "\u{2022}".to_string(),
                tone_ink.unwrap_or(theme.muted_foreground),
            ),
        };
        let title_ink = tone_ink.unwrap_or(if status == Some("failed") {
            theme.danger
        } else {
            theme.foreground
        });
        let mut body = v_flex().flex_1().min_w_0().gap(px(1.)).child(
            div()
                .text_size(px(13.))
                .text_color(title_ink)
                .child(item.title.clone()),
        );
        if let Some(detail) = &item.detail {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(detail.clone()),
            );
        }
        column = column.child(
            crate::rtl::h_flex_dir()
                .w_full()
                .items_start()
                .gap(px(6.))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(if numbered { 20. } else { 16. }))
                        .text_size(px(12.))
                        .text_color(marker_ink)
                        .child(marker),
                )
                .child(body),
        );
    }
    Some(column.into_any_element())
}

fn render_callout(block: &CalloutBlock, theme: &Theme) -> Option<AnyElement> {
    if block.title.is_none() && block.text.trim().is_empty() {
        return None;
    }
    // Callouts have no neutral tone upstream; a missing one reads as info.
    let ink = match block.tone.as_deref() {
        Some("success") => theme.success,
        Some("warning") => theme.warning,
        Some("danger") => theme.danger,
        _ => theme.info,
    };
    let mut callout = v_flex()
        .w_full()
        .min_w_0()
        .gap(px(3.))
        .border_l_2()
        .border_color(ink)
        .rounded(px(6.))
        .bg(ink.opacity(0.07))
        .pl(px(10.))
        .pr(px(10.))
        .py(px(7.));
    if let Some(title) = &block.title {
        callout = callout.child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink)
                .child(title.clone()),
        );
    }
    if !block.text.trim().is_empty() {
        callout = callout.child(
            div()
                .text_size(px(13.))
                .text_color(theme.foreground)
                .child(block.text.clone()),
        );
    }
    Some(callout.into_any_element())
}

fn render_bar_chart(block: &BarChartBlock, theme: &Theme) -> Option<AnyElement> {
    if block.items.is_empty() {
        return None;
    }
    let mut column = v_flex().w_full().min_w_0().gap(px(6.));
    if let Some(title) = &block.title {
        column = column.child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title.clone()),
        );
    }
    if block.baseline_label.is_some() || block.value_label.is_some() {
        let mut legend = crate::rtl::h_flex_dir().w_full().flex_wrap().gap(px(12.));
        if let Some(label) = &block.value_label {
            legend = legend.child(legend_item(
                theme.muted_foreground.opacity(0.5),
                label,
                theme,
            ));
        }
        if let Some(label) = &block.baseline_label {
            legend = legend.child(legend_item(
                theme.muted_foreground.opacity(0.25),
                label,
                theme,
            ));
        }
        column = column.child(legend);
    }
    // Baselines share the scale with values so a faint bar never overflows
    // the track its value bar sits in.
    let max = block.items.iter().fold(0.0f64, |max, item| {
        max.max(item.value).max(item.baseline.unwrap_or(0.0))
    });
    for item in sorted_bar_items(&block.items, block.sort.as_deref()) {
        let mut track = v_flex()
            .flex_1()
            .min_w_0()
            .h(px(14.))
            .justify_center()
            .gap(px(2.))
            .rounded(px(3.))
            .overflow_hidden();
        if let Some(baseline) = item.baseline {
            track = track.child(bar_row(
                bar_fraction(baseline, max),
                theme.muted_foreground.opacity(0.25),
                2.0,
            ));
        }
        track = track.child(bar_row(
            bar_fraction(item.value, max),
            bar_fill(item, block.better.as_deref(), theme),
            if item.baseline.is_some() { 10.0 } else { 14.0 },
        ));
        let value_text = match block.unit.as_deref() {
            Some(unit) if !unit.is_empty() => format!("{}{unit}", format_number(item.value)),
            _ => format_number(item.value),
        };
        column = column.child(
            crate::rtl::h_flex_dir()
                .w_full()
                .gap(px(8.))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(120.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(item.label.clone()),
                )
                .child(track)
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .text_color(theme.foreground)
                        .child(value_text),
                ),
        );
    }
    Some(column.into_any_element())
}

fn render_compare(block: &CompareBlock, theme: &Theme) -> Option<AnyElement> {
    if block.options.is_empty() {
        return None;
    }
    let mut row = crate::rtl::h_flex_dir()
        .w_full()
        .items_stretch()
        .gap(px(10.));
    for option in &block.options {
        let highlighted = option.highlight.unwrap_or(false);
        let mut column = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(4.))
            .rounded(px(8.))
            .border_1()
            .border_color(if highlighted {
                theme.accent
            } else {
                theme.border
            })
            .px(px(10.))
            .py(px(8.))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if highlighted {
                        theme.accent
                    } else {
                        theme.foreground
                    })
                    .child(option.title.clone()),
            );
        if let Some(subtitle) = &option.subtitle {
            column = column.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child(subtitle.clone()),
            );
        }
        for point in &option.points {
            column = column.child(
                v_flex()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.muted_foreground)
                            .child(point.label.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.foreground)
                            .child(point.value.clone()),
                    ),
            );
        }
        row = row.child(column);
    }
    Some(row.into_any_element())
}

fn render_line_chart(block: &LineChartBlock, theme: &Theme) -> Option<AnyElement> {
    if block.labels.is_empty() || block.series.is_empty() {
        return None;
    }
    let mut column = v_flex().w_full().min_w_0().gap(px(6.));
    if let Some(title) = &block.title {
        let title = match block.unit.as_deref() {
            Some(unit) if !unit.is_empty() => format!("{title} ({unit})"),
            _ => title.clone(),
        };
        column = column.child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title),
        );
    }
    let mut legend = crate::rtl::h_flex_dir().w_full().flex_wrap().gap(px(12.));
    for (index, series) in block.series.iter().enumerate() {
        legend = legend.child(legend_item(series_color(index, theme), &series.name, theme));
    }
    column = column.child(legend);

    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for series in &block.series {
        for value in series.values.iter().flatten() {
            if value.is_finite() {
                low = low.min(*value);
                high = high.max(*value);
            }
        }
    }
    if !low.is_finite() || !high.is_finite() {
        low = 0.0;
        high = 1.0;
    }
    // 10% headroom above and below the data; a flat series gets a small band
    // around its value instead of a zero-height range.
    let pad = if high > low {
        (high - low) * 0.1
    } else {
        high.abs().max(1.0) * 0.1
    };
    let lo = low - pad;
    let hi = high + pad;
    let mid = (low + high) / 2.0;
    let label_count = block.labels.len();
    let grid_ink = theme.border.opacity(0.55);
    let paint_series: Vec<(Hsla, Vec<Option<f64>>)> = block
        .series
        .iter()
        .enumerate()
        .map(|(index, series)| (series_color(index, theme), series.values.clone()))
        .collect();

    let canvas_el = gpui::canvas(
        move |_bounds, _w, _cx| {},
        move |bounds, _pre, window, _cx| {
            let ox: f32 = bounds.origin.x.into();
            let oy: f32 = bounds.origin.y.into();
            let width: f32 = bounds.size.width.into();
            let height: f32 = bounds.size.height.into();
            if width <= 0.0 || height <= 0.0 {
                return;
            }
            for grid in [low, mid, high] {
                let y = chart_y(grid, lo, hi, oy, height);
                let mut builder = PathBuilder::stroke(px(1.0));
                builder.move_to(point(px(ox), px(y)));
                builder.line_to(point(px(ox + width), px(y)));
                if let Ok(path) = builder.build() {
                    window.paint_path(path, grid_ink);
                }
            }
            let last = label_count.saturating_sub(1).max(1) as f32;
            for (ink, values) in &paint_series {
                // Nulls split the series into separate paths so gaps stay
                // visible instead of being bridged.
                let mut pen: Option<PathBuilder> = None;
                let mut first = true;
                for (index, value) in values.iter().enumerate().take(label_count) {
                    match value {
                        Some(value) if value.is_finite() => {
                            let x = ox + (index as f32 / last) * width;
                            let y = chart_y(*value, lo, hi, oy, height);
                            let builder = pen.get_or_insert_with(|| PathBuilder::stroke(px(1.6)));
                            if first {
                                builder.move_to(point(px(x), px(y)));
                                first = false;
                            } else {
                                builder.line_to(point(px(x), px(y)));
                            }
                        }
                        _ => {
                            if let Some(builder) = pen.take() {
                                if let Ok(path) = builder.build() {
                                    window.paint_path(path, *ink);
                                }
                            }
                            first = true;
                        }
                    }
                }
                if let Some(builder) = pen.take() {
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, *ink);
                    }
                }
            }
        },
    )
    .w_full()
    .h(px(140.));
    column = column.child(canvas_el);

    let mut axis = crate::rtl::h_flex_dir().w_full().justify_between();
    for index in axis_label_indices(label_count) {
        let label = block.labels.get(index).cloned().unwrap_or_default();
        axis = axis.child(
            div()
                .text_size(px(10.))
                .text_color(theme.muted_foreground)
                .child(label),
        );
    }
    column = column.child(axis);
    Some(column.into_any_element())
}

/// Quick replies: a prompt line, then one clickable row per option. A click
/// puts the option's message (its label when there is none) in the composer
/// and sends it as the reader's next turn, matching upstream.
fn render_choices(
    block: &ChoicesBlock,
    theme: &Theme,
    tag: u64,
    index: usize,
    cx: &mut Context<Native>,
) -> Option<AnyElement> {
    if block.options.is_empty() {
        return None;
    }
    let mut column = v_flex().w_full().min_w_0().gap(px(6.));
    if let Some(prompt) = &block.prompt {
        if !prompt.trim().is_empty() {
            column = column.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(prompt.clone()),
            );
        }
    }
    for (option_index, option) in block.options.iter().enumerate() {
        let message = option
            .message
            .clone()
            .unwrap_or_else(|| option.label.clone());
        let mut row = v_flex()
            .id(ElementId::Name(
                format!("vis-choice-{tag:016x}-{index}-{option_index}").into(),
            ))
            .w_full()
            .min_w_0()
            .gap(px(1.))
            .p(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .cursor_pointer()
            .role(gpui::Role::Button)
            .aria_label(option.label.clone())
            .hover(|d| d.bg(theme.secondary))
            .on_click(cx.listener(move |this, _ev, w, cx| {
                this.composer
                    .update(cx, |s, cx| s.set_value(message.clone(), w, cx));
                this.send(w, cx);
            }))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(option.label.clone()),
            );
        if let Some(description) = &option.description {
            if !description.trim().is_empty() {
                row = row.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.muted_foreground)
                        .child(description.clone()),
                );
            }
        }
        column = column.child(row);
    }
    Some(column.into_any_element())
}

/// Tabs: a row of labels switching panes of leaf blocks. The selection lives
/// in `visual_tab_state` on the shell keyed by visual tag and block index, so
/// re-renders keep it and two visuals never share it.
fn render_tabs(
    block: &TabsBlock,
    theme: &Theme,
    tag: u64,
    index: usize,
    tab_state: &std::collections::HashMap<String, usize>,
    calc_state: &std::collections::HashMap<String, f64>,
    cx: &mut Context<Native>,
) -> Option<AnyElement> {
    if block.tabs.len() < 2 {
        return None;
    }
    let state_key = format!("{tag:016x}-{index}");
    let selected = tab_state
        .get(&state_key)
        .copied()
        .unwrap_or(0)
        .min(block.tabs.len() - 1);
    let mut row = crate::rtl::h_flex_dir().w_full().min_w_0().gap(px(2.));
    for (tab_index, tab) in block.tabs.iter().enumerate() {
        let key = state_key.clone();
        let is_selected = tab_index == selected;
        let mut btn = div()
            .id(ElementId::Name(
                format!("vis-tab-{tag:016x}-{index}-{tab_index}").into(),
            ))
            .px(px(10.))
            .py(px(6.))
            .rounded(px(6.))
            .cursor_pointer()
            .role(gpui::Role::Button)
            .aria_label(format!("Tab: {}", tab.label))
            .text_size(px(12.))
            .on_click(cx.listener(move |this, _ev, _w, cx| {
                this.visual_tab_state.insert(key.clone(), tab_index);
                cx.notify();
            }));
        btn = if is_selected {
            btn.bg(theme.secondary)
                .text_color(theme.foreground)
                .font_weight(FontWeight::MEDIUM)
        } else {
            btn.text_color(theme.muted_foreground)
                .hover(|d| d.bg(theme.secondary.opacity(0.5)))
        };
        row = row.child(btn.child(tab.label.clone()));
    }
    let mut pane = v_flex().w_full().min_w_0().gap(px(10.)).mt(px(6.));
    for (leaf_index, leaf) in block.tabs[selected].blocks.iter().enumerate() {
        let leaf_key_index = index * 1000 + leaf_index + 1;
        if let Some(element) = render_block_dispatch(leaf, theme, tag, leaf_key_index, tab_state, calc_state, cx) {
            pane = pane.child(element);
        }
    }
    Some(
        v_flex()
            .w_full()
            .min_w_0()
            .child(row)
            .child(pane)
            .into_any_element(),
    )
}

/// Calculator: labeled inputs the reader edits, outputs recomputed live from
/// the formulas. Values live in `visual_calc_values` keyed by visual tag,
/// block index and input id. The native stepper (+/-) stands in for the web
/// slider/number input: bounded inputs also show their position in range.
fn render_calculator(
    block: &CalculatorBlock,
    theme: &Theme,
    tag: u64,
    index: usize,
    calc_state: &std::collections::HashMap<String, f64>,
    cx: &mut Context<Native>,
) -> Option<AnyElement> {
    if block.inputs.is_empty() || block.outputs.is_empty() {
        return None;
    }
    let key = |input_id: &str| format!("{tag:016x}-{index}-{input_id}");
    let mut values: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for input in &block.inputs {
        let current = calc_state.get(&key(&input.id)).copied().unwrap_or(input.value);
        values.insert(input.id.clone(), current);
    }

    let mut column = v_flex().w_full().min_w_0().gap(px(8.));
    if let Some(title) = &block.title {
        if !title.trim().is_empty() {
            column = column.child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(title.clone()),
            );
        }
    }

    for input in &block.inputs {
        let current = values[&input.id];
        let bounded = input.min.is_some() && input.max.is_some();
        let step = input.step.unwrap_or_else(|| {
            if bounded {
                default_step(input.min.unwrap(), input.max.unwrap())
            } else {
                1.0
            }
        });
        let input_key = key(&input.id);
        let (min, max) = (input.min, input.max);
        let clamp_value = move |v: f64| -> f64 {
            let mut v = v;
            if let Some(lo) = min {
                v = v.max(lo);
            }
            if let Some(hi) = max {
                v = v.min(hi);
            }
            v
        };
        let key_minus = input_key.clone();
        let key_plus = input_key.clone();
        let minus = div()
            .id(ElementId::Name(
                format!("vis-calc-minus-{tag:016x}-{index}-{}", input.id).into(),
            ))
            .px(px(8.))
            .py(px(2.))
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border)
            .cursor_pointer()
            .role(gpui::Role::Button)
            .aria_label(format!("Decrease {}", input.label))
            .text_color(theme.foreground)
            .hover(|d| d.bg(theme.secondary))
            .on_click(cx.listener(move |this, _ev, _w, cx| {
                let cur = this
                    .visual_calc_values
                    .get(&key_minus)
                    .copied()
                    .unwrap_or(current);
                this.visual_calc_values
                    .insert(key_minus.clone(), clamp_value(cur - step));
                cx.notify();
            }))
            .child("−");
        let plus = div()
            .id(ElementId::Name(
                format!("vis-calc-plus-{tag:016x}-{index}-{}", input.id).into(),
            ))
            .px(px(8.))
            .py(px(2.))
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border)
            .cursor_pointer()
            .role(gpui::Role::Button)
            .aria_label(format!("Increase {}", input.label))
            .text_color(theme.foreground)
            .hover(|d| d.bg(theme.secondary))
            .on_click(cx.listener(move |this, _ev, _w, cx| {
                let cur = this
                    .visual_calc_values
                    .get(&key_plus)
                    .copied()
                    .unwrap_or(current);
                this.visual_calc_values
                    .insert(key_plus.clone(), clamp_value(cur + step));
                cx.notify();
            }))
            .child("+");

        let mut control = crate::rtl::h_flex_dir()
            .gap(px(6.))
            .items_center()
            .child(minus)
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(format_calc_number(current, None, None, input.unit.as_deref())),
            )
            .child(plus);
        if bounded {
            let lo = input.min.unwrap();
            let hi = input.max.unwrap();
            let fraction = if hi > lo {
                ((current - lo) / (hi - lo)).clamp(0., 1.) as f32
            } else {
                0.
            };
            control = control.child(
                div().flex_1().h(px(4.)).rounded(px(2.)).bg(theme.border).child(
                    div()
                        .w(relative(fraction))
                        .h_full()
                        .rounded(px(2.))
                        .bg(theme.accent),
                ),
            );
        }

        column = column.child(
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(4.))
                .child(
                    crate::rtl::h_flex_dir()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .child(input.label.clone()),
                        ),
                )
                .child(control),
        );
    }

    // Outputs evaluate in order; an output id joins the visible names for the
    // formulas below it, matching upstream.
    let mut names: std::collections::HashSet<String> =
        block.inputs.iter().map(|i| i.id.clone()).collect();
    let mut eval_values = values.clone();
    let mut outputs_panel = v_flex()
        .w_full()
        .min_w_0()
        .gap(px(6.))
        .p(px(10.))
        .rounded(px(8.))
        .bg(theme.secondary);
    for output in &block.outputs {
        let compiled = crate::visual_formula::compile_inline_visual_formula(
            &output.formula,
            &names,
        );
        let result = match compiled {
            Ok(formula) => formula.evaluate(&eval_values),
            Err(_) => f64::NAN,
        };
        if let Some(id) = &output.id {
            names.insert(id.clone());
            eval_values.insert(id.clone(), result);
        }
        let formatted = format_calc_number(
            result,
            output.decimals,
            output.prefix.as_deref(),
            output.unit.as_deref(),
        );
        let emphasis = output.emphasis.unwrap_or(false);
        let value_text = if emphasis {
            div()
                .text_size(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(formatted)
        } else {
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(formatted)
        };
        let label_text = div()
            .text_size(px(12.))
            .text_color(theme.muted_foreground)
            .child(output.label.clone());
        let row = if emphasis {
            v_flex().gap(px(1.)).child(label_text).child(value_text)
        } else {
            v_flex()
                .gap(px(1.))
                .child(crate::rtl::h_flex_dir().justify_between().child(label_text).child(value_text))
        };
        outputs_panel = outputs_panel.child(row);
    }
    column = column.child(outputs_panel);
    Some(column.into_any_element())
}

/// About a hundred stops across the range, on a round number — ported from
/// upstream `defaultStep`.
fn default_step(min: f64, max: f64) -> f64 {
    let rough = (max - min) / 100.;
    if !(rough > 0.) {
        return 1.;
    }
    let magnitude = 10f64.powi(rough.log10().floor() as i32);
    [1., 2., 5., 10.]
        .map(|factor| factor * magnitude)
        .into_iter()
        .find(|step| *step >= rough)
        .unwrap_or(1.)
}

fn format_calc_number(
    value: f64,
    decimals: Option<usize>,
    prefix: Option<&str>,
    unit: Option<&str>,
) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    let body = match decimals {
        Some(d) => format!("{value:.d$}"),
        None => {
            let rounded = format!("{value:.2}");
            let trimmed = rounded.trim_end_matches('0').trim_end_matches('.');
            trimmed.to_string()
        }
    };
    format!(
        "{}{}{}",
        prefix.unwrap_or(""),
        body,
        unit.map(|u| format!(" {u}")).unwrap_or_default()
    )
}

// ---- shared helpers -----------------------------------------------------



/// Semantic tone -> theme ink. Unknown tones read as muted secondary ink so
/// a tone added upstream never loses the block.
fn tone_color(tone: &str, theme: &Theme) -> Hsla {
    match tone {
        "accent" => theme.accent,
        "success" => theme.success,
        "warning" => theme.warning,
        "danger" => theme.danger,
        "info" => theme.info,
        "neutral" => theme.foreground,
        _ => theme.muted_foreground,
    }
}

fn is_numeric_format(format: Option<&str>) -> bool {
    matches!(format, Some("number") | Some("percent"))
}

fn table_cell_text(cell: &TableCell, format: Option<&str>) -> String {
    let text = match cell {
        TableCell::Text(text) => text.clone(),
        TableCell::Number(number) => format_number(*number),
        TableCell::Null => "\u{2014}".to_string(),
    };
    if format == Some("percent") && !text.is_empty() && !text.ends_with('%') {
        format!("{text}%")
    } else {
        text
    }
}

fn format_number(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        String::new()
    }
}

/// Bars scale against the largest value or baseline so every bar fits the
/// same track.
fn bar_fraction(value: f64, max: f64) -> f32 {
    if !value.is_finite() || !max.is_finite() || max <= 0.0 {
        return 0.0;
    }
    (value.max(0.0) / max).min(1.0) as f32
}

/// "value" sorts bars largest first; every other value keeps the given
/// order.
fn sorted_bar_items<'a>(items: &'a [BarChartItem], sort: Option<&str>) -> Vec<&'a BarChartItem> {
    let mut ordered: Vec<&BarChartItem> = items.iter().collect();
    if sort == Some("value") {
        ordered.sort_by(|a, b| b.value.total_cmp(&a.value));
    }
    ordered
}

/// A bar's ink: highlighted bars take the accent, the rest stay muted. A
/// baseline comparison recolors the bar by whether the change is good.
fn bar_fill(item: &BarChartItem, better: Option<&str>, theme: &Theme) -> Hsla {
    let default = if item.highlight.unwrap_or(false) {
        theme.accent
    } else {
        theme.muted_foreground.opacity(0.5)
    };
    let Some(baseline) = item.baseline else {
        return default;
    };
    match better {
        Some("lower") if item.value < baseline => theme.success,
        Some("lower") if item.value > baseline => theme.danger,
        Some("higher") if item.value > baseline => theme.success,
        Some("higher") if item.value < baseline => theme.danger,
        _ => default,
    }
}

/// One proportional bar row: an invisible spacer takes the rest of the
/// track. Integer flex weights split it exactly without measuring the track.
fn bar_row(fraction: f32, ink: Hsla, height: f32) -> AnyElement {
    let fill = (fraction.clamp(0.0, 1.0) * 1000.0).round() as u32;
    let rest = 1000u32.saturating_sub(fill);
    crate::rtl::h_flex_dir()
        .w_full()
        .h(px(height))
        .child(
            div()
                .flex_basis(px(0.))
                .flex_grow(fill as f32)
                .h_full()
                .bg(ink),
        )
        .child(div().flex_basis(px(0.)).flex_grow(rest as f32).h_full())
        .into_any_element()
}

/// 6px legend swatch + 10px muted name.
fn legend_item(ink: Hsla, label: &str, theme: &Theme) -> AnyElement {
    crate::rtl::h_flex_dir()
        .gap(px(5.))
        .child(
            div()
                .flex_shrink_0()
                .w(px(6.))
                .h(px(6.))
                .rounded(px(3.))
                .bg(ink),
        )
        .child(
            div()
                .text_size(px(10.))
                .text_color(theme.muted_foreground)
                .child(label.to_string()),
        )
        .into_any_element()
}

/// Line-chart ink by series index: the theme accent, then fixed hues chosen
/// to stay apart on both light and dark surfaces (green/amber/red/violet/cyan).
fn series_color(index: usize, theme: &Theme) -> Hsla {
    match index {
        // The brand accent is a high-lightness salmon that nearly vanishes
        // against a light surface, so chart ink pulls it toward readable
        // contrast: darker in light mode, lighter in dark mode.
        0 => {
            let mut ink = theme.accent;
            if theme.is_dark() {
                ink.l = ink.l.max(0.62);
            } else {
                ink.l = ink.l.min(0.5);
            }
            ink
        }
        1 => hsla(0.38, 0.62, 0.46, 1.0),
        2 => hsla(0.10, 0.80, 0.52, 1.0),
        3 => hsla(0.0, 0.66, 0.56, 1.0),
        4 => hsla(0.75, 0.55, 0.60, 1.0),
        _ => hsla(0.52, 0.55, 0.48, 1.0),
    }
}

/// Plot a value into a canvas: low sits at the bottom, high at the top.
fn chart_y(value: f64, low: f64, high: f64, top: f32, height: f32) -> f32 {
    let span = high - low;
    let normalized = if span > 0.0 {
        ((value - low) / span).clamp(0.0, 1.0)
    } else {
        0.5
    };
    top + (1.0 - normalized as f32) * height
}

/// First/middle/last x labels, deduped for short axes.
fn axis_label_indices(len: usize) -> Vec<usize> {
    let mut indices = Vec::new();
    if len > 0 {
        for index in [0, len / 2, len - 1] {
            if !indices.contains(&index) {
                indices.push(index);
            }
        }
    }
    indices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_fixture_parse() {
        let src = std::fs::read_to_string("/tmp/spec-test.json").unwrap();
        let r: Result<Spec, _> = serde_json::from_str(src.trim());
        if let Err(e) = &r {
            panic!("PARSE ERR: {}", e);
        }
    }

    #[test]
    fn simple_blocks_parse_with_camel_case_fields() {
        let source = r#"{"blocks":[
            {"type":"markdown","text":"Hello"},
            {"type":"stats","items":[{"label":"Users","value":"1,204","detail":"+12% vs last week","trend":"up","tone":"success"}]},
            {"type":"table","title":"Rows","columns":[{"label":"Name"},{"label":"Share","format":"percent"}],"rows":[["a",12.5],["b",null]],"highlightRow":1},
            {"type":"list","title":"Plan","style":"checklist","items":[{"title":"Ship","status":"done","detail":"today","tone":"accent"}]},
            {"type":"callout","tone":"warning","title":"Careful","text":"Read this"}
        ]}"#;
        let spec: Spec = serde_json::from_str(source).expect("spec parses");
        assert_eq!(spec.blocks.len(), 5);
        match &spec.blocks[2] {
            Block::Table(table) => {
                assert_eq!(table.highlight_row, Some(1));
                assert_eq!(table.columns[1].format.as_deref(), Some("percent"));
                assert!(matches!(table.rows[1][1], TableCell::Null));
                assert!(matches!(table.rows[0][1], TableCell::Number(_)));
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn unimplemented_and_unknown_blocks_are_skipped() {
        let source = r#"{"blocks":[
            {"type":"tabs","tabs":[]},
            {"type":"gauge"},
            {"type":"markdown","text":"Hi"}
        ]}"#;
        let spec: Spec = serde_json::from_str(source).expect("spec parses");
        assert!(matches!(spec.blocks[0], Block::Unsupported));
        assert!(matches!(spec.blocks[1], Block::Unsupported));
        assert!(matches!(spec.blocks[2], Block::Markdown(_)));
    }

    #[test]
    fn chart_blocks_parse_with_camel_case_fields() {
        let source = r#"{"blocks":[
            {"type":"bar-chart","title":"Latency","unit":"ms","sort":"value","baselineLabel":"Before","valueLabel":"After","better":"lower","items":[{"label":"api","value":12.5,"baseline":9.5,"highlight":true}]},
            {"type":"compare","options":[{"title":"A","subtitle":"first","highlight":true,"points":[{"label":"cost","value":"$1"}]}]},
            {"type":"line-chart","title":"Trend","labels":["Mon","Tue","Wed"],"series":[{"name":"CPU","values":[1.5,null,2.0]}]}
        ]}"#;
        let spec: Spec = serde_json::from_str(source).expect("spec parses");
        match &spec.blocks[0] {
            Block::BarChart(block) => {
                assert_eq!(block.unit.as_deref(), Some("ms"));
                assert_eq!(block.sort.as_deref(), Some("value"));
                assert_eq!(block.baseline_label.as_deref(), Some("Before"));
                assert_eq!(block.value_label.as_deref(), Some("After"));
                assert_eq!(block.better.as_deref(), Some("lower"));
                assert_eq!(block.items[0].baseline, Some(9.5));
                assert_eq!(block.items[0].highlight, Some(true));
            }
            other => panic!("expected bar-chart, got {other:?}"),
        }
        match &spec.blocks[1] {
            Block::Compare(block) => {
                assert_eq!(block.options[0].subtitle.as_deref(), Some("first"));
                assert_eq!(block.options[0].highlight, Some(true));
                assert_eq!(block.options[0].points[0].value, "$1");
            }
            other => panic!("expected compare, got {other:?}"),
        }
        match &spec.blocks[2] {
            Block::LineChart(block) => {
                assert_eq!(block.labels.len(), 3);
                assert_eq!(block.series[0].values, vec![Some(1.5), None, Some(2.0)]);
            }
            other => panic!("expected line-chart, got {other:?}"),
        }
    }

    #[test]
    fn choices_parse_with_prompt_and_optional_fields() {
        let source = r#"{"blocks":[
            {"type":"choices","prompt":"What next?","options":[
                {"label":"Ship it","description":"Send the reply","message":"Ship this change"},
                {"label":"Hold"}
            ]}
        ]}"#;
        let spec: Spec = serde_json::from_str(source).expect("spec parses");
        match &spec.blocks[0] {
            Block::Choices(block) => {
                assert_eq!(block.prompt.as_deref(), Some("What next?"));
                assert_eq!(block.options.len(), 2);
                assert_eq!(block.options[0].label, "Ship it");
                assert_eq!(
                    block.options[0].description.as_deref(),
                    Some("Send the reply")
                );
                assert_eq!(
                    block.options[0].message.as_deref(),
                    Some("Ship this change")
                );
                assert_eq!(block.options[1].message, None);
            }
            other => panic!("expected choices, got {other:?}"),
        }
    }

    #[test]
    fn bar_fraction_scales_and_clamps() {
        assert!((bar_fraction(5.0, 10.0) - 0.5).abs() < f32::EPSILON);
        assert_eq!(bar_fraction(20.0, 10.0), 1.0);
        assert_eq!(bar_fraction(-2.0, 10.0), 0.0);
        assert_eq!(bar_fraction(0.0, 0.0), 0.0);
        assert_eq!(bar_fraction(f64::NAN, 10.0), 0.0);
    }

    #[test]
    fn sort_value_orders_bars_descending() {
        let items = vec![
            BarChartItem {
                label: "one".into(),
                value: 1.0,
                ..Default::default()
            },
            BarChartItem {
                label: "three".into(),
                value: 3.0,
                ..Default::default()
            },
            BarChartItem {
                label: "two".into(),
                value: 2.0,
                ..Default::default()
            },
        ];
        let labels = |sort: Option<&str>| {
            sorted_bar_items(&items, sort)
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(Some("value")), vec!["three", "two", "one"]);
        assert_eq!(labels(Some("none")), vec!["one", "three", "two"]);
        assert_eq!(labels(None), vec!["one", "three", "two"]);
    }

    #[test]
    fn chart_y_maps_low_to_bottom_and_high_to_top() {
        let (top, height) = (10.0, 100.0);
        assert!((chart_y(0.0, 0.0, 10.0, top, height) - 110.0).abs() < 0.01);
        assert!((chart_y(10.0, 0.0, 10.0, top, height) - 10.0).abs() < 0.01);
        assert!((chart_y(5.0, 0.0, 10.0, top, height) - 60.0).abs() < 0.01);
    }

    #[test]
    fn axis_labels_pick_first_middle_last() {
        assert_eq!(axis_label_indices(0), Vec::<usize>::new());
        assert_eq!(axis_label_indices(1), vec![0]);
        assert_eq!(axis_label_indices(2), vec![0, 1]);
        assert_eq!(axis_label_indices(5), vec![0, 2, 4]);
    }

    #[test]
    fn non_spec_sources_do_not_parse() {
        assert!(serde_json::from_str::<Spec>("<!doctype html><html></html>").is_err());
        assert!(serde_json::from_str::<Spec>(r#"{"html":"<p>hi</p>"}"#).is_err());
    }

    #[test]
    fn table_cells_follow_column_format() {
        assert_eq!(
            table_cell_text(&TableCell::Number(12.5), Some("percent")),
            "12.5%"
        );
        assert_eq!(table_cell_text(&TableCell::Number(12.0), None), "12");
        assert_eq!(
            table_cell_text(&TableCell::Text("12%".into()), Some("percent")),
            "12%"
        );
        assert_eq!(
            table_cell_text(&TableCell::Null, Some("number")),
            "\u{2014}"
        );
    }
}
