//! Renderer-side terminal emulation, mirroring upstream xterm.js instead of
//! treating PTY output as an append-only text log.

#[cfg(test)]
use rune::Mods;
use rune::{Color, Key, KeyEvent, Span};
use std::num::NonZeroU16;

pub const TERMINAL_SCROLLBACK_LINES: usize = 5_000;
pub const TERMINAL_FONT_SIZE: f32 = 12.0;
pub const TERMINAL_FONT_WEIGHT: f32 = 300.0;
pub const TERMINAL_BOLD_FONT_WEIGHT: f32 = 500.0;
pub const TERMINAL_CELL_WIDTH: f32 = 7.2;
pub const TERMINAL_CELL_HEIGHT: f32 = 15.0;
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

pub fn terminal_grid_size(width: f32, height: f32) -> (u16, u16) {
    let cols = (width / TERMINAL_CELL_WIDTH).floor() as i32;
    let rows = (height / TERMINAL_CELL_HEIGHT).floor() as i32;
    (
        cols.clamp(TERMINAL_MIN_COLS as i32, TERMINAL_MAX_COLS as i32) as u16,
        rows.clamp(TERMINAL_MIN_ROWS as i32, TERMINAL_MAX_ROWS as i32) as u16,
    )
}

pub struct TerminalEmulator {
    parser: vt100::Parser,
    pub layout_size: Option<(u16, u16)>,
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
    pub fn note_layout(&mut self, width: f32, height: f32) -> Option<(u16, u16)> {
        if width <= 1.0 || height <= 1.0 {
            return None;
        }
        let size = terminal_grid_size(width, height);
        if self.layout_size == Some(size) {
            return None;
        }
        self.layout_size = Some(size);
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

fn rgb(value: (u8, u8, u8)) -> Color {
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
    fn paste_is_bracketed_only_when_mode_is_active() {
        assert_eq!(terminal_paste_data("abc", false), "abc");
        assert_eq!(terminal_paste_data("abc", true), "\x1b[200~abc\x1b[201~");
    }
}
