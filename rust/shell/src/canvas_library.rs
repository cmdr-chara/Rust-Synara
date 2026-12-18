//! Design library. The native list RPC returns one archive scope at a time.
mod dialog;
mod actions;
pub use actions::menu;
use crate::central_icons::{CI_COLOR_PALETTE, CI_PLUS};
use crate::commands::{ShellCommand, send};
use crate::design_canvas::CanvasWorkSummary;
use crate::{El, Kit, ShellState, TextEdit, col, el, row, text, type_};

const PAGE_SIZE: usize = 50;

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Section {
    #[default]
    Recent,
    Files,
    Archive,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Resource {
    Canvas,
    Folder,
}

impl Resource {
    pub fn title(self) -> &'static str {
        match self {
            Self::Canvas => "New canvas",
            Self::Folder => "New folder",
        }
    }
}

#[derive(PartialEq)]
struct Folder {
    archived: bool,
    id: String,
    title: String,
    parent: Option<String>,
}

#[derive(Default)]
pub struct Library {
    pub visible: bool,
    pub section: Section,
    pub works: Vec<CanvasWorkSummary>,
    pub search: TextEdit,
    offset: usize,
    pub naming: Option<Resource>,
    pub(crate) renaming: Option<String>,
    pub(crate) organizing: bool,
    menu: Option<actions::Menu>,
    pub(crate) updating: bool,
    folders: Vec<Folder>,
    folder_id: Option<String>,
    pub creating: bool,
    draft: dialog::Draft,
    pub list_view: bool,
}

pub(crate) fn rename(s: &mut ShellState, kind: Resource, id: String, title: String, tx: &mut rune::Tx) {
    s.canvas_library.dismiss_actions();
    s.canvas_library.organizing = false;
    s.canvas_library.renaming = Some(id);
    s.canvas_library.naming = Some(kind);
    s.space_creator_input = TextEdit::new(title);
    s.space_creator_error.clear();
    tx.focus("space-creator-input", true);
}

impl Library {
    pub(crate) fn organize(&mut self, work: &serde_json::Value) {
        self.organizing = true;
        self.draft = dialog::Draft::default();
        self.draft.folder = work["folderId"].as_str().map(str::to_owned);
        self.draft.project = work["projectId"].as_str().map(str::to_owned);
        self.renaming = work["id"].as_str().map(str::to_owned);
        self.naming = Some(Resource::Canvas);
        self.section = Section::Recent;
        send(ShellCommand::CanvasList(self.section));
    }

    pub fn load(&mut self, data: &serde_json::Value) {
        let mut works = crate::design_canvas::parse_canvas_list(data);
        let mut previous: std::collections::HashMap<_, _> = self.works.drain(..)
            .map(|work| (work.id.clone(), work)).collect();
        for work in &mut works {
            if let Some(old) = previous.remove(&work.id) {
                if work.updated_at == old.updated_at && work.preview == old.preview {
                    work.preview = old.preview;
                }
            }
        }
        self.works = works;
        self.folders = data["folders"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some(Folder {
                    archived: item["archivedAt"].is_string(),
                    id: item["id"].as_str()?.to_owned(),
                    title: item["title"].as_str()?.to_owned(),
                    parent: item["folderId"].as_str().map(str::to_owned),
                })
            })
            .collect();
        if !self
            .folders
            .iter()
            .any(|f| Some(&f.id) == self.folder_id.as_ref())
        {
            self.folder_id = None;
        }
    }

    fn enter(&mut self, id: Option<String>) {
        self.menu = None;
        self.offset = 0;
        self.folder_id = id;
        self.search = TextEdit::default();
    }

    pub fn show(&mut self, section: Section) {
        self.menu = None;
        if self.section != section {
            self.enter(None);
            self.works.clear();
            self.folders.clear();
        }
        self.section = section;
        self.visible = true;
        send(ShellCommand::CanvasList(section));
    }
}

pub use dialog::fields;
pub use dialog::popup;

pub fn new_button(resource: Resource, k: &Kit) -> El {
    let canvas = resource == Resource::Canvas;
    let color = if canvas { k.c.bg_base } else { k.c.text_base };
    row()
        .key(format!("dc-new-{}", resource.title()))
        .role("button")
        .label(resource.title())
        .focusable(true)
        .press_on_return()
        .px(10.0)
        .h(28.0)
        .items_center()
        .gap(7.0)
        .radius(10.0)
        .fill(if canvas { k.c.text_base } else { k.c.layer_02 })
        .child(rune::icon(&CI_PLUS, 16.0).color(color))
        .child(text(resource.title()).font(type_::body()).color(color))
        .on_press_tx(move |s: &mut ShellState, tx| {
            let library = &mut s.canvas_library;
            library.draft = dialog::Draft::default();
            library.renaming = None;
            library.organizing = false;
            if library.section == Section::Files && library.search.text.trim().is_empty() {
                library.draft.folder = library.folder_id.clone();
            }
            tx.focus("space-creator-input", true);
            s.space_creator_input = TextEdit::default();
            s.space_creator_error.clear();
            s.canvas_library.naming = Some(resource);
        })
        .into()
}

pub fn submit(s: &mut ShellState) {
    if s.canvas_library.creating {
        return;
    }
    let title = s.space_creator_input.text.trim();
    if title.is_empty() || title.encode_utf16().count() > 120 {
        s.space_creator_error = "Enter a name of up to 120 characters.".into();
        return;
    }
    let Some(resource) = s.canvas_library.naming else {
        return;
    };
    let library = &mut s.canvas_library;
    if let Some(id) = &library.renaming {
        let mut patch = serde_json::json!({"id":id,"title":title});
        if library.organizing {
            patch["folderId"] = serde_json::json!(library.draft.folder);
            patch["projectId"] = serde_json::json!(library.draft.project);
        }
        library.creating = true;
        library.update(patch);
        return;
    }
    let folder = library.draft.folder.clone();
    let project = library.draft.project.clone();
    if folder.as_ref().is_some_and(|id| !library.folders.iter().any(|f| &f.id == id)) {
        s.space_creator_error = "Choose an available folder.".into();
        return;
    }
    if project.as_ref().is_some_and(|id| !s.projects.iter().any(|p| &p.id == id && p.kind != "chat")) {
        s.space_creator_error = "Choose an available project.".into();
        return;
    }
    library.creating = true;
    send(ShellCommand::CanvasCreate {
        resource,
        title: title.to_owned(),
        folder,
        project,
    });
}

fn option(label: &str, selected: bool, k: &Kit) -> El {
    el().key(format!("dc-option-{label}"))
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .press_on_return()
        .px(12.0)
        .h(32.0)
        .center()
        .radius(10.0)
        .fill(if selected {
            k.c.text_base.alpha(0.07)
        } else {
            rune::Color::TRANSPARENT
        })
        .hover_fill(k.c.layer_02)
        .child(text(label.to_owned()).font(type_::body()).color(if selected {
            k.c.text_base
        } else {
            k.c.text_muted
        }))
        .into()
}

fn controls(library: &Library, k: &Kit, width: f32) -> El {
    let mut tabs = row().key("dc-sections").gap(4.0);
    for (label, section) in [
        ("Recent", Section::Recent),
        ("Files", Section::Files),
        ("Archive", Section::Archive),
    ] {
        tabs = tabs.child(option(label, library.section == section, k).on_press(
            move |s: &mut ShellState| {
                s.canvas_library.enter(None);
                s.canvas_library.show(section)
            },
        ));
    }
    let tools = row().key("dc-search-tools").items_center().gap(8.0).child(
        row()
            .key("dc-search-box")
            .w((width - 72.0).clamp(96.0, 224.0))
            .h(28.0)
            .items_center()
            .gap(8.0)
            .px(10.0)
            .radius(11.0)
            .border(1.0, k.c.border_base)
            .child(
                rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 14.0)
                    .color(k.c.text_faint),
            )
            .child(
                rune::text_input(&library.search, type_::ui_sm())
                    .key("dc-search")
                    .label("Search works")
                    .grow(1.0)
                    .min_w(0.0)
                    .placeholder("Search works", k.c.text_faint)
                    .color(k.c.text_base)
                    .on_edit(|s: &mut ShellState| {
                        s.canvas_library.offset = 0;
                        &mut s.canvas_library.search
                    }),
            ),
    );
    let mut layout = row()
        .key("dc-layout")
        .px(2.0)
        .py(2.0)
        .radius(14.0)
        .fill(k.c.text_base.alpha(0.07));
    for (label, list, icon) in [
        ("Grid", false, &crate::central_icons::CI_LAYOUT_GRID_2),
        ("List", true, &crate::central_icons::CI_LIST_BULLETS),
    ] {
        let active = library.list_view == list;
        layout = layout.child(
            el().key(format!("dc-layout-{label}"))
                .role("button")
                .label(label)
                .focusable(true)
                .press_on_return()
                .center()
                .size(30.0, 24.0)
                .radius(12.0)
                .fill(if active {
                    k.c.bg_base
                } else {
                    rune::Color::TRANSPARENT
                })
                .child(rune::icon(icon, 14.0).color(if active {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }))
                .on_press(move |s: &mut ShellState| {
                    s.canvas_library.list_view = list;
                    crate::preferences::save_appearance_settings(s);
                }),
        );
    }
    let tools = tools.child(layout);
    let mut bar = if width < 560.0 {
        col()
    } else {
        row().items_center()
    }
    .key("dc-controls")
    .gap(12.0)
    .w_full()
    .child(tabs);
    if width >= 560.0 {
        bar = bar.child(el().key("dc-tools-spacer").grow(1.0));
    }
    bar.child(tools).into()
}

fn work_card(work: &CanvasWorkSummary, width: f32, list: bool, k: &Kit) -> El {
    let id = work.id.clone();
    let preview_width = if list { 96.0 } else { (width - 10.0).max(1.0) };
    let preview_height = preview_width * 168.0 / 256.0;
    let image: El = if let Some(frame) = &work.preview {
        let width = frame.width.max(1.0) as f32;
        let height = frame.height.max(1.0) as f32;
        let scale = (preview_width / width).min(preview_height / height);
        crate::design_canvas::frame_content(frame, width * scale, height * scale, scale, k)
    } else {
        rune::icon(&CI_COLOR_PALETTE, if list { 20.0 } else { 36.0 })
            .color(k.c.text_faint)
            .into()
    };
    let preview = el()
        .key(format!("dc-preview-{id}"))
        .size(preview_width, preview_height)
        .clip_rounded(6.0)
        .radius(6.0)
        .center()
        .fill(k.c.layer_02)
        .child(crate::design_canvas::images::library_cover(work, image));
    let updated = if work.updated_at.is_empty() {
        format!("{} frames", work.frame_count)
    } else {
        crate::commands::relative_time_pub(&work.updated_at)
    };
    let details = col()
        .key(format!("dc-details-{id}"))
        .grow(1.)
        .min_w(0.0)
        .px(8.0)
        .py(8.0)
        .gap(2.0)
        .child(
            text(work.title.clone())
                .font(type_::label_medium())
                .color(k.c.text_base)
                .truncate(),
        )
        .child(
            text(format!(
                "{} {} · {updated}",
                work.page_count,
                if work.page_count == 1 {
                    "page"
                } else {
                    "pages"
                }
            ))
            .font(type_::ui_xs())
            .color(k.c.text_muted),
        );
    let card = if list {
        row().items_center().gap(8.0)
    } else {
        col().border(1.0, k.c.border_base).fill(k.c.layer_01)
    };
    let card = card.key(format!("dc-work-{id}"))
        .role("button")
        .label(format!("Open {}", work.title))
        .focusable(true)
        .press_on_return()
        .w(width)
        .px(4.0)
        .py(4.0)
        .radius(8.0)
        .hover_fill(k.c.layer_02)
        .child(preview)
        .child(row().items_center().min_w(0.).grow(1.).child(details)
            .child(actions::trigger(&id, &work.title, k)))
        .on_press(move |_: &mut ShellState| send(ShellCommand::CanvasOpen(id.clone())));
    actions::context(card, &work.id)
}

fn folder_bar(library: &Library, k: &Kit) -> El {
    let root = if library.section == Section::Archive {
        "Archive"
    } else {
        "Files"
    };
    let mut bar = row()
        .key("dc-trail")
        .w_full()
        .gap(4.0)
        .items_center()
        .child(
            option(root, false, k)
                .key("dc-folder-root")
                .label(format!("{root} root"))
                .on_press(|s: &mut ShellState| s.canvas_library.enter(None)),
        );
    let mut trail = Vec::new();
    let mut cursor = library.folder_id.as_ref();
    while let Some(id) = cursor {
        let Some(folder) = library.folders.iter().find(|f| &f.id == id) else {
            break;
        };
        if trail.contains(&folder) {
            break;
        }
        trail.push(folder);
        cursor = folder.parent.as_ref();
    }
    for folder in trail.into_iter().rev() {
        let id = folder.id.clone();
        bar = bar
            .child(text("/").font(type_::ui_sm()).color(k.c.text_muted))
            .child(
                el().key(format!("dc-trail-{id}"))
                    .role("button")
                    .label(folder.title.clone())
                    .min_w(0.0)
                    .px(6.0)
                    .py(4.0)
                    .radius(6.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        text(folder.title.clone())
                            .font(type_::ui_sm())
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .on_press(move |s: &mut ShellState| s.canvas_library.enter(Some(id.clone()))),
            );
    }
    if library.section == Section::Files {
        bar = bar
            .child(el().key("dc-trail-space").grow(1.0))
            .child(new_button(Resource::Folder, k));
    }
    bar.into()
}

fn folder_card(folder: &Folder, width: f32, k: &Kit) -> El {
    let id = folder.id.clone();
    let card = row()
        .key(format!("dc-folder-{id}"))
        .role("button")
        .label(format!("Open folder {}", folder.title))
        .focusable(true)
        .press_on_return()
        .items_center()
        .w(width)
        .h(48.0)
        .px(12.0)
        .gap(12.0)
        .radius(8.0)
        .border(1.0, k.c.border_base)
        .fill(k.c.layer_01)
        .hover_fill(k.c.layer_02)
        .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 16.0).color(k.c.text_muted))
        .child(
            text(folder.title.clone())
                .grow(1.)
                .min_w(0.)
                .font(type_::ui_sm())
                .color(k.c.text_base)
                .truncate(),
        )
        .child(actions::trigger(&id, &folder.title, k))
        .on_press(move |s: &mut ShellState| s.canvas_library.enter(Some(id.clone())));
    actions::context(card, &folder.id)
}

pub fn surface(library: &Library, k: &Kit, pane_width: f32) -> El {
    let pad = if pane_width >= 640.0 { 32.0 } else { 20.0 };
    let width = (pane_width - pad * 2.0).clamp(1.0, 1152.0);
    let query = library.search.text.trim();
    let needle = query.to_lowercase();
    let browsing = query.is_empty() && library.section != Section::Recent;
    let archive_root = library.section == Section::Archive && library.folder_id.is_none();
    let mut works: Vec<_> = library
        .works
        .iter()
        .filter(|w| !browsing || archive_root || w.folder_id == library.folder_id)
        .filter(|w| needle.is_empty() || w.title.to_lowercase().contains(&needle))
        .collect();
    if library.section == Section::Files {
        works.sort_by_cached_key(|w| w.title.to_lowercase());
    }
    let total = works.len();
    let last = total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE;
    let offset = library.offset.min(last);
    let end = (offset + PAGE_SIZE).min(total);
    let works = &works[offset..end];
    let mut content = col()
        .key("dc-library-content")
        .w(width)
        .gap(24.0)
        .child(controls(library, k, width));
    let count = if library.list_view {
        1
    } else {
        ((width + 24.0) / 280.0).floor().max(1.0) as usize
    };
    let card_width = (width + 24.0) / count as f32 - 24.0;
    let folders: Vec<_> = library
        .folders
        .iter()
        .filter(|f| browsing && (archive_root || f.parent == library.folder_id))
        .collect();
    if browsing {
        content = content.child(folder_bar(library, k));
    }
    for (index, group) in folders.chunks(count).enumerate() {
        let mut line = row().key(format!("dc-folder-line-{index}")).gap(24.0);
        for folder in group {
            line = line.child(folder_card(folder, card_width, k));
        }
        content = content.child(line);
    }
    if works.is_empty() && folders.is_empty() {
        let title = if !query.is_empty() {
            format!("Nothing matches “{query}”")
        } else if library.section == Section::Archive {
            "Your archive is empty".to_string()
        } else if library.folder_id.is_some() {
            "This folder is empty".to_string()
        } else {
            "A place for your ideas".to_string()
        };
        let mut empty = col()
            .key("dc-empty")
            .w_full()
            .items_center()
            .pt(80.0)
            .gap(12.0)
            .child(rune::icon(&CI_COLOR_PALETTE, 40.0).color(k.c.text_faint))
            .child(
                text(title)
                    .font(type_::ui_lg())
                    .color(k.c.text_base)
                    .w(width)
                    .wrap()
                    .align(rune::Align::Center),
            );
        if query.is_empty() && library.section != Section::Archive && library.folder_id.is_none() {
            empty = empty.child(text("Create a canvas, or ask an agent to use Synara Design. Your designs stay here across chats.")
                .font(type_::ui_sm()).color(k.c.text_muted).w(width.min(448.0)).wrap().align(rune::Align::Center));
        }
        content = content.child(empty);
    } else {
        let mut rows = col()
            .key("dc-work-rows")
            .gap(if library.list_view { 0.0 } else { 24.0 });
        for (index, chunk) in works.chunks(count).enumerate() {
            let mut line = row().key(format!("dc-line-{index}")).gap(24.0);
            for work in chunk {
                line = line.child(work_card(work, card_width, library.list_view, k));
            }
            rows = rows.child(line);
        }
        content = content.child(rows);
    }
    if total > PAGE_SIZE {
        content = content.child(row().key("dc-pagination").w_full().center().gap(12.)
            .child(option("Previous", false, k).disabled(offset == 0)
                .on_press_tx(move |s: &mut ShellState, tx| {
                    s.canvas_library.offset = offset.saturating_sub(PAGE_SIZE);
                    tx.scroll_to("dc-library", 0., 0.);
                }))
            .child(text(format!("{}–{end} / {total}",offset+1)).font(type_::ui_sm()).color(k.c.text_muted))
            .child(option("Next", false, k).disabled(end == total)
                .on_press_tx(move |s: &mut ShellState, tx| {
                    s.canvas_library.offset = end;
                    tx.scroll_to("dc-library", 0., 0.);
                })));
    }
    col()
        .key("dc-library")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .items_center()
        .py(pad)
        .scroll(rune::ScrollSpec::default())
        .child(content)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_listing_preserves_the_current_folder_and_renders_nested_preview_layers() {
        let mut state = ShellState::default();
        state.onboarding_step = -1;
        state.tour_step = -1;
        state.surface = "design".into();
        state.canvas.unlocked_local = true;
        let library = &mut state.canvas_library;
        library.visible = true;
        library.section = Section::Files;
        library.enter(Some("sketches".into()));
        library.load(&json!({
            "folders": [{"id": "sketches", "title": "Sketches"}],
            "works": [
                {"id": "other", "title": "Root"},
                {"id": "inside", "title": "Landing", "folderId": "sketches",
                 "preview": {"width": 340, "height": 240, "layers": {
                     "roots": ["row"], "nodes": [
                         {"id": "row", "type": "element", "children": ["heading"]},
                         {"id": "heading", "type": "element", "children": ["title"],
                          "attributes": {"style": "color: #fff; font-size: 24px"}},
                         {"id": "title", "type": "text", "text": "A new page"}
                     ]
                 }}}
            ]
        }));
        let mut rt = rune::Runtime::new(state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("dc-trail-sketches").is_some());
        assert!(rt.presented("dc-work-other").is_none());
        assert!(rt.presented("dl-txt-title").is_some());
        rt.state.canvas_library.load(&json!({"folders": [], "works": []}));
        assert!(rt.state.canvas_library.folder_id.is_none());
    }
}
