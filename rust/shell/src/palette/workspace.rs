use super::{close_sidebar_palette, open_sidebar_palette, SidebarPaletteRow, SidebarPaletteTarget};
use crate::commands::{push_error_toast, send, ShellCommand};
use crate::ShellState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    #[default]
    General,
    Import,
    ImportReview,
    ImportId,
    Files,
    Content,
    Commands,
    Line,
    Locations,
    Fixes,
    Rename,
    Recent,
}

impl Mode {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::General => "Search chats or run a command",
            Self::Import => "Search chats or paste a session ID",
            Self::ImportReview => "Import chat",
            Self::ImportId => "Enter the session ID",
            Self::Files => "Search files",
            Self::Content => "Search file contents",
            Self::Commands => "Editor commands",
            Self::Line => "Go to line",
            Self::Locations => "Locations",
            Self::Fixes => "Quick fixes",
            Self::Rename => "Rename symbol",
            Self::Recent => "Recent views",
        }
    }
}

#[derive(Default)]
pub(crate) struct WorkspacePalette {
    pub mode: Mode,
    pub message: String,
    pub(super) import: super::imports::State,
    rows: Vec<SidebarPaletteRow>,
    edits: Vec<Value>,
    root: String,
    path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum View {
    Thread(String),
    Settings(String),
    Plugins,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Location {
    pub root: String,
    pub path: String,
    pub line: usize,
    pub span: Option<(usize, usize)>,
}

fn utf8_offset(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units == offset {
            return Some(i);
        }
        units += c.len_utf16();
        if units > offset {
            return None;
        }
    }
    (units == offset).then_some(text.len())
}

pub(crate) fn reveal(s: &mut ShellState, location: &Location, tx: &mut rune::Tx) {
    let input = &mut s.explorer_file_input;
    let text = &input.text;
    let line = text
        .split_inclusive('\n')
        .take(location.line)
        .map(str::len)
        .sum::<usize>();
    let range = location.span.and_then(|(start, len)| {
        Some((
            utf8_offset(text, start)?,
            utf8_offset(text, start.checked_add(len)?)?,
        ))
    });
    let (start, end) = range.unwrap_or((line, line));
    input.set_selection(start, end);
    tx.focus("explorer-file-input", false);
    tx.scroll_to(
        "explorer-editor-scroll",
        0.,
        (location.line.saturating_sub(3) as f32) * crate::type_::mono_caption().line_height,
    );
}

fn row(
    target: SidebarPaletteTarget,
    group: &'static str,
    title: String,
    meta: String,
    snippet: Option<String>,
) -> SidebarPaletteRow {
    SidebarPaletteRow {
        target,
        group,
        title,
        meta,
        snippet,
        score: 0,
        recency: String::new(),
    }
}

fn line_position(text: &str, query: &str) -> Option<(usize, usize)> {
    let (line, column) = query.trim().split_once(':').unwrap_or((query.trim(), "1"));
    let line = line.parse::<usize>().ok()?.checked_sub(1)?;
    let column = column.parse::<usize>().ok()?.checked_sub(1)?;
    let mut lines = text.split('\n');
    let mut offset = 0;
    for _ in 0..line {
        offset += lines.next()?.encode_utf16().count() + 1;
    }
    let current = lines.next()?.trim_end_matches('\r');
    utf8_offset(current, column)?;
    Some((line, offset + column))
}

pub(super) fn rows(s: &ShellState) -> Vec<SidebarPaletteRow> {
    let palette = &s.workspace_palette;
    if palette.mode == Mode::Line {
        let query = s.sidebar_palette_input.text.trim();
        let Some((line, offset)) = line_position(&s.explorer_file_input.text, query) else {
            return Vec::new();
        };
        let location = Location {
            root: s.explorer_file_root.clone(),
            path: s.explorer_file_path.clone(),
            line,
            span: Some((offset, 0)),
        };
        return vec![row(
            SidebarPaletteTarget::Location(location),
            "Editor",
            format!("Go to {query}"),
            s.explorer_file_path.clone(),
            None,
        )];
    }
    if matches!(
        palette.mode,
        Mode::Import | Mode::ImportReview | Mode::ImportId
    ) {
        return super::imports::rows(s);
    }
    if matches!(palette.mode, Mode::Files | Mode::Content | Mode::Recent) {
        return palette.rows.clone();
    }
    let query = super::palette_normalize(&s.sidebar_palette_input.text);
    palette
        .rows
        .iter()
        .filter(|r| super::palette_normalize(&r.title).contains(&query))
        .cloned()
        .collect()
}

pub(super) fn show(s: &mut ShellState, mode: Mode, tx: &mut rune::Tx) {
    let hidden = s.sidebar_hidden;
    open_sidebar_palette(s);
    s.sidebar_hidden = hidden;
    s.workspace_palette.mode = mode;
    tx.focus("sidebar-palette-input", false);
}

pub(super) fn query_changed(s: &mut ShellState) {
    let p = &mut s.workspace_palette;
    match p.mode {
        Mode::General => crate::commands::signal_sidebar_palette_query_changed(),
        Mode::Files | Mode::Content => {
            p.rows.clear();
            let length = s.sidebar_palette_input.text.trim().chars().count();
            p.message = if length == 0 {
                "Enter a search term".into()
            } else if length == 1 && p.mode == Mode::Content {
                "Enter at least two characters".into()
            } else {
                crate::commands::signal_sidebar_palette_query_changed();
                "Searching…".into()
            };
        }
        _ => {}
    }
}

pub(crate) fn search_request(s: &ShellState) -> Option<(Mode, String)> {
    let p = &s.workspace_palette;
    matches!(p.mode, Mode::Files | Mode::Content).then(|| (p.mode, p.root.clone()))
}

pub(crate) fn search_results(
    s: &mut ShellState,
    mode: Mode,
    root: String,
    query: String,
    result: Result<Option<Value>, String>,
) {
    if search_request(s) != Some((mode, root.clone()))
        || s.sidebar_palette_input.text.trim() != query
    {
        return;
    }
    let p = &mut s.workspace_palette;
    p.rows.clear();
    p.message.clear();
    let data = match result {
        Ok(Some(data)) => data,
        Ok(None) => {
            p.message = "Empty search response".into();
            return;
        }
        Err(err) => {
            p.message = err;
            return;
        }
    };
    let content = mode == Mode::Content;
    let key = if content { "matches" } else { "entries" };
    for entry in data[key].as_array().into_iter().flatten() {
        let Some(path) = entry["path"].as_str() else {
            continue;
        };
        let number = entry["lineNumber"].as_u64().unwrap_or(1) as usize;
        let location = Location {
            root: root.clone(),
            path: path.into(),
            line: number.saturating_sub(1),
            span: None,
        };
        p.rows.push(row(
            SidebarPaletteTarget::Location(location),
            mode.label(),
            path.into(),
            if content {
                format!("Line {number}")
            } else {
                String::new()
            },
            entry["lineText"].as_str().map(str::to_owned),
        ));
    }
}

pub(crate) fn record_view(s: &mut ShellState) {
    let view = match s.surface.as_str() {
        "chat" => match &s.selected_thread {
            Some(id)
                if s.threads
                    .iter()
                    .any(|t| &t.id == id && super::thread_sidebar_visible(t)) =>
            {
                View::Thread(id.clone())
            }
            _ => return,
        },
        "settings" => View::Settings(s.settings_section.clone()),
        "plugins" => View::Plugins,
        _ => return,
    };
    if s.recent_views.first() == Some(&view) {
        return;
    }
    s.recent_views.retain(|old| {
        !matches!((old, &view), (View::Settings(_), View::Settings(_))) && old != &view
    });
    s.recent_views.insert(0, view);
    s.recent_views.truncate(5);
    crate::preferences::save_navigation(s);
}

fn cycle(s: &mut ShellState, backwards: bool, tx: &mut rune::Tx) {
    if s.workspace_palette.mode != Mode::Recent {
        record_view(s);
        let rows: Vec<_> = s
            .recent_views
            .iter()
            .filter_map(|view| {
                let title = match view {
                    View::Plugins => "Plugins & Skills".into(),
                    View::Settings(name) => format!("Settings · {name}"),
                    View::Thread(id) => s
                        .threads
                        .iter()
                        .find(|t| &t.id == id && super::thread_sidebar_visible(t))?
                        .title
                        .clone(),
                };
                Some(row(
                    SidebarPaletteTarget::View(view.clone()),
                    "Recent views",
                    title,
                    String::new(),
                    None,
                ))
            })
            .collect();
        if rows.len() < 2 {
            return;
        }
        show(s, Mode::Recent, tx);
        s.workspace_palette.rows = rows;
    }
    let len = s.workspace_palette.rows.len();
    let delta = if backwards { len - 1 } else { 1 };
    s.sidebar_palette_selected = (s.sidebar_palette_selected + delta) % len;
}

pub(crate) fn poll_switcher(s: &mut ShellState, tx: &mut rune::Tx) {
    if s.workspace_palette.mode != Mode::Recent {
        return;
    }
    // A synthetic key chord can carry Control without a separate flagsChanged
    // event. Consult the current session flags while the switcher is up.
    #[cfg(target_os = "macos")]
    let held = {
        use objc2_core_graphics::{CGEventFlags, CGEventSource, CGEventSourceStateID};
        CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState)
            .contains(CGEventFlags::MaskControl)
    };
    #[cfg(not(target_os = "macos"))]
    let held = tx.mods().ctrl;
    if held {
        tx.wake_after(std::time::Duration::from_millis(80));
    } else {
        release(s, tx);
    }
}

pub(crate) fn release(s: &mut ShellState, tx: &mut rune::Tx) {
    if s.sidebar_palette_open && s.workspace_palette.mode == Mode::Recent {
        if let Some(item) = s.workspace_palette.rows.get(s.sidebar_palette_selected) {
            activate(s, item.target.clone(), tx);
        }
    }
}

fn open_location(s: &mut ShellState, location: Location, tx: &mut rune::Tx) {
    s.dock_chooser_open = false;
    if !s.dock_panes.iter().any(|p| p == "explorer") {
        s.dock_panes.push("explorer".into());
    }
    s.dock_active = "explorer".into();
    if location.root == s.explorer_file_root
        && location.path == s.explorer_file_path
        && !s.explorer_file_loading
    {
        reveal(s, &location, tx);
    } else if s.explorer_file_saving || s.explorer_file_input.text != s.explorer_file_original {
        push_error_toast(
            s,
            "Unsaved changes",
            "Save the open file before switching files.",
        );
    } else {
        send(ShellCommand::OpenLocation(location));
    }
}

pub(super) fn activate(s: &mut ShellState, target: SidebarPaletteTarget, tx: &mut rune::Tx) {
    let palette = std::mem::take(&mut s.workspace_palette);
    close_sidebar_palette(s);
    match target {
        SidebarPaletteTarget::View(View::Thread(id)) => crate::commands::open_thread(s, id, tx),
        SidebarPaletteTarget::View(View::Plugins) => {
            s.surface = "plugins".into();
            send(ShellCommand::FetchPluginLibrary);
        }
        SidebarPaletteTarget::View(View::Settings(section)) => {
            crate::settings::open_settings_surface(s);
            crate::settings::select_settings_section(s, &section);
        }
        SidebarPaletteTarget::Location(loc) => open_location(s, loc, tx),
        SidebarPaletteTarget::Editor(command) => {
            crate::dispatch_keybinding_command(s, command, tx);
        }
        SidebarPaletteTarget::Fix(i) => {
            if let Some(changes) = palette.edits.get(i) {
                apply_changes(s, &palette.root, &palette.path, changes, tx);
            }
        }
        _ => {}
    }
}

const COMMANDS: &[(&str, &str)] = &[
    ("Go to Definition", "editor.goToDefinition"),
    ("Find All References", "editor.findReferences"),
    ("Quick Fix", "editor.quickFix"),
    ("Rename Symbol", "editor.rename"),
    ("Go to Line", "editor.goToLine"),
    ("Go to Symbol", "editor.goToSymbol"),
    ("Problems", "editor.problems"),
    ("Format Document", "editor.format"),
    ("Organize Imports", "editor.organizeImports"),
    ("Save File", "editor.file.save"),
    ("Toggle Breakpoint", "editor.debug.toggleBreakpoint"),
    ("Start Debugging", "editor.debug.start"),
    ("Stop Debugging", "editor.debug.stop"),
    ("Step Over", "editor.debug.stepOver"),
    ("Step Into", "editor.debug.stepInto"),
    ("Step Out", "editor.debug.stepOut"),
];

pub(crate) fn command(s: &mut ShellState, command: &str, tx: &mut rune::Tx) -> bool {
    match command {
        "view.recent.next" | "view.recent.previous" => {
            cycle(s, command.ends_with("previous"), tx);
            return true;
        }
        "search.files" | "search.content" => {
            let Some(root) = crate::workspace_dock::explorer_root(s) else {
                push_error_toast(s, "Search unavailable", "Open a project first.");
                return true;
            };
            show(
                s,
                if command == "search.files" {
                    Mode::Files
                } else {
                    Mode::Content
                },
                tx,
            );
            s.workspace_palette.root = root;
            query_changed(s);
            return true;
        }
        _ => {}
    }
    if s.dock_active != "explorer" || s.explorer_file_path.is_empty() || s.explorer_file_loading {
        return false;
    }
    match command {
        "editor.commands" => {
            show(s, Mode::Commands, tx);
            s.workspace_palette.rows = COMMANDS
                .iter()
                .map(|&(title, id)| {
                    row(
                        SidebarPaletteTarget::Editor(id),
                        "Editor",
                        title.into(),
                        String::new(),
                        None,
                    )
                })
                .collect();
        }
        "editor.rename" => {
            show(s, Mode::Rename, tx);
            s.workspace_palette.message = "Enter a new name and press Return".into();
        }
        "editor.goToDefinition" => request(s, "definition", None, tx),
        "editor.goToLine" => {
            show(s, Mode::Line, tx);
            s.workspace_palette.message = "Enter a line number or line:column".into();
        }
        "editor.goToSymbol" => request(s, "documentSymbols", None, tx),
        "editor.problems" => request(s, "diagnostics", None, tx),
        "editor.findReferences" => request(s, "references", None, tx),
        "editor.quickFix" => request(s, "codeActions", None, tx),
        "editor.format" => request(s, "format", None, tx),
        "editor.organizeImports" => request(s, "organizeImports", None, tx),
        _ => return false,
    }
    true
}

pub(super) fn rename(s: &mut ShellState, tx: &mut rune::Tx) {
    let name = s.sidebar_palette_input.text.trim().to_owned();
    if !name.is_empty() {
        request(s, "rename", Some(name), tx);
    }
}

fn request(s: &mut ShellState, operation: &'static str, name: Option<String>, tx: &mut rune::Tx) {
    if s.explorer_file_truncated || s.explorer_file_saving {
        push_error_toast(
            s,
            "Editor unavailable",
            "The editor needs the complete file and a finished save.",
        );
        return;
    }
    let input = &s.explorer_file_input;
    let start = input.anchor.min(input.focus);
    let end = input.anchor.max(input.focus);
    let offset = input.text[..start].encode_utf16().count();
    let length = input.text[start..end].encode_utf16().count();
    let payload = json!({
        "cwd":s.explorer_file_root,"relativePath":s.explorer_file_path,
        "operation":operation,"offset":offset,"length":length,"newName":name,
        "documents":[{"relativePath":s.explorer_file_path,"contents":input.text,"version":1}]
    });
    show(
        s,
        if operation == "codeActions" {
            Mode::Fixes
        } else {
            Mode::Locations
        },
        tx,
    );
    s.workspace_palette.message = "Loading…".into();
    s.workspace_palette.root = s.explorer_file_root.clone();
    s.workspace_palette.path = s.explorer_file_path.clone();
    s.editor_request = s.editor_request.wrapping_add(1);
    send(ShellCommand::EditorRequest(
        s.editor_request,
        operation,
        payload,
    ));
}

pub(crate) fn editor_result(
    s: &mut ShellState,
    id: u64,
    operation: &str,
    payload: Value,
    result: Result<Option<Value>, String>,
    tx: &mut rune::Tx,
) {
    if s.editor_request != id || !matches!(s.workspace_palette.mode, Mode::Locations | Mode::Fixes)
    {
        return;
    }
    let p = &mut s.workspace_palette;
    if payload["relativePath"] != s.explorer_file_path
        || payload["cwd"] != s.explorer_file_root
        || payload["documents"][0]["contents"] != s.explorer_file_input.text
    {
        p.message = "File changed. Run the command again.".into();
        return;
    }
    let value = match result {
        Ok(Some(value)) => value,
        Ok(None) => {
            p.message = "Empty editor response".into();
            return;
        }
        Err(err) => {
            p.message = err;
            return;
        }
    };
    p.message.clear();
    if value["edits"].is_array() {
        let root = p.root.clone();
        let path = p.path.clone();
        close_sidebar_palette(s);
        apply_changes(s, &root, &path, &value["edits"], tx);
        return;
    }
    for action in value["actions"].as_array().into_iter().flatten() {
        let Some(title) = action["title"].as_str() else {
            continue;
        };
        p.rows.push(row(
            SidebarPaletteTarget::Fix(p.edits.len()),
            "Quick fixes",
            title.into(),
            String::new(),
            None,
        ));
        p.edits.push(action["edits"].clone());
    }
    let (field, group) = match operation {
        "documentSymbols" => ("symbols", "Symbols"),
        "diagnostics" => ("diagnostics", "Problems"),
        _ => ("locations", "Locations"),
    };
    let mut starts = vec![0usize];
    if operation == "diagnostics" {
        for line in s.explorer_file_input.text.split_inclusive('\n') {
            if line.ends_with('\n') {
                starts.push(starts.last().unwrap() + line.encode_utf16().count());
            }
        }
    }
    for entry in value[field].as_array().into_iter().flatten() {
        let item = entry.get("location").unwrap_or(entry);
        let path = item["relativePath"].as_str().unwrap_or(&p.path);
        let Some(start) = item["start"].as_u64().map(|n| n as usize) else {
            continue;
        };
        let (line, character) = if operation == "diagnostics" {
            let line = starts.partition_point(|offset| *offset <= start) - 1;
            (line, start - starts[line])
        } else {
            (
                item["line"].as_u64().unwrap_or(0) as usize,
                item["character"].as_u64().unwrap_or(0) as usize,
            )
        };
        let title = entry["name"]
            .as_str()
            .or_else(|| entry["message"].as_str())
            .unwrap_or(path);
        let location = Location {
            root: p.root.clone(),
            path: path.into(),
            line,
            span: Some((start, item["length"].as_u64().unwrap_or(0) as usize)),
        };
        p.rows.push(row(
            SidebarPaletteTarget::Location(location),
            group,
            title.into(),
            format!("{}:{}", line + 1, character + 1),
            entry["kind"]
                .as_str()
                .or_else(|| entry["severity"].as_str())
                .map(str::to_owned),
        ));
    }
    if p.rows.is_empty() && operation == "diagnostics" {
        p.message = "No problems found in this file".into();
    }
    if operation == "definition" && p.rows.len() == 1 {
        let target = p.rows[0].target.clone();
        activate(s, target, tx);
    }
}

fn edited_text(text: &str, edits: &[Value]) -> Option<String> {
    let mut changes = Vec::new();
    for edit in edits {
        let start = edit["start"].as_u64()? as usize;
        let end = start.checked_add(edit["length"].as_u64()? as usize)?;
        changes.push((
            utf8_offset(text, start)?,
            utf8_offset(text, end)?,
            edit["newText"].as_str()?,
        ));
    }
    changes.sort_by_key(|change| change.0);
    let mut output = String::new();
    let mut cursor = 0;
    for (start, end, replacement) in changes {
        output.push_str(text.get(cursor..start)?);
        output.push_str(replacement);
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    Some(output)
}

fn apply_changes(s: &mut ShellState, root: &str, path: &str, changes: &Value, tx: &mut rune::Tx) {
    let files = changes.as_array().map(Vec::as_slice).unwrap_or_default();
    if files.is_empty() {
        return;
    }
    let [file] = files else {
        push_error_toast(
            s,
            "Multiple files affected",
            "This edit requires a multi-file transaction.",
        );
        return;
    };
    if s.explorer_file_root != root
        || s.explorer_file_path != path
        || file["relativePath"] != path
        || file["expectedContents"] != s.explorer_file_input.text
        || s.explorer_file_saving
    {
        push_error_toast(
            s,
            "Cannot apply edit",
            "The edit does not match the current file.",
        );
        return;
    }
    let Some(next) = file["edits"]
        .as_array()
        .and_then(|edits| edited_text(&s.explorer_file_input.text, edits))
    else {
        push_error_toast(
            s,
            "Cannot apply edit",
            "Invalid or overlapping source ranges.",
        );
        return;
    };
    s.explorer_file_input
        .set_selection(0, s.explorer_file_input.text.len());
    s.explorer_file_input.insert(&next);
    tx.focus("explorer-file-input", false);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn line_and_column_use_one_based_utf16_positions() {
        let text = "é\r\n𝄞abc\n";
        assert_eq!(line_position(text, "2:3"), Some((1, 5)));
        assert_eq!(line_position(text, "3"), Some((2, 9)));
        for query in ["0", "2:2", "2:7", "4", "1:0"] {
            assert_eq!(line_position(text, query), None);
        }
    }

    #[test]
    fn typescript_edits_respect_surrogate_pairs_and_original_offsets() {
        let text = "a𐐀 = 1";
        let edits =
            json!([{"start":6,"length":1,"newText":"42"},{"start":1,"length":2,"newText":"b"}]);
        assert_eq!(
            edited_text(text, edits.as_array().unwrap()).as_deref(),
            Some("ab = 42")
        );
        assert_eq!(utf8_offset(text, 2), None);
        let overlap =
            json!([{"start":0,"length":3,"newText":""},{"start":1,"length":2,"newText":"x"}]);
        assert_eq!(edited_text(text, overlap.as_array().unwrap()), None);
    }
}
