//! Renderer-side terminal emulation, mirroring upstream xterm.js instead of
//! treating PTY output as an append-only text log.

#[cfg(test)]
use rune::{Family, Mods};
use rune::{Color, Key, KeyEvent, Span, TextStyle};
use std::num::NonZeroU16;

pub const TERMINAL_SCROLLBACK_LINES: usize = 5_000;
pub const TERMINAL_FONT_WEIGHT: f32 = 300.0;
pub const TERMINAL_BOLD_FONT_WEIGHT: f32 = 500.0;
pub const TERMINAL_CELL_WIDTH: f32 = 7.2;
pub const TERMINAL_CELL_HEIGHT: f32 = 15.0;
pub const TERMINAL_MIN_FONT_SIZE: u16 = 10;
pub const TERMINAL_MAX_FONT_SIZE: u16 = 22;
pub const TERMINAL_DEFAULT_FONT_SIZE: u16 = 12;
pub const TERMINAL_DEFAULT_FAMILY_STACK: &str =
    "\"JetBrainsMono NFM\", \"JetBrainsMono NF\", \"JetBrains Mono\", ui-monospace, monospace";
pub const TERMINAL_MIN_COLS: u16 = 20;
pub const TERMINAL_MAX_COLS: u16 = 2000;
pub const TERMINAL_MIN_ROWS: u16 = 5;
pub const TERMINAL_MAX_ROWS: u16 = 1000;
pub const TERMINAL_DEFAULT_COLS: u16 = 100;
pub const TERMINAL_DEFAULT_ROWS: u16 = 30;
pub const TERMINAL_RESIZE_DEBOUNCE_MS: u64 = 120;

fn nz(value: u16) -> NonZeroU16 {
    NonZeroU16::new(value.max(1)).unwrap_or(NonZeroU16::MIN)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalMetrics {
    pub cell_width: f32,
    pub cell_height: f32,
}

impl Default for TerminalMetrics {
    fn default() -> Self {
        Self {
            cell_width: TERMINAL_CELL_WIDTH,
            cell_height: TERMINAL_CELL_HEIGHT,
        }
    }
}

/// Measure the grid from the font Rune will shape, as xterm does with its
/// font measurement. xterm's default `lineHeight` is 1, so height comes from
/// the resolved font metrics rather than Rune's proportional-text 1.25 floor.
/// A zero-width measurement only means the platform font is unavailable, so
/// the compiled default remains as a safe fallback.
pub fn measure_terminal_metrics(
    style: TextStyle,
    family_stack: Option<&str>,
) -> TerminalMetrics {
    // xterm.js measures the advance of one representative "W" and rounds the
    // font metrics up to a whole-pixel row height at the default `lineHeight` of 1.
    let options = rune::text::RichLayoutOptions::new()
        .line_height_mode(rune::text::LineHeightMode::FontMetrics);
    let measure = |text: &str| {
        if let Some(family) = family_stack {
            let family_override = rune::SpanStyle::new(0, text.len()).family(family);
            rune::text::measure_styled(text, &[], &[family_override], style, None, options)
        } else {
            rune::text::measure_with(text, &[], style, None, options)
        }
    };
    let (width, height) = measure("W");
    let fallback = TerminalMetrics::default();
    TerminalMetrics {
        cell_width: if width.is_finite() && width > 0.0 {
            width.clamp(4.0, 24.0)
        } else {
            fallback.cell_width
        },
        cell_height: if height.is_finite() && height > 0.0 {
            height.ceil().clamp(10.0, 36.0)
        } else {
            fallback.cell_height
        },
    }
}

pub fn terminal_grid_size(width: f32, height: f32, metrics: TerminalMetrics) -> (u16, u16) {
    let cols = (width / metrics.cell_width).floor() as i32;
    let rows = (height / metrics.cell_height).floor() as i32;
    (
        cols.clamp(TERMINAL_MIN_COLS as i32, TERMINAL_MAX_COLS as i32) as u16,
        rows.clamp(TERMINAL_MIN_ROWS as i32, TERMINAL_MAX_ROWS as i32) as u16,
    )
}

pub fn normalize_terminal_font_family(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, ';' | '{' | '}' | '<' | '>' | '\n' | '\r'))
        .take(256)
        .collect()
}

/// Build the terminal CSS family stack, following upstream normalization and
/// adding the generic fallback Rune can actually resolve. Returning an owned
/// string lets Rune's per-span family overrides carry the
/// user-configured value without leaking dynamically typed names into the
/// static `Family::Named` lifetime.
pub fn terminal_family_stack(value: &str) -> Option<String> {
    let normalized = normalize_terminal_font_family(value)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }
    let token_is = |wanted: &str| {
        trimmed
            .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
            .any(|part| part.eq_ignore_ascii_case(wanted))
    };
    // Rune expands `ui-monospace` to the platform monospace family only in a
    // comma-separated CSS list. Keep upstream's standard `monospace` fallback,
    // but put the Rune-resolved generic before it; otherwise a missing custom
    // family falls through to a proportional face and corrupts the cell grid.
    let with_fallback = |family: String| {
        let mut out = family;
        if !token_is("ui-monospace") {
            out.push_str(", ui-monospace");
        }
        if !token_is("monospace") {
            out.push_str(", monospace");
        }
        out
    };
    if trimmed.contains(',') {
        return Some(with_fallback(trimmed.to_string()));
    }
    let bytes = trimmed.as_bytes();
    let quoted = bytes.len() >= 2
        && matches!(bytes[0], b'\'' | b'"')
        && bytes[bytes.len() - 1] == bytes[0];
    let family = if !quoted && trimmed.chars().any(char::is_whitespace) {
        format!("\"{trimmed}\"")
    } else {
        trimmed.to_string()
    };
    Some(with_fallback(family))
}

/// The Rune equivalent of the stack xterm receives when the terminal font
/// setting is empty. Rune applies it as a span override because its base
/// `SystemMono` slot follows the platform rather than upstream's JetBrains-first
/// CSS default; `ui-monospace` is the explicitly resolvable generic in Rune.
pub fn effective_terminal_family_stack(value: &str) -> String {
    terminal_family_stack(value).unwrap_or_else(|| TERMINAL_DEFAULT_FAMILY_STACK.to_string())
}

pub fn normalize_terminal_font_size(value: Option<u16>) -> u16 {
    value
        .unwrap_or(TERMINAL_DEFAULT_FONT_SIZE)
        .clamp(TERMINAL_MIN_FONT_SIZE, TERMINAL_MAX_FONT_SIZE)
}

pub struct TerminalEmulator {
    parser: vt100::Parser,
    pub layout_size: Option<(u16, u16)>,
    pub layout_pixels: Option<(f32, f32)>,
    pub layout_metrics: Option<(f32, f32)>,
    pub pending_backend_size: Option<(u16, u16)>,
    pub sent_backend_size: Option<(u16, u16)>,
    pub resize_generation: u64,
    pub scrollback_offset: usize,
}

impl TerminalEmulator {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(nz(rows), nz(cols), TERMINAL_SCROLLBACK_LINES),
            layout_size: None,
            layout_pixels: None,
            layout_metrics: None,
            pending_backend_size: None,
            sent_backend_size: None,
            resize_generation: 0,
            scrollback_offset: 0,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (rows.get(), cols.get())
    }

    pub fn process(&mut self, data: &str) {
        self.parser.process(data.as_bytes());
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if self.size() != (rows, cols) {
            self.parser.set_size(nz(rows), nz(cols));
        }
    }

    pub fn reset(&mut self) {
        let (rows, cols) = self.size();
        self.parser = vt100::Parser::new(nz(rows), nz(cols), TERMINAL_SCROLLBACK_LINES);
        self.scrollback_offset = 0;
    }

    /// Fit the local grid immediately like xterm.js; backend dispatch is
    /// debounced separately by the shell.
    pub fn note_layout(
        &mut self,
        width: f32,
        height: f32,
        metrics: TerminalMetrics,
    ) -> Option<(u16, u16)> {
        if width <= 1.0 || height <= 1.0 {
            return None;
        }
        let size = terminal_grid_size(width, height, metrics);
        self.layout_pixels = Some((width, height));
        let metric_key = (metrics.cell_width, metrics.cell_height);
        if self.layout_size == Some(size) && self.layout_metrics == Some(metric_key) {
            return None;
        }
        self.layout_size = Some(size);
        self.layout_metrics = Some(metric_key);
        self.resize(size.1, size.0);
        Some(size)
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub fn screen_at_scrollback(&self) -> vt100::Screen {
        let mut screen = self.parser.screen().clone();
        screen.set_scrollback(self.scrollback_offset.min(screen.scrollback_len()));
        screen
    }

    pub fn scroll_lines(&mut self, delta: isize) {
        let max = self.screen().scrollback_len() as isize;
        self.scrollback_offset = ((self.scrollback_offset as isize) + delta).clamp(0, max) as usize;
    }

    pub fn application_cursor(&self) -> bool {
        self.screen().application_cursor()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.screen().bracketed_paste()
    }

    pub fn mouse_reporting(&self) -> bool {
        self.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
    }
}

#[derive(Clone, Copy)]
pub struct TerminalPalette {
    pub foreground: Color,
    pub background: Color,
    pub cursor: Color,
    pub ansi: [Color; 16],
}

pub fn terminal_palette(dark: bool) -> TerminalPalette {
    let (foreground, background, cursor, hexes) = if dark {
        (
            "#edf1f7",
            "#0e1218",
            "#b4cbff",
            [
                "#181e26", "#ff7a8e", "#86e795", "#f4cd72", "#89beff", "#d0b0ff", "#7ce8ed",
                "#d2dae6", "#6e7888", "#ffa8b4", "#b0f5ba", "#ffe095", "#aed2ff", "#e5cbff",
                "#a7f4f7", "#f4f7fc",
            ],
        )
    } else {
        (
            "#1c2129",
            "#ffffff",
            "#26384e",
            [
                "#2c3542", "#bf4657", "#3c7e56", "#927023", "#4866a3", "#845695", "#357f8d",
                "#d2d7df", "#707b8c", "#d45f70", "#55946f", "#ad852d", "#5b7cc2", "#996bac",
                "#4695a4", "#ecf0f6",
            ],
        )
    };
    TerminalPalette {
        foreground: crate::theme::c(foreground),
        background: crate::theme::c(background),
        cursor: crate::theme::c(cursor),
        ansi: hexes.map(crate::theme::c),
    }
}

fn srgb_channel(value: u8) -> f32 {
    let c = value as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub(crate) fn rgb(value: (u8, u8, u8)) -> Color {
    Color {
        r: srgb_channel(value.0),
        g: srgb_channel(value.1),
        b: srgb_channel(value.2),
        a: 1.0,
    }
}

fn xterm_cube_level(index: u8) -> u8 {
    if index == 0 {
        0
    } else {
        55 + index * 40
    }
}

pub fn extended_terminal_color(index: u8) -> Color {
    match index {
        16..=231 => {
            let n = index - 16;
            rgb((
                xterm_cube_level(n / 36),
                xterm_cube_level((n / 6) % 6),
                xterm_cube_level(n % 6),
            ))
        }
        232..=255 => {
            let level = 8 + (index - 232) * 10;
            rgb((level, level, level))
        }
        _ => Color::TRANSPARENT,
    }
}

fn color_for(value: vt100::Color, palette: &TerminalPalette) -> Option<Color> {
    match value {
        vt100::Color::Default => None,
        vt100::Color::Idx(index) if index < 16 => Some(palette.ansi[index as usize]),
        vt100::Color::Idx(index) => Some(extended_terminal_color(index)),
        vt100::Color::Rgb(r, g, b) => Some(rgb((r, g, b))),
    }
}

#[derive(Clone, Copy, PartialEq)]
struct CellRenderStyle {
    fg: Color,
    bg: Option<Color>,
    bold: bool,
    italic: bool,
    underline: bool,
}

pub struct TerminalRenderRow {
    pub text: String,
    pub spans: Vec<Span>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalCursorShape {
    Block,
    Underline,
    Bar,
}

/// xterm's configured default in the upstream terminal is a bar. Explicit
/// terminal escape sequences may then choose block or underline.
pub fn terminal_cursor_shape(screen: &vt100::Screen) -> TerminalCursorShape {
    match screen.cursor_style() {
        vt100::CursorStyle::BlinkBlock | vt100::CursorStyle::SteadyBlock => TerminalCursorShape::Block,
        vt100::CursorStyle::BlinkUnderline | vt100::CursorStyle::SteadyUnderline => {
            TerminalCursorShape::Underline
        }
        vt100::CursorStyle::Default
        | vt100::CursorStyle::BlinkVerticalBar
        | vt100::CursorStyle::SteadyVerticalBar => TerminalCursorShape::Bar,
    }
}

pub fn terminal_cursor_blinks(screen: &vt100::Screen) -> bool {
    matches!(
        screen.cursor_style(),
        vt100::CursorStyle::Default
            | vt100::CursorStyle::BlinkBlock
            | vt100::CursorStyle::BlinkUnderline
            | vt100::CursorStyle::BlinkVerticalBar
    )
}

pub fn visible_terminal_cursor(screen: &vt100::Screen) -> Option<(u16, u16, TerminalCursorShape)> {
    if screen.hide_cursor() || screen.scrollback() != 0 {
        return None;
    }
    let (row, col) = screen.cursor_position();
    Some((row, col, terminal_cursor_shape(screen)))
}

fn cell_render_style(
    cell: &vt100::Cell,
    palette: &TerminalPalette,
    cursor_here: bool,
) -> CellRenderStyle {
    let mut fg = color_for(cell.fgcolor(), palette).unwrap_or(palette.foreground);
    let mut bg = color_for(cell.bgcolor(), palette);
    if cell.inverse() {
        let original_bg = bg.unwrap_or(palette.background);
        bg = Some(fg);
        fg = original_bg;
    }
    if cursor_here {
        fg = palette.background;
        bg = Some(palette.cursor);
    }
    if cell.dim() {
        fg = fg.alpha(0.68);
    }
    CellRenderStyle {
        fg,
        bg,
        bold: cell.bold(),
        italic: cell.italic(),
        underline: cell.underline(),
    }
}

fn push_span(spans: &mut Vec<Span>, start: usize, end: usize, style: CellRenderStyle) {
    if start >= end {
        return;
    }
    let mut span = Span::new(start, end).color(style.fg);
    if style.bold {
        span = span.weight(TERMINAL_BOLD_FONT_WEIGHT);
    }
    if style.italic {
        span = span.italic();
    }
    if style.underline {
        span = span.underline(style.fg);
    }
    if let Some(bg) = style.bg {
        span = span.bg(bg, 0.0);
    }
    spans.push(span);
}

/// Convert the visible vt100 grid into row strings and Rune spans. Adjacent
/// cells with identical effective attributes share one span; wide-character
/// continuation cells are skipped because the glyph occupies both columns.
pub fn render_terminal_rows(
    screen: &vt100::Screen,
    palette: &TerminalPalette,
) -> Vec<TerminalRenderRow> {
    render_terminal_rows_with_cursor_visibility(screen, palette, true)
}

pub fn render_terminal_rows_with_cursor_visibility(
    screen: &vt100::Screen,
    palette: &TerminalPalette,
    cursor_visible: bool,
) -> Vec<TerminalRenderRow> {
    let (rows_nz, cols_nz) = screen.size();
    let (rows, cols) = (rows_nz.get(), cols_nz.get());
    let (cursor_row, cursor_col) = screen.cursor_position();
    let show_block_cursor = cursor_visible
        && !screen.hide_cursor()
        && screen.scrollback() == 0
        && terminal_cursor_shape(screen) == TerminalCursorShape::Block;
    let mut rendered = Vec::with_capacity(rows as usize);
    for row in 0..rows {
        // xterm trims trailing whitespace when a selection is copied. Blank
        // cells are visually identical whether or not they are emitted as text,
        // except when their background is colored or the block cursor covers
        // them; omitting the rest gives Rune's native selection copy the same
        // behavior without losing visible colored regions.
        let mut render_cols = 0u16;
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let block_cursor_here = show_block_cursor && row == cursor_row && col == cursor_col;
            if cell.has_contents()
                || cell.inverse()
                || color_for(cell.bgcolor(), palette).is_some()
                || block_cursor_here
            {
                render_cols = col + 1;
            }
        }
        let mut text = String::with_capacity(render_cols as usize);
        let mut spans = Vec::new();
        let mut current_style: Option<CellRenderStyle> = None;
        let mut current_start = 0usize;
        for col in 0..render_cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let style = cell_render_style(
                cell,
                palette,
                show_block_cursor && row == cursor_row && col == cursor_col,
            );
            if current_style != Some(style) {
                if let Some(previous) = current_style {
                    push_span(&mut spans, current_start, text.len(), previous);
                }
                current_style = Some(style);
                current_start = text.len();
            }
            text.push_str(if cell.has_contents() {
                cell.contents()
            } else {
                " "
            });
        }
        if let Some(previous) = current_style {
            push_span(&mut spans, current_start, text.len(), previous);
        }
        rendered.push(TerminalRenderRow { text, spans });
    }
    rendered
}

fn modifier_code(ev: &KeyEvent) -> u8 {
    1 + u8::from(ev.mods.shift) + u8::from(ev.mods.alt) * 2 + u8::from(ev.mods.ctrl) * 4
}

fn modified_csi(final_byte: char, ev: &KeyEvent) -> String {
    let modifier = modifier_code(ev);
    if modifier == 1 {
        format!("\x1b[{final_byte}")
    } else {
        format!("\x1b[1;{modifier}{final_byte}")
    }
}

fn application_or_csi(final_byte: char, application_cursor: bool, ev: &KeyEvent) -> String {
    if modifier_code(ev) == 1 && application_cursor {
        format!("\x1bO{final_byte}")
    } else {
        modified_csi(final_byte, ev)
    }
}

fn control_text(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let c = chars.next()?.to_ascii_lowercase();
    if chars.next().is_some() {
        return None;
    }
    let byte = match c {
        'a'..='z' => c as u8 - b'a' + 1,
        ' ' | '@' => 0,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        '_' => 0x1f,
        _ => return None,
    };
    Some((byte as char).to_string())
}

fn function_key_data(number: u8) -> Option<&'static str> {
    match number {
        1 => Some("\x1bOP"),
        2 => Some("\x1bOQ"),
        3 => Some("\x1bOR"),
        4 => Some("\x1bOS"),
        5 => Some("\x1b[15~"),
        6 => Some("\x1b[17~"),
        7 => Some("\x1b[18~"),
        8 => Some("\x1b[19~"),
        9 => Some("\x1b[20~"),
        10 => Some("\x1b[21~"),
        11 => Some("\x1b[23~"),
        12 => Some("\x1b[24~"),
        _ => None,
    }
}

/// xterm.js-style key encoding for the keys Rune reports: text/control keys,
/// arrows with application-cursor mode, navigation keys, function keys and
/// Alt-as-meta. Copy/paste and scrollback are handled by the caller.
pub fn terminal_key_data(ev: &KeyEvent, application_cursor: bool) -> Option<String> {
    if (ev.mods.ctrl || ev.mods.alt) && !(ev.mods.ctrl && ev.mods.alt) && !ev.mods.shift {
        if ev.key == Key::Left {
            return Some("\x1bb".to_string());
        }
        if ev.key == Key::Right {
            return Some("\x1bf".to_string());
        }
    }
    let data = match &ev.key {
        Key::Text(text) => {
            if ev.mods.ctrl && !ev.mods.alt {
                control_text(text)?
            } else if ev.mods.alt {
                format!("\x1b{text}")
            } else {
                text.clone()
            }
        }
        Key::Command(key) if ev.mods.ctrl && !ev.mods.alt => control_text(&key.to_string())?,
        Key::Enter => {
            if ev.mods.shift && !ev.mods.ctrl && !ev.mods.alt {
                "\n".to_string()
            } else {
                "\r".to_string()
            }
        }

        Key::Escape => "\x1b".to_string(),
        Key::Tab => {
            if ev.mods.shift {
                "\x1b[Z".to_string()
            } else {
                "\t".to_string()
            }
        }
        Key::Backspace => "\x7f".to_string(),
        Key::Left => application_or_csi('D', application_cursor, ev),
        Key::Right => application_or_csi('C', application_cursor, ev),
        Key::Up => application_or_csi('A', application_cursor, ev),
        Key::Down => application_or_csi('B', application_cursor, ev),
        Key::Home => application_or_csi('H', application_cursor, ev),
        Key::End => application_or_csi('F', application_cursor, ev),
        Key::Delete => {
            let modifier = modifier_code(ev);
            if modifier == 1 {
                "\x1b[3~".to_string()
            } else {
                format!("\x1b[3;{modifier}~")
            }
        }
        Key::Insert => {
            let modifier = modifier_code(ev);
            if modifier == 1 {
                "\x1b[2~".to_string()
            } else {
                format!("\x1b[2;{modifier}~")
            }
        }
        Key::PageUp => {
            let modifier = modifier_code(ev);
            if modifier == 1 {
                "\x1b[5~".to_string()
            } else {
                format!("\x1b[5;{modifier}~")
            }
        }
        Key::PageDown => {
            let modifier = modifier_code(ev);
            if modifier == 1 {
                "\x1b[6~".to_string()
            } else {
                format!("\x1b[6;{modifier}~")
            }
        }
        Key::Function(number) => function_key_data(*number)?.to_string(),
        _ => return None,
    };
    Some(data)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalLogicalRow {
    pub index: usize,
    pub text: String,
    pub wrapped: bool,
}

fn logical_row_text(screen: &vt100::Screen, row: u16, cols: u16) -> String {
    let mut text = String::new();
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        text.push_str(if cell.has_contents() { cell.contents() } else { " " });
    }
    text
}

/// Rows in logical buffer order: oldest scrollback row first, live screen rows
/// last. vt100 exposes only a viewport plus a movable scrollback offset, so
/// read the scrollback in non-overlapping screen-sized chunks from one clone.
pub fn terminal_logical_rows(emulator: &TerminalEmulator) -> Vec<TerminalLogicalRow> {
    let original = emulator.screen();
    let (rows_nz, cols_nz) = original.size();
    let rows = rows_nz.get() as usize;
    let cols = cols_nz.get();
    let scrollback = original.scrollback_len();
    let mut screen = original.clone();
    let mut out = Vec::with_capacity(scrollback + rows);
    let mut start = 0usize;
    while start < scrollback {
        screen.set_scrollback(scrollback - start);
        let take = (scrollback - start).min(rows);
        for row in 0..take {
            let row = row as u16;
            out.push(TerminalLogicalRow {
                index: start + row as usize,
                text: logical_row_text(&screen, row, cols),
                wrapped: screen.row_wrapped(row),
            });
        }
        start += take;
    }
    screen.set_scrollback(0);
    for row in 0..rows {
        let row = row as u16;
        out.push(TerminalLogicalRow {
            index: scrollback + row as usize,
            text: logical_row_text(&screen, row, cols),
            wrapped: screen.row_wrapped(row),
        });
    }
    // xterm trims trailing blanks only at the end of a logical line. vt100
    // marks the originating row when it wraps into the next row, unlike
    // xterm's continuation-row marker, so trim any row without that marker.
    for index in 0..out.len() {
        if !out[index].wrapped {
            let trimmed = out[index].text.trim_end().to_string();
            out[index].text = trimmed;
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSearchMatch {
    pub start_row: usize,
    pub start_col: usize,
    pub end_row: usize,
    pub end_col: usize,
}

fn col_at_byte(text: &str, byte_index: usize) -> usize {
    text.get(..byte_index)
        .unwrap_or(text)
        .chars()
        .count()
}

fn logical_position(
    rows: &[TerminalLogicalRow],
    byte_pos: usize,
) -> (usize, usize) {
    let mut offset = 0usize;
    for (index, row) in rows.iter().enumerate() {
        let row_end = offset + row.text.len();
        if byte_pos < row_end || (byte_pos == row_end && index + 1 == rows.len()) {
            return (
                row.index,
                col_at_byte(&row.text, byte_pos.saturating_sub(offset)),
            );
        }
        offset = row_end;
    }
    let last = rows.last().unwrap();
    (last.index, last.text.chars().count())
}

fn logical_line_groups(rows: &[TerminalLogicalRow]) -> Vec<(&[TerminalLogicalRow], String)> {
    let mut groups = Vec::new();
    let mut group_start = 0usize;
    while group_start < rows.len() {
        let mut group_end = group_start;
        // vt100 marks the originating row when it wraps into the next row
        // (xterm exposes the inverse continuation-row marker), so a logical
        // line continues while the current row has that marker.
        while rows[group_end].wrapped && group_end + 1 < rows.len() {
            group_end += 1;
        }
        let group = &rows[group_start..=group_end];
        let text: String = group.iter().map(|row| row.text.as_str()).collect();
        groups.push((group, text));
        group_start = group_end + 1;
    }
    groups
}

/// Search the logical buffer, joining rows that vt100 marks as wrapped so a
/// query can cross a visual row boundary as it does in xterm's SearchAddon.
/// Column positions are terminal columns for single-width text; full Unicode
/// width/Unicode11 parity is a documented renderer limitation.
pub fn search_terminal_logical_rows(
    rows: &[TerminalLogicalRow],
    query: &str,
    case_sensitive: bool,
) -> Vec<TerminalSearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let needle = if case_sensitive {
        query.to_string()
    } else {
        query.chars().flat_map(char::to_lowercase).collect()
    };
    for (group, haystack) in logical_line_groups(rows) {
        let folded: String = if case_sensitive {
            haystack.clone()
        } else {
            haystack.chars().flat_map(char::to_lowercase).collect()
        };
        for (byte_start, _) in folded.match_indices(&needle) {
            let byte_end = byte_start + needle.len();
            let (start_row, start_col) = logical_position(group, byte_start);
            let (end_row, end_col) = logical_position(group, byte_end);
            matches.push(TerminalSearchMatch {
                start_row,
                start_col,
                end_row,
                end_col,
            });
        }
    }
    matches
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalLinkKind {
    Url,
    Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalLinkTextMatch {
    pub kind: TerminalLinkKind,
    pub text: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalLinkMatch {
    pub kind: TerminalLinkKind,
    pub text: String,
    pub start_row: usize,
    pub start_col: usize,
    pub end_row: usize,
    pub end_col: usize,
}

fn terminal_url_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| regex::Regex::new(r#"https?://[^\s"'`<>]+"#).unwrap())
}

fn terminal_path_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(
            r#"(?:~/|\.{1,2}/|/|[A-Za-z]:\\|\\\\)[^\s"'`<>]+|[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)+(?::\d+){0,2}"#,
        )
        .unwrap()
    })
}

fn trim_closing_delimiters(value: &str) -> &str {
    let mut end = value.len();
    let bytes = value.as_bytes();
    while end > 0 && matches!(bytes[end - 1], b'.' | b',' | b';' | b'!' | b'?') {
        end -= 1;
    }
    for (open, close) in [(b'(', b')'), (b'[', b']'), (b'{', b'}')] {
        loop {
            if end == 0 || bytes[end - 1] != close {
                break;
            }
            let opens = bytes[..end].iter().filter(|byte| **byte == open).count();
            let closes = bytes[..end].iter().filter(|byte| **byte == close).count();
            if opens >= closes {
                break;
            }
            end -= 1;
        }
    }
    &value[..end]
}

fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

fn forward_drive_needs_upstream_filter(line: &str, start: usize, text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || bytes[2] != b'/'
    {
        return false;
    }
    line[..start]
        .chars()
        .next_back()
        .map(|ch| ch == '@' || ch == '.' || ch == '-' || ch == '_' || ch.is_ascii_alphanumeric())
        .unwrap_or(false)
}

fn terminal_forward_drive_path_pattern() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(r#"(?:^|[^A-Za-z0-9_@.-])([A-Za-z]:/[^\s"'`<>]+)"#).unwrap()
    })
}

fn push_terminal_link_candidate(
    line: &str,
    kind: TerminalLinkKind,
    raw: &str,
    start: usize,
    existing: &[TerminalLinkTextMatch],
    matches: &mut Vec<TerminalLinkTextMatch>,
) {
    if raw.is_empty() {
        return;
    }
    let trimmed = trim_closing_delimiters(raw);
    if trimmed.is_empty() {
        return;
    }
    if kind == TerminalLinkKind::Path {
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return;
        }
        if forward_drive_needs_upstream_filter(line, start, trimmed) {
            return;
        }
    }
    let end = start + trimmed.len();
    let collides = existing
        .iter()
        .chain(matches.iter())
        .any(|other| ranges_overlap(start, end, other.start, other.end));
    if collides {
        return;
    }
    matches.push(TerminalLinkTextMatch {
        kind,
        text: trimmed.to_string(),
        start,
        end,
    });
}

fn collect_forward_drive_path_matches(
    line: &str,
    existing: &[TerminalLinkTextMatch],
) -> Vec<TerminalLinkTextMatch> {
    let mut matches = Vec::new();
    for captures in terminal_forward_drive_path_pattern().captures_iter(line) {
        let Some(found) = captures.get(1) else {
            continue;
        };
        push_terminal_link_candidate(
            line,
            TerminalLinkKind::Path,
            found.as_str(),
            found.start(),
            existing,
            &mut matches,
        );
    }
    matches
}

fn collect_terminal_link_matches(
    line: &str,
    kind: TerminalLinkKind,
    pattern: &regex::Regex,
    existing: &[TerminalLinkTextMatch],
) -> Vec<TerminalLinkTextMatch> {
    let mut matches = Vec::new();
    for found in pattern.find_iter(line) {
        let raw = found.as_str();
        let start = found.start();
        if raw.is_empty() {
            continue;
        }
        let trimmed = trim_closing_delimiters(raw);
        if trimmed.is_empty() {
            continue;
        }
        push_terminal_link_candidate(
            line,
            kind.clone(),
            raw,
            start,
            existing,
            &mut matches,
        );
    }
    matches
}

/// Extract upstream-style HTTP(S) and path links from one logical terminal line.
/// Positions are byte-oriented like the rest of the Rune terminal renderer;
/// full Unicode width parity remains a renderer limitation.
pub fn extract_terminal_links(line: &str) -> Vec<TerminalLinkTextMatch> {
    let urls = collect_terminal_link_matches(
        line,
        TerminalLinkKind::Url,
        terminal_url_pattern(),
        &[],
    );
    let mut paths = collect_terminal_link_matches(
        line,
        TerminalLinkKind::Path,
        terminal_path_pattern(),
        &urls,
    );
    paths.extend(collect_forward_drive_path_matches(line, &urls));
    paths.sort_by_key(|link| link.start);
    let mut deduped_paths: Vec<TerminalLinkTextMatch> = Vec::new();
    for path in paths {
        if deduped_paths.iter().any(|other| ranges_overlap(path.start, path.end, other.start, other.end)) {
            continue;
        }
        deduped_paths.push(path);
    }
    let paths = deduped_paths;
    let mut out = urls;
    out.extend(paths);
    out.sort_by_key(|link| link.start);
    out
}

/// Extract links from the logical terminal buffer, joining rows wrapped by the
/// terminal application so a URL or path can cross visual row boundaries.
pub fn extract_terminal_logical_links(rows: &[TerminalLogicalRow]) -> Vec<TerminalLinkMatch> {
    let mut out = Vec::new();
    for (group, text) in logical_line_groups(rows) {
        for link in extract_terminal_links(&text) {
            let (start_row, start_col) = logical_position(group, link.start);
            let (end_row, end_col) = logical_position(group, link.end);
            out.push(TerminalLinkMatch {
                kind: link.kind,
                text: link.text,
                start_row,
                start_col,
                end_row,
                end_col,
            });
        }
    }
    out
}

pub fn terminal_link_hit(link: &TerminalLinkMatch, row: usize, col: usize) -> bool {
    if row < link.start_row || row > link.end_row {
        return false;
    }
    if row == link.start_row && col < link.start_col {
        return false;
    }
    if row == link.end_row && col >= link.end_col {
        return false;
    }
    true
}

fn split_path_and_position(value: &str) -> (String, Option<String>, Option<String>) {
    let pattern = regex::Regex::new(r"^(.*?):(\d+)(?::(\d+))?$").unwrap();
    let Some(captures) = pattern.captures(value) else {
        return (value.to_string(), None, None);
    };
    let path = captures.get(1).map(|m| m.as_str()).unwrap_or(value).to_string();
    let trailing = captures.get(2).map(|m| m.as_str().to_string());
    let column = captures.get(3).map(|m| m.as_str().to_string());
    (path, trailing, column)
}

fn is_windows_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\'))
        || value.starts_with(r"\\")
}

fn is_absolute_path(value: &str) -> bool {
    value.starts_with('/') || is_windows_absolute_path(value)
}

fn is_windows_path_style(value: &str) -> bool {
    is_windows_absolute_path(value) || value.contains(char::from(92))
}

fn join_terminal_path(base: &str, next: &str, separator: char) -> String {
    let clean_base = base.trim_end_matches(['/', char::from(92)]);
    if separator == char::from(92) {
        let clean_base = clean_base.replace('/', "\\");
        format!("{}\\{}", clean_base, next.replace('/', "\\"))
    } else {
        format!("{}/{}", clean_base, next.trim_start_matches('/'))
    }
}

fn infer_home_from_terminal_cwd(cwd: &str) -> Option<String> {
    for prefix in ["/Users/", "/home/"] {
        if let Some(rest) = cwd.strip_prefix(prefix) {
            let user = rest.split('/').next().filter(|part| !part.is_empty())?;
            return Some(format!("{prefix}{user}"));
        }
    }
    let bytes = cwd.as_bytes();
    if bytes.len() > 10 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        if bytes[2] == b'\\' && cwd[3..].starts_with("Users\\") {
            let rest = &cwd[9..];
            let user = rest.split('\\').next().filter(|part| !part.is_empty())?;
            return Some(format!("{}\\Users\\{}", &cwd[..2], user));
        }
        if bytes[2] == b'/' && cwd[3..].starts_with("Users/") {
            let rest = &cwd[9..];
            let user = rest.split('/').next().filter(|part| !part.is_empty())?;
            return Some(format!("{}\\Users\\{}", &cwd[..2], user));
        }
    }
    None
}

/// Resolve a terminal path link as upstream does: `~/` from the terminal cwd's
/// home shape, relative paths against the terminal cwd, and `:line[:column]`
/// preserved for editor launch arguments.
pub fn resolve_terminal_path_link_target(raw_path: &str, cwd: &str) -> String {
    let (path, line, column) = split_path_and_position(raw_path);
    let mut resolved = path.clone();
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = infer_home_from_terminal_cwd(cwd) {
            let separator = if is_windows_path_style(&home) { char::from(92) } else { '/' };
            resolved = join_terminal_path(&home, rest, separator);
        }
    } else if !is_absolute_path(&path) {
        let separator = if is_windows_path_style(cwd) { char::from(92) } else { '/' };
        resolved = join_terminal_path(cwd, &path, separator);
    }
    match (line, column) {
        (Some(line), Some(column)) => format!("{resolved}:{line}:{column}"),
        (Some(line), None) => format!("{resolved}:{line}"),
        _ => resolved,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalMousePhase {
    Press,
    Release,
    Motion,
}

fn terminal_mouse_phase_allowed(
    mode: vt100::MouseProtocolMode,
    phase: TerminalMousePhase,
    button: u8,
) -> bool {
    match mode {
        vt100::MouseProtocolMode::None => false,
        vt100::MouseProtocolMode::Press => phase == TerminalMousePhase::Press,
        vt100::MouseProtocolMode::PressRelease => {
            matches!(phase, TerminalMousePhase::Press | TerminalMousePhase::Release)
        }
        vt100::MouseProtocolMode::ButtonMotion => {
            matches!(phase, TerminalMousePhase::Press | TerminalMousePhase::Release)
                || (phase == TerminalMousePhase::Motion && button != 3)
        }
        vt100::MouseProtocolMode::AnyMotion => true,
    }
}

fn encode_legacy_mouse_values(values: &[u16], utf8: bool) -> String {
    if utf8 {
        values
            .iter()
            .filter_map(|value| char::from_u32(u32::from(value.saturating_add(32))))
            .collect()
    } else {
        // The pre-UTF-8 protocol is byte-oriented. Values above ASCII cannot be
        // represented losslessly in the Unicode RPC payload used for PTY input;
        // applications needing large grids negotiate UTF-8 or SGR encoding.
        let bytes: Vec<u8> = values
            .iter()
            .map(|value| value.saturating_add(32).min(255) as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Encode a terminal mouse report using the mode and encoding negotiated by the
/// application. `button` uses the xterm button numbers (0 left, 1 middle,
/// 2 right, 3 none/release, 64/65 wheel), before motion and modifier bits.
pub fn terminal_mouse_report(
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
    phase: TerminalMousePhase,
    button: u8,
    col: u16,
    row: u16,
    modifiers: u8,
) -> Option<String> {
    if !terminal_mouse_phase_allowed(mode, phase, button) {
        return None;
    }
    let mut code = if phase == TerminalMousePhase::Release
        && encoding != vt100::MouseProtocolEncoding::Sgr
    {
        3
    } else {
        button
    };
    if phase == TerminalMousePhase::Motion {
        code = code.saturating_add(32);
    }
    code = code.saturating_add(modifiers & 0x1c);
    let col = col.max(1);
    let row = row.max(1);
    match encoding {
        vt100::MouseProtocolEncoding::Sgr => {
            let suffix = if phase == TerminalMousePhase::Release { 'm' } else { 'M' };
            Some(format!("\x1b[<{code};{col};{row}{suffix}"))
        }
        vt100::MouseProtocolEncoding::Utf8 => {
            let encoded = encode_legacy_mouse_values(&[u16::from(code), col, row], true);
            Some(format!("\x1b[M{encoded}"))
        }
        vt100::MouseProtocolEncoding::Default => {
            let encoded = encode_legacy_mouse_values(&[u16::from(code), col.min(223), row.min(223)], false);
            Some(format!("\x1b[M{encoded}"))
        }
    }
}

pub fn terminal_mouse_modifier_bits(ctrl: bool, alt: bool, shift: bool) -> u8 {
    (if shift { 4 } else { 0 }) | (if alt { 8 } else { 0 }) | (if ctrl { 16 } else { 0 })
}

pub fn terminal_paste_data(text: &str, bracketed: bool) -> String {
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
pub fn mods(shift: bool, alt: bool, ctrl: bool) -> Mods {
    Mods {
        shift,
        alt,
        ctrl,
        cmd: ctrl && !cfg!(target_os = "macos"),
        logo: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            mods: Mods::default(),
        }
    }

    #[test]
    fn logical_rows_include_scrollback_in_order() {
        let mut terminal = TerminalEmulator::new(3, 5);
        terminal.process("one\r\ntwo\r\nthree\r\nfour\r\n");
        let rows = terminal_logical_rows(&terminal);
        assert!(rows.len() >= 5);
        let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
        let one = texts.iter().position(|text| *text == "one").unwrap();
        assert_eq!(texts[one + 1], "two");
        assert_eq!(texts[one + 2], "three");
        assert_eq!(texts[one + 3], "four");
    }

    #[test]
    fn search_joins_wrapped_rows_and_respects_case() {
        let mut terminal = TerminalEmulator::new(4, 5);
        terminal.process("abHELLO world");
        let rows = terminal_logical_rows(&terminal);
        assert!(rows.first().map(|row| row.wrapped).unwrap_or(false));
        let insensitive = search_terminal_logical_rows(&rows, "hello", false);
        assert_eq!(insensitive.len(), 1);
        assert_eq!(
            insensitive[0],
            TerminalSearchMatch {
                start_row: 0,
                start_col: 2,
                end_row: 1,
                end_col: 2,
            }
        );
        assert!(search_terminal_logical_rows(&rows, "hello", true).is_empty());
        assert_eq!(search_terminal_logical_rows(&rows, "HEL", true).len(), 1);
    }

    #[test]
    fn extracts_url_and_path_links_like_upstream() {
        let line = "failed at https://example.com/docs and src/components/ThreadTerminalDrawer.tsx:42";
        let links = extract_terminal_links(line);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].kind, TerminalLinkKind::Url);
        assert_eq!(links[0].text, "https://example.com/docs");
        assert_eq!((links[0].start, links[0].end), (10, 34));
        assert_eq!(links[1].kind, TerminalLinkKind::Path);
        assert_eq!(links[1].text, "src/components/ThreadTerminalDrawer.tsx:42");
        assert_eq!((links[1].start, links[1].end), (39, 81));
    }

    #[test]
    fn link_extraction_trims_punctuation_and_unbalanced_delimiters() {
        let line = "(https://example.com/docs), ./src/main.ts:12.";
        let links = extract_terminal_links(line);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].text, "https://example.com/docs");
        assert_eq!((links[0].start, links[0].end), (1, 25));
        assert_eq!(links[1].text, "./src/main.ts:12");
        assert_eq!((links[1].start, links[1].end), (28, 44));
    }

    #[test]
    fn link_extraction_filters_host_drive_prefixes() {
        let links = extract_terminal_links("docker cp web-a:/app/x git@h:/repo");
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].text, "/app/x");
        assert_eq!(links[1].text, "/repo");
        let windows = extract_terminal_links("open C:/Users/julius/project/src/main.ts:12");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].text, "C:/Users/julius/project/src/main.ts:12");
    }

    #[test]
    fn logical_links_cross_wrapped_rows_and_hit_cells() {
        let rows = vec![
            TerminalLogicalRow { index: 4, text: "see https://example.com/a".into(), wrapped: true },
            TerminalLogicalRow { index: 5, text: "/bc?x=1".into(), wrapped: false },
        ];
        let links = extract_terminal_logical_links(&rows);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].text, "https://example.com/a/bc?x=1");
        assert_eq!((links[0].start_row, links[0].end_row), (4, 5));
        assert!(terminal_link_hit(&links[0], 4, 5));
        assert!(terminal_link_hit(&links[0], 5, 0));
        assert!(!terminal_link_hit(&links[0], 4, 3));
    }

    #[test]
    fn path_targets_resolve_like_upstream() {
        assert_eq!(
            resolve_terminal_path_link_target(
                "src/components/ThreadTerminalDrawer.tsx:42:7",
                "/Users/julius/project",
            ),
            "/Users/julius/project/src/components/ThreadTerminalDrawer.tsx:42:7",
        );
        assert_eq!(
            resolve_terminal_path_link_target(
                "/Users/julius/project/src/main.ts:12",
                "/Users/julius/project",
            ),
            "/Users/julius/project/src/main.ts:12",
        );
        assert_eq!(
            resolve_terminal_path_link_target(
                "src/main.ts:12",
                r"C:\Users\julius\project",
            ),
            r"C:\Users\julius\project\src\main.ts:12",
        );
        assert_eq!(
            resolve_terminal_path_link_target(
                "./linkfolder",
                "C:/Users/Administrator/Downloads/notification-workspace",
            ),
            r"C:\Users\Administrator\Downloads\notification-workspace\.\linkfolder",
        );
        assert_eq!(
            resolve_terminal_path_link_target("~/file.txt", "C:/Users/Administrator/work"),
            r"C:\Users\Administrator\file.txt",
        );
    }

    #[test]
    fn insensitive_search_uses_unicode_lowercase() {
        let rows = vec![TerminalLogicalRow {
            index: 0,
            text: "cafÉ".into(),
            wrapped: false,
        }];
        assert_eq!(search_terminal_logical_rows(&rows, "café", false).len(), 1);
    }

    #[test]
    fn search_preserves_spaces_on_wrapped_intermediate_rows() {
        let mut terminal = TerminalEmulator::new(4, 5);
        terminal.process("ab   cd");
        let rows = terminal_logical_rows(&terminal);
        assert_eq!(rows.first().map(|row| row.text.as_str()), Some("ab   "));
        assert_eq!(search_terminal_logical_rows(&rows, "ab   cd", true).len(), 1);
    }

    #[test]
    fn parser_tracks_mouse_mode_and_encoding() {
        let mut terminal = TerminalEmulator::new(24, 80);
        terminal.process("\x1b[?1000h\x1b[?1006h");
        assert_eq!(
            terminal.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::PressRelease
        );
        assert_eq!(
            terminal.screen().mouse_protocol_encoding(),
            vt100::MouseProtocolEncoding::Sgr
        );
    }

    #[test]
    fn mouse_report_uses_sgr_release_suffix_and_modifiers() {
        assert_eq!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::PressRelease,
                vt100::MouseProtocolEncoding::Sgr,
                TerminalMousePhase::Press,
                0,
                2,
                3,
                16,
            )
            .as_deref(),
            Some("\x1b[<16;2;3M")
        );
        assert_eq!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::PressRelease,
                vt100::MouseProtocolEncoding::Sgr,
                TerminalMousePhase::Release,
                1,
                2,
                3,
                0,
            )
            .as_deref(),
            Some("\x1b[<1;2;3m")
        );
    }

    #[test]
    fn mouse_report_uses_legacy_release_button_and_motion_bit() {
        assert_eq!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::PressRelease,
                vt100::MouseProtocolEncoding::Default,
                TerminalMousePhase::Release,
                0,
                2,
                3,
                0,
            )
            .as_deref(),
            Some("\x1b[M#\"#")
        );
        assert_eq!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::AnyMotion,
                vt100::MouseProtocolEncoding::Default,
                TerminalMousePhase::Motion,
                3,
                2,
                3,
                0,
            )
            .as_deref(),
            Some("\x1b[MC\"#")
        );
    }

    #[test]
    fn mouse_report_modes_gate_release_and_motion_events() {
        assert!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::Press,
                vt100::MouseProtocolEncoding::Sgr,
                TerminalMousePhase::Release,
                0,
                1,
                1,
                0,
            )
            .is_none()
        );
        assert!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::ButtonMotion,
                vt100::MouseProtocolEncoding::Sgr,
                TerminalMousePhase::Motion,
                3,
                1,
                1,
                0,
            )
            .is_none()
        );
        assert!(
            terminal_mouse_report(
                vt100::MouseProtocolMode::AnyMotion,
                vt100::MouseProtocolEncoding::Sgr,
                TerminalMousePhase::Motion,
                3,
                1,
                1,
                0,
            )
            .is_some()
        );
    }

    #[test]
    fn parser_interprets_cursor_and_color_controls() {
        let mut terminal = TerminalEmulator::new(24, 80);
        terminal.process("hello\x1b[2;3H\x1b[31mR\x1b[0m");
        let screen = terminal.screen_at_scrollback();
        assert_eq!(screen.cell(0, 0).map(vt100::Cell::contents), Some("h"));
        assert_eq!(screen.cell(1, 2).map(vt100::Cell::contents), Some("R"));
        assert_eq!(
            screen.cell(1, 2).map(vt100::Cell::fgcolor),
            Some(vt100::Color::Idx(1))
        );
    }

    #[test]
    fn resize_reflows_grid_like_xterm() {
        let mut terminal = TerminalEmulator::new(24, 80);
        terminal.process("abcdefghijklmnopqrstuvwxyz");
        terminal.resize(24, 10);
        assert_eq!(terminal.size(), (24, 10));
    }

    #[test]
    fn key_encoding_uses_application_cursor_mode() {
        let ev = key(Key::Up);
        assert_eq!(terminal_key_data(&ev, false).as_deref(), Some("\x1b[A"));
        assert_eq!(terminal_key_data(&ev, true).as_deref(), Some("\x1bOA"));
    }

    #[test]
    fn ctrl_letters_and_word_navigation_match_upstream() {
        let mut ev = key(Key::Text("c".into()));
        ev.mods = mods(false, false, true);
        assert_eq!(terminal_key_data(&ev, false).as_deref(), Some("\x03"));
        let mut left = key(Key::Left);
        left.mods = mods(false, false, true);
        assert_eq!(terminal_key_data(&left, false).as_deref(), Some("\x1bb"));
        left.mods = mods(false, true, false);
        assert_eq!(terminal_key_data(&left, false).as_deref(), Some("\x1bb"));
        let mut enter = key(Key::Enter);
        enter.mods = mods(true, false, false);
        assert_eq!(terminal_key_data(&enter, false).as_deref(), Some("\n"));
    }

    #[test]
    fn default_bar_cursor_is_not_inverted_into_text_spans() {
        let mut terminal = TerminalEmulator::new(5, 10);
        terminal.process("\x1b[5 q");
        let palette = terminal_palette(true);
        let rows = render_terminal_rows(terminal.screen(), &palette);
        assert_eq!(terminal_cursor_shape(terminal.screen()), TerminalCursorShape::Bar);
        assert_eq!(
            visible_terminal_cursor(terminal.screen()),
            Some((0, 0, TerminalCursorShape::Bar))
        );
        assert!(rows[0].spans.iter().all(|span| span.bg != Some(palette.cursor)));
    }

    #[test]
    fn cursor_blink_follows_explicit_steady_escape_sequences() {
        let mut terminal = TerminalEmulator::new(5, 10);
        assert!(terminal_cursor_blinks(terminal.screen()));
        terminal.process("\x1b[6 q");
        assert!(!terminal_cursor_blinks(terminal.screen()));
        assert_eq!(terminal_cursor_shape(terminal.screen()), TerminalCursorShape::Bar);
        terminal.process("\x1b[5 q");
        assert!(terminal_cursor_blinks(terminal.screen()));
    }

    #[test]
    fn explicit_block_cursor_stays_inverse() {
        let mut terminal = TerminalEmulator::new(5, 10);
        terminal.process("\x1b[2 q");
        let palette = terminal_palette(true);
        let rows = render_terminal_rows(terminal.screen(), &palette);
        assert_eq!(terminal_cursor_shape(terminal.screen()), TerminalCursorShape::Block);
        assert_eq!(rows[0].spans.first().and_then(|span| span.bg), Some(palette.cursor));
    }

    #[test]
    fn trailing_blank_cells_are_omitted_but_interior_padding_stays() {
        let mut terminal = TerminalEmulator::new(5, 12);
        terminal.process("ab  cd");
        let palette = terminal_palette(true);
        let rows = render_terminal_rows(terminal.screen(), &palette);
        assert_eq!(rows[0].text, "ab  cd");
    }

    #[test]
    fn terminal_font_settings_follow_upstream_bounds_and_sanitization() {
        assert_eq!(normalize_terminal_font_size(None), TERMINAL_DEFAULT_FONT_SIZE);
        assert_eq!(normalize_terminal_font_size(Some(2)), TERMINAL_MIN_FONT_SIZE);
        assert_eq!(normalize_terminal_font_size(Some(99)), TERMINAL_MAX_FONT_SIZE);
        assert_eq!(normalize_terminal_font_family(concat!("Fira Code;{}<>", "\n", "\r")), "Fira Code");
    }

    #[test]
    fn custom_terminal_family_gets_monospace_fallback() {
        assert_eq!(
            terminal_family_stack("Cascadia Code").as_deref(),
            Some("\"Cascadia Code\", ui-monospace, monospace")
        );
        assert_eq!(
            terminal_family_stack("ui-monospace").as_deref(),
            Some("ui-monospace, monospace")
        );
        assert_eq!(
            terminal_family_stack("Fira Code, Menlo").as_deref(),
            Some("Fira Code, Menlo, ui-monospace, monospace")
        );
        assert_eq!(
            terminal_family_stack("  Fira   Code  ").as_deref(),
            Some("\"Fira Code\", ui-monospace, monospace")
        );
        assert_eq!(
            terminal_family_stack("'Cascadia Code'").as_deref(),
            Some("'Cascadia Code', ui-monospace, monospace")
        );
        assert_eq!(terminal_family_stack(""), None);
        assert_eq!(
            effective_terminal_family_stack(""),
            TERMINAL_DEFAULT_FAMILY_STACK
        );
    }

    #[test]
    fn terminal_metrics_measure_the_active_font_size() {
        let small = measure_terminal_metrics(
            TextStyle::new(10.0, TERMINAL_FONT_WEIGHT).family(Family::SystemMono),
            None,
        );
        let large = measure_terminal_metrics(
            TextStyle::new(22.0, TERMINAL_FONT_WEIGHT).family(Family::SystemMono),
            None,
        );
        assert!(small.cell_width > 0.0 && small.cell_height > 0.0);
        assert!(large.cell_width > small.cell_width);
        assert!(large.cell_height > small.cell_height);
    }

    #[test]
    fn terminal_metrics_accept_a_custom_family_override() {
        let family = terminal_family_stack("Cascadia Code");
        let metrics = measure_terminal_metrics(
            TextStyle::new(12.0, TERMINAL_FONT_WEIGHT).family(Family::SystemMono),
            family.as_deref(),
        );
        assert!(metrics.cell_width >= 4.0);
        assert!(metrics.cell_height >= 10.0);
    }

    #[test]
    fn terminal_grid_uses_measured_cell_metrics() {
        let metrics = TerminalMetrics {
            cell_width: 10.0,
            cell_height: 20.0,
        };
        assert_eq!(terminal_grid_size(205.0, 85.0, metrics), (20, 5));
    }

    #[test]
    fn paste_is_bracketed_only_when_mode_is_active() {
        assert_eq!(terminal_paste_data("abc", false), "abc");
        assert_eq!(terminal_paste_data("abc", true), "\x1b[200~abc\x1b[201~");
    }
}
