//! Inline visuals: the component spec an agent publishes into its own thread
//! with `synara_show_visual`. Port of the upstream contracts and runtime
//! helpers (`inlineVisual.ts`, `inlineVisualSpec.ts`,
//! `inlineVisualFormula.ts`).
//!
//! The store wiring lives elsewhere; this module owns the shared contract:
//! the spec model and limits, spec/title/height validation, and the formula
//! compiler calculator blocks use. Nothing is wired into the gateway yet, so
//! the definitions are allowed to be unused until that slice lands.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

/// The gateway tool an agent calls to place a visual in its reply.
pub const INLINE_VISUAL_TOOL_NAME: &str = "synara_show_visual";
/// The activity kind recorded when a visual is shown.
pub const INLINE_VISUAL_ACTIVITY_KIND: &str = "visual.shown";

/// Kept well under the 1 MiB gateway request limit, since JSON escaping can
/// double HTML.
pub const INLINE_VISUAL_MAX_HTML_BYTES: usize = 256 * 1024;
pub const INLINE_VISUAL_MAX_TITLE_LENGTH: usize = 120;
pub const INLINE_VISUAL_MIN_HEIGHT: i64 = 80;
pub const INLINE_VISUAL_MAX_HEIGHT: i64 = 1600;
pub const INLINE_VISUAL_DEFAULT_HEIGHT: i64 = 320;

/// A turn may place at most this many visuals; the gateway tool refuses one
/// more.
pub const INLINE_VISUALS_PER_TURN_LIMIT: usize = 6;

/// JSON size limit for a component spec; specs carry data, not markup, so
/// they stay small.
pub const INLINE_VISUAL_MAX_SPEC_BYTES: usize = 64 * 1024;
pub const INLINE_VISUAL_MAX_BLOCKS: usize = 16;

/// The fenced block an agent writes in its reply to place a visual there,
/// with the visual id as its only line.
pub const INLINE_VISUAL_EMBED_FENCE: &str = "synara-visual";

/// Every block type a spec may hold, in schema order.
pub const INLINE_VISUAL_BLOCK_TYPES: &[&str] = &[
    "markdown",
    "stats",
    "bar-chart",
    "line-chart",
    "table",
    "list",
    "callout",
    "compare",
    "calculator",
    "choices",
    "tabs",
];

/// How the stored source is read: a component spec as JSON, or an HTML
/// document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InlineVisualFormat {
    Components,
    Html,
}

/// What the `visual.shown` activity carries. The source itself is fetched
/// separately.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineVisualActivityPayload {
    pub visual_id: String,
    /// Absent on visuals recorded before component specs existed, which are
    /// all HTML.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub format: Option<InlineVisualFormat>,
    pub title: String,
    /// The agent's expected height, reserved until the page reports its own.
    pub height: i64,
    pub byte_length: i64,
    pub sha256: String,
}

/// `InlineVisualId` shape, `^vis_[0-9a-f]{32}$`.
pub fn is_inline_visual_id(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("vis_") else {
        return false;
    };
    hex.len() == 32
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Trimmed non-empty, at most `INLINE_VISUAL_MAX_TITLE_LENGTH` characters.
pub fn validate_inline_visual_title(title: &str) -> Result<(), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("title must not be empty".to_string());
    }
    if title.chars().count() > INLINE_VISUAL_MAX_TITLE_LENGTH {
        return Err(format!(
            "title is {} characters, above the {INLINE_VISUAL_MAX_TITLE_LENGTH}-character limit",
            title.chars().count()
        ));
    }
    Ok(())
}

pub fn validate_inline_visual_height(height: i64) -> Result<(), String> {
    if !(INLINE_VISUAL_MIN_HEIGHT..=INLINE_VISUAL_MAX_HEIGHT).contains(&height) {
        return Err(format!(
            "height must be between {INLINE_VISUAL_MIN_HEIGHT} and {INLINE_VISUAL_MAX_HEIGHT}, got {height}"
        ));
    }
    Ok(())
}

/// The agent's requested height, or the default when it omitted one.
pub fn resolve_inline_visual_height(height: Option<i64>) -> Result<i64, String> {
    let height = height.unwrap_or(INLINE_VISUAL_DEFAULT_HEIGHT);
    validate_inline_visual_height(height)?;
    Ok(height)
}

pub fn validate_inline_visual_activity_payload(
    payload: &InlineVisualActivityPayload,
) -> Result<(), String> {
    if !is_inline_visual_id(&payload.visual_id) {
        return Err(format!("invalid visual id {:?}", payload.visual_id));
    }
    validate_inline_visual_title(&payload.title)?;
    validate_inline_visual_height(payload.height)?;
    if payload.byte_length < 0 || payload.byte_length as u64 > INLINE_VISUAL_MAX_HTML_BYTES as u64 {
        return Err(format!(
            "byteLength must be between 0 and {INLINE_VISUAL_MAX_HTML_BYTES}, got {}",
            payload.byte_length
        ));
    }
    if !is_sha256_hex(&payload.sha256) {
        return Err(format!("invalid sha256 {:?}", payload.sha256));
    }
    Ok(())
}

/// Refuses the visual that would exceed the per-turn budget.
pub fn validate_visuals_per_turn(count: usize) -> Result<(), String> {
    if count > INLINE_VISUALS_PER_TURN_LIMIT {
        return Err(format!(
            "a turn may show at most {INLINE_VISUALS_PER_TURN_LIMIT} visuals, got {count}"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Component spec
// ---------------------------------------------------------------------------

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Semantic tone. `accent` marks the one thing that matters; the rest are
/// statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InlineVisualTone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trend {
    Up,
    Down,
    Flat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarChartSort {
    None,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BetterDirection {
    Lower,
    Higher,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TableColumnFormat {
    Text,
    Number,
    Percent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListBlockStyle {
    Bullets,
    Numbered,
    Checklist,
    Steps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListItemStatus {
    Done,
    Current,
    Pending,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CalloutTone {
    Info,
    Success,
    Warning,
    Danger,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarkdownBlock {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatsBlock {
    pub items: Vec<StatItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatItem {
    pub label: String,
    pub value: String,
    /// A short change or context line under the value, such as
    /// "+12% vs last week".
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub trend: Option<Trend>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<InlineVisualTone>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BarChartBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    /// Shown after each value, such as "ms" or "%".
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub unit: Option<String>,
    pub items: Vec<BarChartItem>,
    /// Bars keep the given order unless this is "value", which sorts them
    /// largest first.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub sort: Option<BarChartSort>,
    /// Legend names for baselines and values, such as "Before" and "After".
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub baseline_label: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub value_label: Option<String>,
    /// Which direction of change is good; colors each item's change from its
    /// baseline.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub better: Option<BetterDirection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BarChartItem {
    pub label: String,
    pub value: f64,
    /// The earlier value ("before") of a before/after comparison, drawn as a
    /// faint bar above.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub baseline: Option<f64>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub highlight: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineChartBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub unit: Option<String>,
    /// X-axis labels; every series has one value (or null for a gap) per
    /// label.
    pub labels: Vec<String>,
    pub series: Vec<LineSeries>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineSeries {
    pub name: String,
    pub values: Vec<Option<f64>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<Vec<TableCell>>,
    /// Index of a row to emphasize.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub highlight_row: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableColumn {
    pub label: String,
    /// Numbers right-align and use tabular figures; percent appends "%".
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub format: Option<TableColumnFormat>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TableCell {
    Text(String),
    Number(f64),
    Null,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    /// checklist items can be ticked by the reader; steps show progress down
    /// a rail.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub style: Option<ListBlockStyle>,
    pub items: Vec<ListBlockItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListBlockItem {
    pub title: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<String>,
    /// checklist: done starts ticked. steps: the item's state on the rail.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub status: Option<ListItemStatus>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<InlineVisualTone>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalloutBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub tone: Option<CalloutTone>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompareBlock {
    pub options: Vec<CompareOption>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompareOption {
    pub title: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub subtitle: Option<String>,
    /// The recommended option; at most one should set it.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub highlight: Option<bool>,
    pub points: Vec<ComparePoint>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparePoint {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalculatorBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<String>,
    pub inputs: Vec<CalculatorInput>,
    pub outputs: Vec<CalculatorOutput>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalculatorInput {
    /// Name used in output formulas.
    pub id: String,
    pub label: String,
    pub value: f64,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub min: Option<f64>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub max: Option<f64>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub step: Option<f64>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub unit: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalculatorOutput {
    /// Lets later outputs use this result in their formulas.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    pub label: String,
    /// Arithmetic over input ids and earlier output ids: + - * / % ^,
    /// parentheses, min max round floor ceil abs sqrt.
    pub formula: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub unit: Option<String>,
    /// Leading currency or symbol, such as "$".
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub prefix: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub decimals: Option<i64>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub emphasis: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChoicesBlock {
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub prompt: Option<String>,
    pub options: Vec<ChoiceOption>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChoiceOption {
    pub label: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    /// What is sent as the reader's next message; defaults to the label.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabsBlock {
    pub tabs: Vec<InlineVisualTab>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InlineVisualTab {
    pub label: String,
    pub blocks: Vec<InlineVisualLeafBlock>,
}

/// A tab holds leaf blocks only, so specs stay one level deep. Deserializing
/// a `tabs` block into this wrapper is refused.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "InlineVisualBlock", into = "InlineVisualBlock")]
pub struct InlineVisualLeafBlock(InlineVisualBlock);

impl TryFrom<InlineVisualBlock> for InlineVisualLeafBlock {
    type Error = String;

    fn try_from(block: InlineVisualBlock) -> Result<Self, Self::Error> {
        if matches!(block, InlineVisualBlock::Tabs(_)) {
            return Err("tabs may not nest inside tabs".to_string());
        }
        Ok(Self(block))
    }
}

impl From<InlineVisualLeafBlock> for InlineVisualBlock {
    fn from(leaf: InlineVisualLeafBlock) -> Self {
        leaf.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum InlineVisualBlock {
    #[serde(rename = "markdown")]
    Markdown(MarkdownBlock),
    #[serde(rename = "stats")]
    Stats(StatsBlock),
    #[serde(rename = "bar-chart")]
    BarChart(BarChartBlock),
    #[serde(rename = "line-chart")]
    LineChart(LineChartBlock),
    #[serde(rename = "table")]
    Table(TableBlock),
    #[serde(rename = "list")]
    List(ListBlock),
    #[serde(rename = "callout")]
    Callout(CalloutBlock),
    #[serde(rename = "compare")]
    Compare(CompareBlock),
    #[serde(rename = "calculator")]
    Calculator(CalculatorBlock),
    #[serde(rename = "choices")]
    Choices(ChoicesBlock),
    #[serde(rename = "tabs")]
    Tabs(TabsBlock),
}

impl InlineVisualBlock {
    pub fn block_type(&self) -> &'static str {
        match self {
            InlineVisualBlock::Markdown(_) => "markdown",
            InlineVisualBlock::Stats(_) => "stats",
            InlineVisualBlock::BarChart(_) => "bar-chart",
            InlineVisualBlock::LineChart(_) => "line-chart",
            InlineVisualBlock::Table(_) => "table",
            InlineVisualBlock::List(_) => "list",
            InlineVisualBlock::Callout(_) => "callout",
            InlineVisualBlock::Compare(_) => "compare",
            InlineVisualBlock::Calculator(_) => "calculator",
            InlineVisualBlock::Choices(_) => "choices",
            InlineVisualBlock::Tabs(_) => "tabs",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InlineVisualSpec {
    pub blocks: Vec<InlineVisualBlock>,
}

/// Parses a spec exactly once: byte limit, JSON shape, then structural
/// limits. Any failure is a descriptive error string.
pub fn parse_inline_visual_spec(source: &str) -> Result<InlineVisualSpec, String> {
    if source.len() > INLINE_VISUAL_MAX_SPEC_BYTES {
        return Err(format!(
            "inline visual spec is {} bytes, above the {INLINE_VISUAL_MAX_SPEC_BYTES}-byte limit",
            source.len()
        ));
    }
    let spec: InlineVisualSpec = serde_json::from_str(source)
        .map_err(|error| format!("invalid inline visual spec: {error}"))?;
    validate_inline_visual_spec(&spec)?;
    Ok(spec)
}

/// Structural validation shared by every spec write path: list bounds, text
/// lengths, finite numbers, and the calculator id shape.
pub fn validate_inline_visual_spec(spec: &InlineVisualSpec) -> Result<(), String> {
    validate_list(&spec.blocks, 1, INLINE_VISUAL_MAX_BLOCKS, "blocks")?;
    for (index, block) in spec.blocks.iter().enumerate() {
        validate_block(block, &format!("blocks[{index}]"))?;
    }
    Ok(())
}

fn validate_block(block: &InlineVisualBlock, path: &str) -> Result<(), String> {
    match block {
        InlineVisualBlock::Markdown(block) => {
            validate_text(&block.text, 8_000, &format!("{path}.text"))
        }
        InlineVisualBlock::Stats(block) => validate_stats_block(block, path),
        InlineVisualBlock::BarChart(block) => validate_bar_chart_block(block, path),
        InlineVisualBlock::LineChart(block) => validate_line_chart_block(block, path),
        InlineVisualBlock::Table(block) => validate_table_block(block, path),
        InlineVisualBlock::List(block) => validate_list_block(block, path),
        InlineVisualBlock::Callout(block) => validate_callout_block(block, path),
        InlineVisualBlock::Compare(block) => validate_compare_block(block, path),
        InlineVisualBlock::Calculator(block) => validate_calculator_block(block, path),
        InlineVisualBlock::Choices(block) => validate_choices_block(block, path),
        InlineVisualBlock::Tabs(block) => validate_tabs_block(block, path),
    }
}

fn validate_stats_block(block: &StatsBlock, path: &str) -> Result<(), String> {
    validate_list(&block.items, 1, 6, &format!("{path}.items"))?;
    for (index, item) in block.items.iter().enumerate() {
        let path = format!("{path}.items[{index}]");
        validate_text(&item.label, 60, &format!("{path}.label"))?;
        validate_text(&item.value, 40, &format!("{path}.value"))?;
        validate_optional_text(&item.detail, 80, &format!("{path}.detail"))?;
    }
    Ok(())
}

fn validate_bar_chart_block(block: &BarChartBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.title, 120, &format!("{path}.title"))?;
    validate_optional_text(&block.unit, 12, &format!("{path}.unit"))?;
    validate_list(&block.items, 1, 40, &format!("{path}.items"))?;
    for (index, item) in block.items.iter().enumerate() {
        let path = format!("{path}.items[{index}]");
        validate_text(&item.label, 60, &format!("{path}.label"))?;
        validate_finite(item.value, &format!("{path}.value"))?;
        validate_optional_finite(item.baseline, &format!("{path}.baseline"))?;
    }
    validate_optional_text(&block.baseline_label, 24, &format!("{path}.baselineLabel"))?;
    validate_optional_text(&block.value_label, 24, &format!("{path}.valueLabel"))?;
    Ok(())
}

fn validate_line_chart_block(block: &LineChartBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.title, 120, &format!("{path}.title"))?;
    validate_optional_text(&block.unit, 12, &format!("{path}.unit"))?;
    validate_list(&block.labels, 2, 200, &format!("{path}.labels"))?;
    for (index, label) in block.labels.iter().enumerate() {
        validate_text(label, 24, &format!("{path}.labels[{index}]"))?;
    }
    validate_list(&block.series, 1, 6, &format!("{path}.series"))?;
    for (index, series) in block.series.iter().enumerate() {
        let path = format!("{path}.series[{index}]");
        validate_text(&series.name, 40, &format!("{path}.name"))?;
        validate_list(&series.values, 2, 200, &format!("{path}.values"))?;
        for (value_index, value) in series.values.iter().enumerate() {
            if let Some(value) = value {
                validate_finite(*value, &format!("{path}.values[{value_index}]"))?;
            }
        }
    }
    Ok(())
}

fn validate_table_block(block: &TableBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.title, 120, &format!("{path}.title"))?;
    validate_list(&block.columns, 1, 10, &format!("{path}.columns"))?;
    for (index, column) in block.columns.iter().enumerate() {
        validate_text(&column.label, 60, &format!("{path}.columns[{index}].label"))?;
    }
    validate_list(&block.rows, 1, 200, &format!("{path}.rows"))?;
    for (row_index, row) in block.rows.iter().enumerate() {
        let path = format!("{path}.rows[{row_index}]");
        validate_list(row, 1, 10, &path)?;
        for (cell_index, cell) in row.iter().enumerate() {
            let path = format!("{path}[{cell_index}]");
            match cell {
                TableCell::Text(text) => {
                    if text.chars().count() > 400 {
                        return Err(format!("{path} exceeds the 400-character limit"));
                    }
                }
                TableCell::Number(value) => validate_finite(*value, &path)?,
                TableCell::Null => {}
            }
        }
    }
    if let Some(highlight_row) = block.highlight_row {
        if highlight_row < 0 {
            return Err(format!("{path}.highlightRow must not be negative"));
        }
    }
    Ok(())
}

fn validate_list_block(block: &ListBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.title, 120, &format!("{path}.title"))?;
    validate_list(&block.items, 1, 40, &format!("{path}.items"))?;
    for (index, item) in block.items.iter().enumerate() {
        let path = format!("{path}.items[{index}]");
        validate_text(&item.title, 200, &format!("{path}.title"))?;
        validate_optional_text(&item.detail, 400, &format!("{path}.detail"))?;
    }
    Ok(())
}

fn validate_callout_block(block: &CalloutBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.title, 120, &format!("{path}.title"))?;
    validate_text(&block.text, 1_000, &format!("{path}.text"))
}

fn validate_compare_block(block: &CompareBlock, path: &str) -> Result<(), String> {
    validate_list(&block.options, 2, 4, &format!("{path}.options"))?;
    for (index, option) in block.options.iter().enumerate() {
        let path = format!("{path}.options[{index}]");
        validate_text(&option.title, 60, &format!("{path}.title"))?;
        validate_optional_text(&option.subtitle, 80, &format!("{path}.subtitle"))?;
        validate_list(&option.points, 1, 12, &format!("{path}.points"))?;
        for (point_index, point) in option.points.iter().enumerate() {
            let point_path = format!("{path}.points[{point_index}]");
            validate_text(&point.label, 60, &format!("{point_path}.label"))?;
            validate_text(&point.value, 120, &format!("{point_path}.value"))?;
        }
    }
    Ok(())
}

fn validate_calculator_block(block: &CalculatorBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.title, 120, &format!("{path}.title"))?;
    validate_list(&block.inputs, 1, 8, &format!("{path}.inputs"))?;
    for (index, input) in block.inputs.iter().enumerate() {
        let path = format!("{path}.inputs[{index}]");
        validate_calculator_id(&input.id, &format!("{path}.id"))?;
        validate_text(&input.label, 60, &format!("{path}.label"))?;
        validate_finite(input.value, &format!("{path}.value"))?;
        validate_optional_finite(input.min, &format!("{path}.min"))?;
        validate_optional_finite(input.max, &format!("{path}.max"))?;
        if let Some(step) = input.step {
            if !step.is_finite() || step <= 0.0 {
                return Err(format!("{path}.step must be a positive finite number"));
            }
        }
        validate_optional_text(&input.unit, 12, &format!("{path}.unit"))?;
    }
    validate_list(&block.outputs, 1, 8, &format!("{path}.outputs"))?;
    for (index, output) in block.outputs.iter().enumerate() {
        let path = format!("{path}.outputs[{index}]");
        if let Some(id) = &output.id {
            validate_calculator_id(id, &format!("{path}.id"))?;
        }
        validate_text(&output.label, 60, &format!("{path}.label"))?;
        validate_text(&output.formula, 300, &format!("{path}.formula"))?;
        validate_optional_text(&output.unit, 12, &format!("{path}.unit"))?;
        validate_optional_text(&output.prefix, 4, &format!("{path}.prefix"))?;
        if let Some(decimals) = output.decimals {
            if !(0..=6).contains(&decimals) {
                return Err(format!("{path}.decimals must be between 0 and 6"));
            }
        }
    }
    Ok(())
}

fn validate_choices_block(block: &ChoicesBlock, path: &str) -> Result<(), String> {
    validate_optional_text(&block.prompt, 200, &format!("{path}.prompt"))?;
    validate_list(&block.options, 1, 6, &format!("{path}.options"))?;
    for (index, option) in block.options.iter().enumerate() {
        let path = format!("{path}.options[{index}]");
        validate_text(&option.label, 80, &format!("{path}.label"))?;
        validate_optional_text(&option.description, 160, &format!("{path}.description"))?;
        validate_optional_text(&option.message, 1_000, &format!("{path}.message"))?;
    }
    Ok(())
}

fn validate_tabs_block(block: &TabsBlock, path: &str) -> Result<(), String> {
    validate_list(&block.tabs, 2, 6, &format!("{path}.tabs"))?;
    for (index, tab) in block.tabs.iter().enumerate() {
        let path = format!("{path}.tabs[{index}]");
        validate_text(&tab.label, 40, &format!("{path}.label"))?;
        validate_list(
            &tab.blocks,
            1,
            INLINE_VISUAL_MAX_BLOCKS,
            &format!("{path}.blocks"),
        )?;
        for (block_index, leaf) in tab.blocks.iter().enumerate() {
            let block_path = format!("{path}.blocks[{block_index}]");
            if matches!(leaf.0, InlineVisualBlock::Tabs(_)) {
                return Err(format!("{block_path} must not be tabs"));
            }
            validate_block(&leaf.0, &block_path)?;
        }
    }
    Ok(())
}

/// Letters, digits, and underscores, as formulas read them.
fn is_calculator_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn validate_calculator_id(value: &str, path: &str) -> Result<(), String> {
    if is_calculator_id(value) {
        Ok(())
    } else {
        Err(format!(
            "{path} must match ^[A-Za-z_][A-Za-z0-9_]{{0,31}}$, got {value:?}"
        ))
    }
}

fn validate_list<T>(items: &[T], minimum: usize, maximum: usize, path: &str) -> Result<(), String> {
    if items.len() < minimum {
        return Err(format!(
            "{path} needs at least {minimum} item{}, got {}",
            plural(minimum),
            items.len()
        ));
    }
    if items.len() > maximum {
        return Err(format!(
            "{path} allows at most {maximum} item{}, got {}",
            plural(maximum),
            items.len()
        ));
    }
    Ok(())
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn validate_text(value: &str, maximum: usize, path: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("{path} must not be empty"));
    }
    let length = value.chars().count();
    if length > maximum {
        return Err(format!(
            "{path} is {length} characters, above the {maximum}-character limit"
        ));
    }
    Ok(())
}

fn validate_optional_text(
    value: &Option<String>,
    maximum: usize,
    path: &str,
) -> Result<(), String> {
    match value {
        Some(value) => validate_text(value, maximum, path),
        None => Ok(()),
    }
}

fn validate_finite(value: f64, path: &str) -> Result<(), String> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(format!("{path} must be a finite number"))
    }
}

fn validate_optional_finite(value: Option<f64>, path: &str) -> Result<(), String> {
    match value {
        Some(value) => validate_finite(value, path),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Formula compiler
// ---------------------------------------------------------------------------

/// Arithmetic over numbers, input ids, + - * / % ^, parentheses, and the
/// fixed function set. Compiled once; evaluation never parses agent text.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineVisualFormula {
    root: FormulaNode,
}

impl InlineVisualFormula {
    /// NaN when the result is not a finite number (division by zero, sqrt of
    /// a negative).
    pub fn evaluate(&self, values: &HashMap<String, f64>) -> f64 {
        let result = evaluate_node(&self.root, values);
        if result.is_finite() { result } else { f64::NAN }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum FormulaNode {
    Number(f64),
    Variable(String),
    Negate(Box<FormulaNode>),
    Binary {
        operator: BinaryOperator,
        left: Box<FormulaNode>,
        right: Box<FormulaNode>,
    },
    Call {
        function: FormulaFunction,
        args: Vec<FormulaNode>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Power,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormulaFunction {
    Min,
    Max,
    Round,
    Floor,
    Ceil,
    Abs,
    Sqrt,
}

impl FormulaFunction {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            "round" => Some(Self::Round),
            "floor" => Some(Self::Floor),
            "ceil" => Some(Self::Ceil),
            "abs" => Some(Self::Abs),
            "sqrt" => Some(Self::Sqrt),
            _ => None,
        }
    }

    fn arity(self) -> (usize, usize) {
        match self {
            Self::Min | Self::Max => (1, 16),
            Self::Round => (1, 2),
            Self::Floor | Self::Ceil | Self::Abs | Self::Sqrt => (1, 1),
        }
    }
}

/// Compiles a formula against the visible input/output names. Unknown names
/// and syntax errors are reported, never evaluated.
pub fn compile_inline_visual_formula(
    source: &str,
    variables: &HashSet<String>,
) -> Result<InlineVisualFormula, String> {
    let tokens = tokenize(source)?;
    let mut parser = FormulaParser {
        tokens: &tokens,
        position: 0,
        variables,
    };
    let root = parser.parse_additive()?;
    if let Some(token) = tokens.get(parser.position) {
        return Err(format!("unexpected \"{token}\""));
    }
    Ok(InlineVisualFormula { root })
}

fn tokenize(source: &str) -> Result<Vec<String>, String> {
    let characters: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < characters.len() {
        while position < characters.len() && characters[position].is_whitespace() {
            position += 1;
        }
        if position >= characters.len() {
            break;
        }
        let start = position;
        let first = characters[position];
        if first.is_ascii_digit() || (first == '.' && next_is_digit(&characters, position)) {
            if first == '.' {
                position += 1;
            } else {
                while position < characters.len() && characters[position].is_ascii_digit() {
                    position += 1;
                }
                if position < characters.len()
                    && characters[position] == '.'
                    && next_is_digit(&characters, position)
                {
                    position += 1;
                }
            }
            while position < characters.len() && characters[position].is_ascii_digit() {
                position += 1;
            }
            tokens.push(characters[start..position].iter().collect());
            continue;
        }
        if first.is_ascii_alphabetic() || first == '_' {
            while position < characters.len()
                && (characters[position].is_ascii_alphanumeric() || characters[position] == '_')
            {
                position += 1;
            }
            tokens.push(characters[start..position].iter().collect());
            continue;
        }
        if !"+-*/%^(),".contains(first) {
            return Err(format!("unexpected \"{first}\""));
        }
        position += 1;
        tokens.push(first.to_string());
    }
    Ok(tokens)
}

fn next_is_digit(characters: &[char], position: usize) -> bool {
    characters
        .get(position + 1)
        .is_some_and(|character| character.is_ascii_digit())
}

struct FormulaParser<'a> {
    tokens: &'a [String],
    position: usize,
    variables: &'a HashSet<String>,
}

impl FormulaParser<'_> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.position).map(String::as_str)
    }

    fn advance(&mut self) -> Option<String> {
        let token = self.tokens.get(self.position).cloned();
        self.position += 1;
        token
    }

    fn expect(&mut self, expected: &str) -> Result<(), String> {
        if self.peek() != Some(expected) {
            return Err(format!("expected \"{expected}\""));
        }
        self.position += 1;
        Ok(())
    }

    fn parse_additive(&mut self) -> Result<FormulaNode, String> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let operator = match self.peek() {
                Some("+") => BinaryOperator::Add,
                Some("-") => BinaryOperator::Subtract,
                _ => break,
            };
            self.position += 1;
            let right = self.parse_multiplicative()?;
            left = FormulaNode::Binary {
                operator,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<FormulaNode, String> {
        let mut left = self.parse_unary()?;
        loop {
            let operator = match self.peek() {
                Some("*") => BinaryOperator::Multiply,
                Some("/") => BinaryOperator::Divide,
                Some("%") => BinaryOperator::Remainder,
                _ => break,
            };
            self.position += 1;
            let right = self.parse_unary()?;
            left = FormulaNode::Binary {
                operator,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<FormulaNode, String> {
        if self.peek() == Some("-") {
            self.position += 1;
            return Ok(FormulaNode::Negate(Box::new(self.parse_unary()?)));
        }
        if self.peek() == Some("+") {
            self.position += 1;
            return self.parse_unary();
        }
        self.parse_power()
    }

    fn parse_power(&mut self) -> Result<FormulaNode, String> {
        let base = self.parse_primary()?;
        if self.peek() != Some("^") {
            return Ok(base);
        }
        self.position += 1;
        let exponent = self.parse_unary()?;
        Ok(FormulaNode::Binary {
            operator: BinaryOperator::Power,
            left: Box::new(base),
            right: Box::new(exponent),
        })
    }

    fn parse_primary(&mut self) -> Result<FormulaNode, String> {
        let Some(token) = self.advance() else {
            return Err("formula ends early".to_string());
        };
        if token == "(" {
            let inner = self.parse_additive()?;
            self.expect(")")?;
            return Ok(inner);
        }
        let first = token.chars().next().unwrap_or_default();
        if first.is_ascii_digit() || first == '.' {
            return token
                .parse::<f64>()
                .map(FormulaNode::Number)
                .map_err(|_| format!("unexpected \"{token}\""));
        }
        if first.is_ascii_alphabetic() || first == '_' {
            if self.peek() == Some("(") {
                let Some(function) = FormulaFunction::from_name(&token) else {
                    return Err(format!("unknown function \"{token}\""));
                };
                self.position += 1;
                let mut args = Vec::new();
                if self.peek() != Some(")") {
                    args.push(self.parse_additive()?);
                    while self.peek() == Some(",") {
                        self.position += 1;
                        args.push(self.parse_additive()?);
                    }
                }
                self.expect(")")?;
                let (minimum, maximum) = function.arity();
                if args.len() < minimum || args.len() > maximum {
                    let count = if minimum == maximum {
                        minimum.to_string()
                    } else {
                        format!("{minimum} to {maximum}")
                    };
                    let plural = if count == "1" { "" } else { "s" };
                    return Err(format!("{token} takes {count} value{plural}"));
                }
                return Ok(FormulaNode::Call { function, args });
            }
            if !self.variables.contains(&token) {
                return Err(format!("unknown input \"{token}\""));
            }
            return Ok(FormulaNode::Variable(token));
        }
        Err(format!("unexpected \"{token}\""))
    }
}

fn evaluate_node(node: &FormulaNode, values: &HashMap<String, f64>) -> f64 {
    match node {
        FormulaNode::Number(value) => *value,
        FormulaNode::Variable(name) => values.get(name).copied().unwrap_or(f64::NAN),
        FormulaNode::Negate(operand) => -evaluate_node(operand, values),
        FormulaNode::Binary {
            operator,
            left,
            right,
        } => {
            let left = evaluate_node(left, values);
            let right = evaluate_node(right, values);
            match operator {
                BinaryOperator::Add => left + right,
                BinaryOperator::Subtract => left - right,
                BinaryOperator::Multiply => left * right,
                BinaryOperator::Divide => left / right,
                BinaryOperator::Remainder => left % right,
                BinaryOperator::Power => js_exponentiate(left, right),
            }
        }
        FormulaNode::Call { function, args } => {
            let args: Vec<f64> = args
                .iter()
                .map(|argument| evaluate_node(argument, values))
                .collect();
            apply_function(*function, &args)
        }
    }
}

fn apply_function(function: FormulaFunction, args: &[f64]) -> f64 {
    match function {
        FormulaFunction::Min => js_min(args),
        FormulaFunction::Max => js_max(args),
        FormulaFunction::Round => {
            let value = args.first().copied().unwrap_or(0.0);
            let digits = args.get(1).copied().unwrap_or(0.0);
            let exponent = digits.trunc();
            let factor = if exponent.is_nan() {
                f64::NAN
            } else {
                10f64.powi(exponent.clamp(0.0, 10.0) as i32)
            };
            js_round(value * factor) / factor
        }
        FormulaFunction::Floor => args.first().copied().unwrap_or(0.0).floor(),
        FormulaFunction::Ceil => args.first().copied().unwrap_or(0.0).ceil(),
        FormulaFunction::Abs => args.first().copied().unwrap_or(0.0).abs(),
        FormulaFunction::Sqrt => args.first().copied().unwrap_or(0.0).sqrt(),
    }
}

/// `Math.min` propagates NaN where `f64::min` would pick the other operand,
/// and prefers -0 over +0.
fn js_min(args: &[f64]) -> f64 {
    let mut result = f64::INFINITY;
    for value in args {
        if value.is_nan() {
            return f64::NAN;
        }
        if *value < result || (*value == 0.0 && result == 0.0 && value.is_sign_negative()) {
            result = *value;
        }
    }
    result
}

/// `Math.max` propagates NaN where `f64::max` would pick the other operand,
/// and prefers +0 over -0.
fn js_max(args: &[f64]) -> f64 {
    let mut result = f64::NEG_INFINITY;
    for value in args {
        if value.is_nan() {
            return f64::NAN;
        }
        if *value > result || (*value == 0.0 && result == 0.0 && !value.is_sign_negative()) {
            result = *value;
        }
    }
    result
}

/// Number::exponentiate. `f64::powf` differs at the edges the ECMAScript
/// algorithm spells out: a NaN exponent is NaN even for base 1, and a base of
/// ±1 raised to ±Infinity is NaN.
fn js_exponentiate(base: f64, exponent: f64) -> f64 {
    if exponent.is_nan() {
        return f64::NAN;
    }
    if exponent == 0.0 {
        return 1.0;
    }
    if base.is_nan() {
        return f64::NAN;
    }
    if base.abs() == 1.0 && exponent.is_infinite() {
        return f64::NAN;
    }
    base.powf(exponent)
}

/// `Math.round`: nearest integer, ties toward positive infinity. Rust's
/// `f64::round` rounds ties away from zero, which differs for negatives.
fn js_round(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let floor = value.floor();
    let rounded = if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    if rounded == 0.0 && value.is_sign_negative() {
        -0.0
    } else {
        rounded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn variables(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    fn eval(source: &str) -> f64 {
        compile_inline_visual_formula(source, &HashSet::new())
            .expect("formula compiles")
            .evaluate(&HashMap::new())
    }

    fn eval_with(source: &str, values: &[(&str, f64)]) -> f64 {
        let names: HashSet<String> = values.iter().map(|(name, _)| (*name).to_string()).collect();
        let formula = compile_inline_visual_formula(source, &names).expect("formula compiles");
        let values: HashMap<String, f64> = values
            .iter()
            .map(|(name, value)| ((*name).to_string(), *value))
            .collect();
        formula.evaluate(&values)
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    fn activity_payload(title: &str) -> InlineVisualActivityPayload {
        InlineVisualActivityPayload {
            visual_id: format!("vis_{}", "a".repeat(32)),
            format: Some(InlineVisualFormat::Components),
            title: title.to_string(),
            height: INLINE_VISUAL_DEFAULT_HEIGHT,
            byte_length: 1_024,
            sha256: "0".repeat(64),
        }
    }

    #[test]
    fn valid_spec_parses() {
        let source = json!({
            "blocks": [
                {"type": "markdown", "text": "Hello"},
                {
                    "type": "stats",
                    "items": [{
                        "label": "Users",
                        "value": "1,204",
                        "detail": "+12% vs last week",
                        "trend": "up",
                        "tone": "success"
                    }]
                },
                {
                    "type": "bar-chart",
                    "title": "Latency",
                    "unit": "ms",
                    "items": [{"label": "api", "value": 12.5, "baseline": 9.5, "highlight": true}],
                    "sort": "value",
                    "baselineLabel": "Before",
                    "valueLabel": "After",
                    "better": "lower"
                },
                {
                    "type": "line-chart",
                    "title": "Trend",
                    "unit": "%",
                    "labels": ["Mon", "Tue"],
                    "series": [{"name": "CPU", "values": [1.5, null]}]
                },
                {
                    "type": "table",
                    "title": "Rows",
                    "columns": [{"label": "Name", "format": "text"}],
                    "rows": [["a", 1.5, null]],
                    "highlightRow": 0
                },
                {
                    "type": "list",
                    "title": "Steps",
                    "style": "steps",
                    "items": [{
                        "title": "Do it",
                        "detail": "carefully",
                        "status": "current",
                        "tone": "accent"
                    }]
                },
                {"type": "callout", "tone": "warning", "title": "Careful", "text": "Read this"},
                {
                    "type": "compare",
                    "options": [
                        {
                            "title": "A",
                            "subtitle": "first",
                            "highlight": true,
                            "points": [{"label": "cost", "value": "$1"}]
                        },
                        {"title": "B", "points": [{"label": "cost", "value": "$2"}]}
                    ]
                },
                {
                    "type": "calculator",
                    "title": "Cost",
                    "inputs": [{
                        "id": "hours",
                        "label": "Hours",
                        "value": 2.5,
                        "min": 0.5,
                        "max": 24.5,
                        "step": 0.5,
                        "unit": "h"
                    }],
                    "outputs": [{
                        "id": "cost",
                        "label": "Cost",
                        "formula": "hours * 50",
                        "unit": "USD",
                        "prefix": "$",
                        "decimals": 2,
                        "emphasis": true
                    }]
                },
                {
                    "type": "choices",
                    "prompt": "Pick",
                    "options": [{
                        "label": "Yes",
                        "description": "Go ahead",
                        "message": "yes please"
                    }]
                },
                {
                    "type": "tabs",
                    "tabs": [
                        {"label": "One", "blocks": [{"type": "markdown", "text": "Inside"}]},
                        {"label": "Two", "blocks": [{"type": "callout", "text": "Tab two"}]}
                    ]
                }
            ]
        });
        let spec = parse_inline_visual_spec(&source.to_string()).expect("spec parses");
        let block_types: Vec<&str> = spec
            .blocks
            .iter()
            .map(InlineVisualBlock::block_type)
            .collect();
        assert_eq!(block_types, INLINE_VISUAL_BLOCK_TYPES);
        // The wire shape survives a round trip unchanged.
        assert_eq!(
            serde_json::to_value(&spec).expect("spec serializes"),
            source
        );
    }

    #[test]
    fn oversized_spec_is_rejected() {
        let source = format!(
            "{{\"blocks\":[{{\"type\":\"markdown\",\"text\":\"x\"}}]}}{}",
            " ".repeat(INLINE_VISUAL_MAX_SPEC_BYTES)
        );
        let error = parse_inline_visual_spec(&source).expect_err("spec is rejected");
        assert!(error.contains("bytes"), "unexpected error: {error}");
        assert!(
            error.contains(&INLINE_VISUAL_MAX_SPEC_BYTES.to_string()),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn oversized_title_is_rejected() {
        let payload = activity_payload(&"a".repeat(INLINE_VISUAL_MAX_TITLE_LENGTH + 1));
        let error =
            validate_inline_visual_activity_payload(&payload).expect_err("title is rejected");
        assert!(error.contains("title"), "unexpected error: {error}");
        validate_inline_visual_activity_payload(&activity_payload("ok")).expect("title is valid");
    }

    #[test]
    fn formula_arithmetic_is_correct() {
        assert_eq!(eval("2 + 3 * 4"), 14.0);
        assert_eq!(eval("(2 + 3) * 4"), 20.0);
        // Power is right associative and binds tighter than unary minus.
        assert_eq!(eval("2 ^ 3 ^ 2"), 512.0);
        assert_eq!(eval("-2 ^ 2"), -4.0);
        assert_eq!(eval("2 ^ -2"), 0.25);
        assert_eq!(eval("10 % 4"), 2.0);
        assert_eq!(eval("-5 % 3"), -2.0);
        assert_eq!(eval(".5 + .5"), 1.0);
        // Number::exponentiate edges: NaN exponent wins over base 1.
        assert!(eval("1 ^ (0 / 0)").is_nan());
        assert!(eval("(-1) ^ (1 / 0)").is_nan());
        // JavaScript Math.round: ties toward positive infinity.
        assert_eq!(eval("round(2.5)"), 3.0);
        assert_eq!(eval("round(-2.5)"), -2.0);
        assert_close(eval("round(3.14159, 2)"), 3.14);
        // Digits clamp to 0..=10, so a negative digit count rounds to units.
        assert_eq!(eval("round(1234.5678, -1)"), 1235.0);
        assert_eq!(eval("floor(1.9)"), 1.0);
        assert_eq!(eval("ceil(1.1)"), 2.0);
        assert_eq!(eval("abs(-4.5)"), 4.5);
        assert_eq!(eval("sqrt(9)"), 3.0);
        assert_eq!(eval("min(3, 1, 2)"), 1.0);
        assert_eq!(eval("max(3, 1, 2)"), 3.0);
        assert_eq!(eval("+3 - +1"), 2.0);
    }

    #[test]
    fn malformed_formula_is_rejected() {
        assert_eq!(
            compile_inline_visual_formula("1 +", &HashSet::new()).expect_err("formula ends early"),
            "formula ends early"
        );
        assert_eq!(
            compile_inline_visual_formula("1 + * 2", &HashSet::new())
                .expect_err("operator is unexpected"),
            "unexpected \"*\""
        );
        assert_eq!(
            compile_inline_visual_formula("(1 + 2", &HashSet::new())
                .expect_err("closing paren is missing"),
            "expected \")\""
        );
        assert_eq!(
            compile_inline_visual_formula("nope(1)", &HashSet::new())
                .expect_err("function is unknown"),
            "unknown function \"nope\""
        );
        assert_eq!(
            compile_inline_visual_formula("nope + 1", &HashSet::new())
                .expect_err("input is unknown"),
            "unknown input \"nope\""
        );
        assert_eq!(
            compile_inline_visual_formula("floor(1, 2)", &HashSet::new())
                .expect_err("arity is wrong"),
            "floor takes 1 value"
        );
        assert_eq!(
            compile_inline_visual_formula("round(1, 2, 3)", &HashSet::new())
                .expect_err("arity is wrong"),
            "round takes 1 to 2 values"
        );
        assert_eq!(
            compile_inline_visual_formula("1 2", &HashSet::new())
                .expect_err("trailing token is unexpected"),
            "unexpected \"2\""
        );
    }

    #[test]
    fn formula_reads_input_values() {
        assert_eq!(eval_with("hours * 2", &[("hours", 3.5)]), 7.0);
        assert_close(
            eval_with(
                "rate * hours + round(hours * 0.5, 1)",
                &[("rate", 20.0), ("hours", 3.0)],
            ),
            61.5,
        );
        // A bound name with no supplied value reads as NaN, and non-finite
        // results collapse to NaN.
        assert!(eval_with("hours + 1", &[("hours", 1.0)]).is_finite());
        let formula = compile_inline_visual_formula("hours + 1", &variables(&["hours"]))
            .expect("formula compiles");
        assert!(formula.evaluate(&HashMap::new()).is_nan());
        assert!(eval("1 / 0").is_nan());
        assert!(eval("sqrt(-1)").is_nan());
    }

    #[test]
    fn spec_limits_are_enforced() {
        assert!(parse_inline_visual_spec("{\"blocks\":[]}").is_err());

        let too_many_blocks = json!({
            "blocks": vec![json!({"type": "markdown", "text": "x"}); INLINE_VISUAL_MAX_BLOCKS + 1]
        });
        assert!(parse_inline_visual_spec(&too_many_blocks.to_string()).is_err());

        let empty_stats = r#"{"blocks":[{"type":"stats","items":[]}]}"#;
        assert!(parse_inline_visual_spec(empty_stats).is_err());

        let long_title = json!({
            "blocks": [{"type": "callout", "title": "a".repeat(121), "text": "x"}]
        });
        assert!(parse_inline_visual_spec(&long_title.to_string()).is_err());

        let long_text = json!({
            "blocks": [{"type": "markdown", "text": "a".repeat(8_001)}]
        });
        assert!(parse_inline_visual_spec(&long_text.to_string()).is_err());

        let unknown_block = r#"{"blocks":[{"type":"gauge"}]}"#;
        assert!(parse_inline_visual_spec(unknown_block).is_err());
    }

    #[test]
    fn nested_tabs_are_rejected() {
        let nested = json!({
            "blocks": [{
                "type": "tabs",
                "tabs": [
                    {"label": "One", "blocks": [{"type": "markdown", "text": "x"}]},
                    {"label": "Two", "blocks": [{
                        "type": "tabs",
                        "tabs": [
                            {"label": "A", "blocks": [{"type": "markdown", "text": "y"}]},
                            {"label": "B", "blocks": [{"type": "markdown", "text": "z"}]}
                        ]
                    }]}
                ]
            }]
        });
        let error = parse_inline_visual_spec(&nested.to_string()).expect_err("tabs are rejected");
        assert!(
            error.contains("tabs may not nest"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn calculator_ids_and_ranges_are_validated() {
        let valid = json!({
            "blocks": [{
                "type": "calculator",
                "inputs": [{"id": "_hours2", "label": "Hours", "value": 1.0}],
                "outputs": [{"id": "cost_2", "label": "Cost", "formula": "_hours2 * 2", "decimals": 6}]
            }]
        });
        parse_inline_visual_spec(&valid.to_string()).expect("calculator spec is valid");

        let bad_id = json!({
            "blocks": [{
                "type": "calculator",
                "inputs": [{"id": "2hours", "label": "Hours", "value": 1.0}],
                "outputs": [{"label": "Cost", "formula": "1"}]
            }]
        });
        assert!(parse_inline_visual_spec(&bad_id.to_string()).is_err());

        let bad_decimals = json!({
            "blocks": [{
                "type": "calculator",
                "inputs": [{"id": "hours", "label": "Hours", "value": 1.0}],
                "outputs": [{"label": "Cost", "formula": "hours", "decimals": 7}]
            }]
        });
        assert!(parse_inline_visual_spec(&bad_decimals.to_string()).is_err());
    }

    #[test]
    fn activity_payload_bounds_are_enforced() {
        assert_eq!(
            resolve_inline_visual_height(None).expect("default height is valid"),
            INLINE_VISUAL_DEFAULT_HEIGHT
        );
        assert_eq!(
            resolve_inline_visual_height(Some(INLINE_VISUAL_MIN_HEIGHT))
                .expect("minimum height is valid"),
            INLINE_VISUAL_MIN_HEIGHT
        );

        let mut payload = activity_payload("Height");
        payload.height = INLINE_VISUAL_MIN_HEIGHT - 1;
        assert!(validate_inline_visual_activity_payload(&payload).is_err());
        payload.height = INLINE_VISUAL_MAX_HEIGHT + 1;
        assert!(validate_inline_visual_activity_payload(&payload).is_err());

        let mut payload = activity_payload("Bytes");
        payload.byte_length = INLINE_VISUAL_MAX_HTML_BYTES as i64 + 1;
        assert!(validate_inline_visual_activity_payload(&payload).is_err());

        let mut payload = activity_payload("Id");
        payload.visual_id = "vis_NOTHEX".to_string();
        assert!(validate_inline_visual_activity_payload(&payload).is_err());
    }

    #[test]
    fn visuals_per_turn_limit_is_enforced() {
        assert_eq!(INLINE_VISUALS_PER_TURN_LIMIT, 6);
        validate_visuals_per_turn(INLINE_VISUALS_PER_TURN_LIMIT)
            .expect("the limit itself is allowed");
        assert!(validate_visuals_per_turn(INLINE_VISUALS_PER_TURN_LIMIT + 1).is_err());
    }
}
