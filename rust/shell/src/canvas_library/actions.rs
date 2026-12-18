use super::*;
use serde_json::{json, Value};

#[derive(Clone, Copy)]
enum Panel {
    Actions,
    Folder,
    Project,
}

pub(super) struct Menu {
    id: String,
    point: [f32; 2],
    panel: Panel,
}

impl Library {
    fn open_menu(&mut self, id: &str, point: [f32; 2]) {
        self.menu = Some(Menu {
            id: id.into(),
            point,
            panel: Panel::Actions,
        });
    }

    pub(crate) fn dismiss_actions(&mut self) -> bool {
        self.menu.take().is_some()
    }

    pub(crate) fn update(&mut self, payload: Value) {
        self.menu = None;
        self.updating = true;
        send(ShellCommand::CanvasLibraryUpdate(payload));
    }
}

pub(super) fn context(card: El, id: &str) -> El {
    let id = id.to_owned();
    card.pointer_buttons([rune::PointerButton::Secondary])
        .on_secondary_press(move |s: &mut ShellState, point, _| {
            s.canvas_library.open_menu(&id, [point.x, point.y]);
        })
}

pub(super) fn trigger(id: &str, title: &str, k: &Kit) -> El {
    let id = id.to_owned();
    option("…", false, k)
        .key(format!("dc-actions-{id}"))
        .label(format!("Actions for {title}"))
        .px(4.)
        .size(28., 28.)
        .on_press_tx(move |s: &mut ShellState, tx| {
            let point = tx
                .press_point()
                .map(|p| [p.window_x, p.window_y])
                .unwrap_or([64., 64.]);
            s.canvas_library.open_menu(&id, point);
        })
}

pub fn menu(s: &ShellState, k: &Kit, width: f32, height: f32) -> Option<El> {
    let library = &s.canvas_library;
    let menu = library.menu.as_ref()?;
    let id = &menu.id;
    let (kind, title, folder, project, archived) =
        if let Some(work) = library.works.iter().find(|w| w.id == *id) {
            (
                Resource::Canvas,
                &work.title,
                &work.folder_id,
                work.project_id.as_deref(),
                work.archived,
            )
        } else {
            let f = library.folders.iter().find(|f| f.id == *id)?;
            (Resource::Folder, &f.title, &f.parent, None, f.archived)
        };
    let mut rows = Vec::new();
    let item = |label: &str| {
        option(label, false, k)
            .key(format!("dc-library-action-{label}"))
            .w_full()
            .min_h(32.)
            .disabled(library.updating)
    };
    match menu.panel {
        Panel::Actions => {
            let open_id = id.clone();
            rows.push(item("Open").on_press(move |s: &mut ShellState| {
                s.canvas_library.dismiss_actions();
                match kind {
                    Resource::Canvas => send(ShellCommand::CanvasOpen(open_id.clone())),
                    Resource::Folder => s.canvas_library.enter(Some(open_id.clone())),
                }
            }));
            let active = library.section != Section::Archive;
            if active {
                let name = title.clone();
                let rename_id = id.clone();
                rows.push(item("Rename").on_press_tx(move |s: &mut ShellState, tx| {
                    rename(s, kind, rename_id.clone(), name.clone(), tx);
                }));
            }
            if kind == Resource::Canvas {
                let copy_id = id.clone();
                rows.push(item("Duplicate").on_press(move |s: &mut ShellState| {
                    s.canvas_library.dismiss_actions();
                    s.canvas_library.updating = true;
                    send(ShellCommand::CanvasDuplicate(copy_id.clone()));
                }));
            }
            if active {
                for (name, panel) in [
                    ("Move to", Panel::Folder),
                    ("Associated project", Panel::Project),
                ] {
                    if matches!(panel, Panel::Project) && kind == Resource::Folder {
                        continue;
                    }
                    rows.push(item(name).on_press(move |s: &mut ShellState| {
                        if let Some(menu) = &mut s.canvas_library.menu {
                            menu.panel = panel;
                        }
                    }));
                }
            }
            let label = if active {
                "Archive"
            } else if archived {
                "Restore"
            } else {
                "Restore folder first"
            };
            let archive_id = id.clone();
            rows.push(
                item(label)
                    .label(if active { format!("Archive {title}") } else { label.to_owned() })
                    .disabled(library.updating || (!active && !archived))
                    .on_press(move |s: &mut ShellState| {
                        s.canvas_library
                            .update(json!({"id":archive_id,"archived":active}));
                    }),
            );
        }
        Panel::Folder | Panel::Project => {
            rows.push(item("Back").on_press(|s: &mut ShellState| {
                if let Some(menu) = &mut s.canvas_library.menu {
                    menu.panel = Panel::Actions;
                }
            }));
            let projects = matches!(menu.panel, Panel::Project);
            let (key, current) = if projects {
                ("projectId", project)
            } else {
                ("folderId", folder.as_deref())
            };
            let exclude = (kind == Resource::Folder).then_some(id.as_str());
            for (index, (dest, name, depth)) in dialog::destinations(s, projects, exclude)
                .into_iter()
                .enumerate()
            {
                let patch = json!({"id":id,(key):dest});
                rows.push(
                    option(name, dest == current, k)
                        .key(format!("dc-destination-{index}"))
                        .w_full()
                        .min_h(32.)
                        .pl(12. + depth.min(8) as f32 * 12.)
                        .disabled(library.updating || dest == current)
                        .on_press(move |s: &mut ShellState| s.canvas_library.update(patch.clone())),
                );
            }
        }
    }
    let w = 218_f32.min(width - 16.);
    let h = (rows.len() as f32 * 32. + 10.).min(height - 16.);
    let x = menu.point[0].min(width - w - 8.).max(8.);
    let y = menu.point[1].min(height - h - 8.).max(8.);
    let panel = col()
        .key("dc-library-actions")
        .pin(Some(x), Some(y), None, None)
        .size(w, h)
        .px(4.)
        .py(4.)
        .radius(10.)
        .fill(k.c.layer_01)
        .border(1., k.c.border_base)
        .shadow(6., 18., crate::theme::c("#000000").alpha(0.16))
        .scroll(rune::ScrollSpec::default())
        .children(rows);
    Some(
        el().key("dc-actions-overlay")
            .pin(Some(0.), Some(0.), Some(0.), Some(0.))
            .child(
                el().key("dc-actions-dismiss")
                    .pin(Some(0.), Some(0.), Some(0.), Some(0.))
                    .on_press(|s: &mut ShellState| {
                        s.canvas_library.dismiss_actions();
                    }),
            )
            .child(panel),
    )
}
