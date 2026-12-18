use super::{Library, Resource};
use crate::{col, el, row, text, type_, El, Kit, ShellState};
use rune_theme_opencode::icons;

#[derive(Default)]
pub(super) struct Draft {
    pub folder: Option<String>,
    pub project: Option<String>,
    menu: Option<Field>,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Folder,
    Project,
}

impl Library {
    pub fn close_menu(&mut self) -> bool {
        self.draft.menu.take().is_some()
    }
}

impl Field {
    fn label(self) -> &'static str {
        match self {
            Self::Folder => "Folder",
            Self::Project => "Associated project",
        }
    }

    fn value(self, draft: &Draft) -> Option<&str> {
        match self {
            Self::Folder => draft.folder.as_deref(),
            Self::Project => draft.project.as_deref(),
        }
    }

    fn default_name(self) -> &'static str {
        match self {
            Self::Folder => "Files",
            Self::Project => "No project",
        }
    }

    fn control(self, s: &ShellState, k: &Kit) -> El {
        let library = &s.canvas_library;
        let draft = &library.draft;
        let selected = self.value(draft).and_then(|id| match self {
            Self::Folder => library
                .folders
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.title.as_str()),
            Self::Project => s
                .projects
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.name.as_str()),
        });
        let label = self.label();
        col()
            .key(format!("dc-field-{label}"))
            .w_full()
            .gap(4.0)
            .child(text(label).font(type_::body()).color(k.c.text_muted))
            .child(
                row()
                    .key(format!("dc-select-{label}"))
                    .role("button")
                    .label(label)
                    .focusable(true)
                    .press_on_return()
                    .disabled(library.creating)
                    .w_full()
                    .h(32.0)
                    .items_center()
                    .px(11.0)
                    .gap(6.0)
                    .radius(8.0)
                    .border(1.0, k.c.border_base)
                    .hover_fill(k.c.layer_02)
                    .child(
                        text(selected.unwrap_or(self.default_name()).to_owned())
                            .font(type_::body())
                            .color(k.c.text_muted)
                            .truncate()
                            .grow(1.0),
                    )
                    .child(rune::icon(&icons::CHEVRON_DOWN, 12.0).color(k.c.text_faint))
                    .on_press(move |s: &mut ShellState| {
                        s.canvas_library.draft.menu = Some(self);
                    }),
            )
    }
}

pub fn fields(s: &ShellState, k: &Kit) -> El {
    col()
        .key("dc-creation-fields")
        .w_full()
        .pt(8.0)
        .pb(8.0)
        .gap(20.0)
        .child(Field::Folder.control(s, k))
        .children(
            (s.canvas_library.naming == Some(Resource::Canvas))
                .then(|| Field::Project.control(s, k)),
        )
}

pub(super) fn destinations<'a>(s: &'a ShellState, project: bool, exclude: Option<&str>) -> Vec<(Option<&'a str>, &'a str, usize)> {
    let library = &s.canvas_library;
    let field = if project { Field::Project } else { Field::Folder };
    let mut options = vec![(None, field.default_name(), 0)];
    match field {
        Field::Folder => {
            // Walk the tree in display order, including nested folders only once.
            let mut pending: Vec<(Option<&super::Folder>, usize)> = vec![(None, 0)];
            while let Some((parent, depth)) = pending.pop() {
                if let Some(folder) = parent {
                    options.push((Some(folder.id.as_str()), folder.title.as_str(), depth - 1));
                }
                let id = parent.map(|f: &super::Folder| &f.id);
                pending.extend(
                    library
                        .folders
                        .iter()
                        .rev()
                        .filter(|f| f.parent.as_ref() == id && Some(f.id.as_str()) != exclude)
                        .map(|f| (Some(f), depth + 1)),
                );
            }
        }
        Field::Project => options.extend(
            s.projects
                .iter()
                .filter(|p| p.kind != "chat")
                .map(|p| (Some(p.id.as_str()), p.name.as_str(), 0)),
        ),
    }
    options
}

pub fn popup(s: &ShellState, k: &Kit) -> Option<El> {
    let library = &s.canvas_library;
    let field = library.draft.menu?;
    let options = destinations(s, field == Field::Project, None);
    let mut list = col()
        .key("dc-picker-options")
        .pin(
            Some(16.0),
            Some(if field == Field::Folder { 174.0 } else { 248.0 }),
            Some(16.0),
            None,
        )
        .h((options.len() as f32 * 32.0 + 10.0).min(160.0))
        .scroll(rune::ScrollSpec::default())
        .px(4.0)
        .py(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(6.0, 18.0, crate::theme::c("#000000").alpha(0.16));
    for (index, (id, name, depth)) in options.into_iter().enumerate() {
        let selected = field.value(&library.draft) == id;
        let value = id.map(str::to_owned);
        list = list.child(
            row()
                .key(format!("dc-choice-{index}"))
                .role("button")
                .label(name.to_owned())
                .focusable(true)
                .press_on_return()
                .w_full()
                .h(32.0)
                .min_h(32.0)
                .pl(8.0 + depth.min(8) as f32 * 14.0)
                .pr(8.0)
                .gap(8.0)
                .items_center()
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .children((field == Field::Folder).then(|| {
                    rune::icon(
                        if id.is_some() {
                            &icons::FOLDER
                        } else {
                            &crate::central_icons::CI_COLOR_PALETTE
                        },
                        14.0,
                    )
                    .color(k.c.text_muted)
                }))
                .child(
                    text(name.to_owned())
                        .font(type_::body())
                        .color(k.c.text_base)
                        .truncate()
                        .grow(1.0),
                )
                .children(selected.then(|| rune::icon(&icons::CHECK, 14.0).color(k.c.text_base)))
                .on_press_tx(move |s: &mut ShellState, tx| {
                    let draft = &mut s.canvas_library.draft;
                    match field {
                        Field::Folder => draft.folder = value.clone(),
                        Field::Project => draft.project = value.clone(),
                    }
                    draft.menu = None;
                    s.space_creator_error.clear();
                    tx.focus(&format!("dc-select-{}", field.label()), false);
                }),
        );
    }
    Some(
        el().key("dc-picker-overlay")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .child(
                el().key("dc-picker-dismiss")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .on_press(|s: &mut ShellState| {
                        s.canvas_library.close_menu();
                    }),
            )
            .child(list),
    )
}
