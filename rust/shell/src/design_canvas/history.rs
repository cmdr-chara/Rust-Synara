use super::*;
use serde_json::json;

const LIMIT: usize = 200;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_tracks_confirmed_edits_and_ignores_refreshes() {
        let mut cs = CanvasEditorState::default();
        let mut doc = json!({"work":{"id":"work","pages":[{"id":"page","frames":[]}]}});
        cs.load_document(&doc);
        doc["work"]["pages"][0]["frames"] = json!([{"id":"a","style":"background:#ffffff"}]);
        cs.load_edit(&doc, &["a"]);
        cs.load_document(&doc);
        assert!(cs.can_replay(false));
        cs.replay(false);
        assert!(!cs.can_replay(false));
        cs.restore_failed();
        assert!(cs.can_replay(false));
        cs.replay(false);
        let mut empty = doc.clone();
        empty["work"]["pages"][0]["frames"] = json!([]);
        cs.restored(&empty);
        assert!(cs.can_replay(true));
        assert!(!cs.can_replay(false));
        cs.replay(true);
        cs.restored(&doc);
        assert!(cs.selection.contains("a", None));
        doc["work"]["pages"][0]["frames"][0]["title"] = json!("External edit");
        cs.load_document(&doc);
        assert!(!cs.can_replay(false));
    }

    #[test]
    fn group_replay_preserves_frame_order_and_invalidates_on_external_edit() {
        let mut cs = CanvasEditorState::default();
        let original = json!({"work":{"id":"work","pages":[{"id":"page","frames":[
            {"id":"a","x":0.0,"y":1.0},{"id":"b","x":15.0,"y":2.0},{"id":"c","x":40.0,"y":3.0}
        ]}]}});
        let mut moved = original.clone();
        moved["work"]["pages"][0]["frames"][0]["x"] = json!(10.0);
        moved["work"]["pages"][0]["frames"][2]["x"] = json!(50.0);
        cs.load_document(&original);
        cs.load_edit(&moved, &["a", "c"]);
        let step = &cs.history.pages["page"].past[0];
        let payload = step.restore_payload(&moved["work"]["pages"][0]).unwrap();
        assert_eq!(
            payload["frames"],
            json!([
                original["work"]["pages"][0]["frames"][0],
                original["work"]["pages"][0]["frames"][2]
            ])
        );
        cs.replay(false);
        cs.restored(&original);
        assert!(!cs.can_replay(false));
        assert!(cs.can_replay(true));
        cs.replay(true);
        cs.restored(&moved);
        assert_eq!(cs.pages[0].frames[1].id, "b");
        assert_eq!(cs.selection.items.len(), 2);
        assert!(cs.can_replay(false));
        moved["work"]["pages"][0]["frames"][2]["title"] = json!("External");
        cs.load_document(&moved);
        assert!(!cs.can_replay(false));
    }

    #[test]
    fn batch_undo_restores_sizes_layers_comments_and_noncontiguous_order() {
        let mut cs = CanvasEditorState::default();
        let original = json!({"work":{"id":"work","pages":[{"id":"p","commentThreads":[{"id":"comment","frameId":"c"}],"frames":[
            {"id":"a","width":40},{"id":"b","width":70},{"id":"c","style":"background:red"}
        ]}]}});
        cs.load_document(&original);
        let mut changed = original.clone();
        changed["work"]["pages"][0]["frames"] = json!([{"id":"a","width":85},{"id":"b","width":70},{"id":"c","style":"background:blue"}]);
        cs.load_edit(&changed, &["a", "c"]);
        let step = &cs.history.pages["p"].past[0];
        let patch = step.restore_payload(&changed["work"]["pages"][0]).unwrap();
        assert_eq!(patch["frames"][0]["width"], 40);
        assert_eq!(patch["frames"][1]["style"], "background:red");
        let mut removed = changed.clone();
        removed["work"]["pages"][0]["frames"] = json!([{"id":"b","width":70}]);
        removed["work"]["pages"][0]["commentThreads"] = json!([]);
        cs.load_edit(&removed, &["a", "c"]);
        let patch = cs.history.pages["p"]
            .past
            .last()
            .unwrap()
            .restore_payload(&removed["work"]["pages"][0])
            .unwrap();
        assert_eq!(patch["order"], json!(["a", "b", "c"]));
        assert_eq!(patch["comments"][0]["id"], "comment");
        cs.replay(false);
        cs.restored(&changed);
        let inverse = cs.history.pages["p"]
            .future
            .last()
            .unwrap()
            .restore_payload(&changed["work"]["pages"][0])
            .unwrap();
        assert_eq!(inverse["removeFrameIds"], json!(["a", "c"]));
        assert_eq!(inverse["order"], json!(["b"]));
    }

    #[test]
    fn preview_history_preserves_camera_and_discards_redo_after_new_edit() {
        let mut cs = CanvasEditorState::default();
        let original = cs.pages[0].frames.clone();
        cs.apply_styles("frame-hero", None, json!({"border-radius":"60px"}));
        cs.pages[0].viewport.zoom = 2.0;
        let command = |ch, shift| rune::KeyEvent {
            key: rune::Key::Command(ch),
            mods: rune::Mods {
                cmd: true,
                logo: true,
                shift,
                ..Default::default()
            },
        };
        assert!(cs.canvas_key(&command('z', false), Some('z')));
        assert_eq!(cs.pages[0].frames, original);
        assert_eq!(cs.pages[0].viewport.zoom, 2.0);
        assert!(cs.can_replay(true));
        assert!(cs.canvas_key(&command('z', true), Some('z')));
        assert_ne!(cs.pages[0].frames, original);
        assert!(cs.canvas_key(&command('z', false), Some('z')));
        cs.apply_styles("frame-hero", None, json!({"border-radius":"80px"}));
        assert!(!cs.can_replay(true));
    }
}

// Keep the original RPC representation. The renderer consumes only a subset
// of layer attributes and cannot reconstruct a frame losslessly.
#[derive(Clone)]
struct Entry {
    id: String,
    frame: Option<Value>,
    index: usize,
    comments: Vec<Value>,
}

impl Entry {
    fn snapshot(page: &Value, id: &str) -> Self {
        let frames = entries(&page["frames"]);
        let index = frames
            .iter()
            .position(|f| f["id"] == id)
            .unwrap_or(frames.len());
        Self {
            id: id.into(),
            frame: frames.get(index).cloned(),
            index,
            comments: entries(&page["commentThreads"])
                .iter()
                .filter(|thread| thread["frameId"] == id)
                .cloned()
                .collect(),
        }
    }
}

fn entries(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn frame_order(page: &Value) -> Vec<&str> {
    entries(&page["frames"])
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect()
}

// Retain just the coordinates for translations, even on pages with large trees.
#[derive(Clone)]
enum Step {
    Frame(Entry),
    Move(Vec<(String, f64, f64)>),
    Batch(Vec<Entry>, Option<Vec<String>>),
}

impl Step {
    fn snapshot(page: &Value, ids: &[&str], positions_only: bool, reorder: bool) -> Option<Self> {
        if reorder || (ids.len() > 1 && !positions_only) {
            let order = reorder.then(|| frame_order(page).into_iter().map(str::to_owned).collect());
            return Some(Self::Batch(
                ids.iter().map(|id| Entry::snapshot(page, id)).collect(),
                order,
            ));
        }
        match ids {
            [] => None,
            [id] => Some(Self::Frame(Entry::snapshot(page, id))),
            _ => {
                let mut points = Vec::with_capacity(ids.len());
                for &id in ids {
                    let frame = entries(&page["frames"]).iter().find(|f| f["id"] == id)?;
                    points.push((id.to_owned(), frame["x"].as_f64()?, frame["y"].as_f64()?));
                }
                Some(Self::Move(points))
            }
        }
    }

    fn ids(&self) -> Vec<&str> {
        match self {
            Self::Frame(entry) => vec![entry.id.as_str()],
            Self::Batch(batch, _) => batch.iter().map(|e| e.id.as_str()).collect(),
            Self::Move(points) => points.iter().map(|(id, _, _)| id.as_str()).collect(),
        }
    }

    fn restore_payload(&self, page: &Value) -> Option<Value> {
        let mut payload = json!({"frames": [], "removeFrameIds": []});
        match self {
            Self::Batch(batch, order) => {
                payload["frames"] = json!(batch
                    .iter()
                    .filter_map(|e| e.frame.as_ref())
                    .collect::<Vec<_>>());
                payload["removeFrameIds"] = json!(batch
                    .iter()
                    .filter(|e| e.frame.is_none())
                    .map(|e| &e.id)
                    .collect::<Vec<_>>());
                payload["comments"] =
                    json!(batch.iter().flat_map(|e| &e.comments).collect::<Vec<_>>());
                if let Some(order) = order {
                    payload["order"] = json!(order);
                }
            }
            Self::Frame(entry) => {
                if let Some(frame) = &entry.frame {
                    payload["frames"] = json!([frame]);
                    payload["comments"] = json!(entry.comments);
                    payload["insertAt"] = json!(entry.index);
                } else {
                    payload["removeFrameIds"] = json!([entry.id]);
                }
            }
            Self::Move(points) => {
                let mut frames = Vec::with_capacity(points.len());
                for (id, x, y) in points {
                    let mut frame = entries(&page["frames"])
                        .iter()
                        .find(|f| f["id"] == *id)?
                        .clone();
                    frame["x"] = json!(x);
                    frame["y"] = json!(y);
                    frames.push(frame);
                }
                payload["frames"] = Value::Array(frames);
            }
        }
        Some(payload)
    }
}

#[derive(Clone, Default)]
struct Stack {
    past: Vec<Step>,
    future: Vec<Step>,
}

#[derive(Clone, Default)]
struct Preview {
    current: Vec<DesignFrame>,
    past: Vec<Vec<DesignFrame>>,
    future: Vec<Vec<DesignFrame>>,
}

impl Stack {
    fn steps(&mut self, redo: bool) -> &mut Vec<Step> {
        if redo {
            &mut self.future
        } else {
            &mut self.past
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct History {
    document: Value,
    pages: std::collections::HashMap<String, Stack>,
    preview: std::collections::HashMap<String, Preview>,
    pending: Option<(String, bool)>,
}

impl History {
    pub(super) fn document(&self) -> &Value {
        &self.document
    }

    pub(super) fn updated_at(&self) -> &Value {
        &self.document["updatedAt"]
    }

    // Only commands issued by this editor produce a history step. A refresh
    // from another writer invalidates steps touching the same frame.
    pub(super) fn sync(&mut self, work: &Value, edited: &[&str]) {
        if self.document["id"] != work["id"] {
            *self = Self::default();
        }
        for page in entries(&work["pages"]) {
            let Some(page_id) = page["id"].as_str() else {
                continue;
            };
            let Some(old) = entries(&self.document["pages"])
                .iter()
                .find(|p| p["id"] == page_id)
            else {
                continue;
            };
            if old["frames"] == page["frames"] {
                continue;
            }
            let stack = self.pages.entry(page_id.into()).or_default();
            let before = entries(&old["frames"]);
            let after = entries(&page["frames"]);
            let changed = |id: &str| {
                let matches = |f: &&Value| f["id"] == id;
                before.iter().find(matches) != after.iter().find(matches)
            };
            let order_changed = frame_order(page) != frame_order(old);
            let unchanged = |step: &Step| {
                if order_changed && edited.is_empty() && matches!(step, Step::Batch(_, Some(_))) {
                    return false;
                }
                step.ids()
                    .into_iter()
                    .all(|id| edited.contains(&id) || !changed(id))
            };
            stack.past.retain(unchanged);
            stack.future.retain(unchanged);
            let ids: Vec<_> = edited.iter().copied().filter(|id| changed(id)).collect();
            let positions_only = ids.iter().all(|&id| {
                let Some(a) = before.iter().find(|f| f["id"] == id) else {
                    return false;
                };
                let Some(b) = after.iter().find(|f| f["id"] == id) else {
                    return false;
                };
                a.as_object().is_some_and(|obj| {
                    obj.keys()
                        .all(|key| matches!(key.as_str(), "x" | "y") || a[key] == b[key])
                }) && b.as_object().is_some_and(|obj| {
                    obj.keys()
                        .all(|key| matches!(key.as_str(), "x" | "y") || a[key] == b[key])
                })
            });
            let reorder = order_changed
                && !edited.is_empty()
                && (ids.len() != 1 || before.len() == after.len());
            let Some(prior) = Step::snapshot(old, &ids, positions_only, reorder) else {
                continue;
            };
            stack.future.clear();
            if stack.past.len() >= LIMIT {
                stack.past.remove(0);
            }
            stack.past.push(prior);
        }
        self.document = work.clone();
    }
}

impl CanvasEditorState {
    pub(super) fn record_preview(&mut self) {
        if self.active_work_id != "work-local" {
            return;
        }
        let Some(page) = self.pages.get(self.active_page_idx) else {
            return;
        };
        let state = self.history.preview.entry(page.id.clone()).or_default();
        if state.current != page.frames {
            state.future.clear();
            if state.past.len() >= LIMIT {
                state.past.remove(0);
            }
            state
                .past
                .push(std::mem::replace(&mut state.current, page.frames.clone()));
        }
    }

    pub(super) fn init_preview(&mut self) {
        if let Some(page) = self.pages.get(self.active_page_idx) {
            self.history.preview.insert(
                page.id.clone(),
                Preview {
                    current: page.frames.clone(),
                    ..Default::default()
                },
            );
        }
    }

    pub(super) fn can_replay(&self, redo: bool) -> bool {
        if self.read_only
            || self.edits.busy()
            || self.history.pending.is_some()
            || self.inspector.resize.is_some()
            || self.drag_frame_origin.is_some()
            || self.drawing.is_some()
        {
            return false;
        }
        let Some(page) = self.active_page() else {
            return false;
        };
        if self.active_work_id == "work-local" {
            return self.history.preview.get(&page.id).is_some_and(|p| {
                if redo {
                    !p.future.is_empty()
                } else {
                    !p.past.is_empty()
                }
            });
        }
        self.history.pages.get(&page.id).is_some_and(|stack| {
            if redo {
                !stack.future.is_empty()
            } else {
                !stack.past.is_empty()
            }
        })
    }

    pub(super) fn replay(&mut self, redo: bool) {
        if !self.can_replay(redo) {
            return;
        }
        let page = self.active_page().unwrap().id.clone();
        if self.active_work_id == "work-local" {
            let Some(state) = self.history.preview.get_mut(&page) else {
                return;
            };
            let (from, to) = if redo {
                (&mut state.future, &mut state.past)
            } else {
                (&mut state.past, &mut state.future)
            };
            if let Some(next) = from.pop() {
                to.push(std::mem::replace(&mut state.current, next));
                let frames = &state.current;
                self.selection.sync(frames, false);
                self.pages[self.active_page_idx].frames = frames.clone();
            }
            return;
        }
        let Some(entry) = self
            .history
            .pages
            .get_mut(&page)
            .and_then(|s| s.steps(redo).last())
        else {
            return;
        };
        let Some(mut payload) = entries(&self.history.document["pages"])
            .iter()
            .find(|p| p["id"] == page)
            .and_then(|p| entry.restore_payload(p))
        else {
            return;
        };
        payload["workId"] = json!(self.active_work_id);
        payload["pageId"] = json!(page);
        payload["expectedUpdatedAt"] = self.history.document["updatedAt"].clone();
        self.history.pending = Some((page, redo));
        crate::commands::send(crate::commands::ShellCommand::CanvasRestore(payload));
    }

    pub(crate) fn restore_failed(&mut self) {
        self.edits.failed();
        self.history.pending = None;
    }

    pub(crate) fn restored(&mut self, response: &Value) {
        if self.edits.busy() {
            self.finish_batch(response);
            return;
        }
        let Some((page, redo)) = self.history.pending.take() else {
            return;
        };
        let Some(stack) = self.history.pages.get_mut(&page) else {
            return;
        };
        let Some(old) = entries(&self.history.document["pages"])
            .iter()
            .find(|p| p["id"] == page)
        else {
            return;
        };
        let Some(step) = stack.steps(redo).pop() else {
            return;
        };
        if let Some(inverse) = Step::snapshot(
            old,
            &step.ids(),
            matches!(step, Step::Move(_)),
            matches!(step, Step::Batch(_, Some(_))),
        ) {
            stack.steps(!redo).push(inverse);
        }
        self.history.document = response["work"].clone();
        self.load_document(response);
        if self.active_page().is_some_and(|p| p.id == page) {
            match step {
                Step::Frame(entry)
                    if entry.frame.is_some()
                        && !self
                            .selection
                            .items
                            .iter()
                            .any(|item| item.frame == entry.id) =>
                {
                    self.selection.set(Some(Item::new(&entry.id, None)));
                }
                Step::Batch(batch, _) if self.selection.items.is_empty() => {
                    self.selection.items = batch
                        .into_iter()
                        .filter(|entry| entry.frame.is_some())
                        .map(|entry| Item::new(&entry.id, None))
                        .collect();
                }
                Step::Move(points) => {
                    if !points
                        .iter()
                        .all(|(id, _, _)| self.selection.contains(id, None))
                    {
                        self.selection.set(None);
                        self.selection.items = points
                            .into_iter()
                            .map(|(frame, _, _)| Item { frame, layer: None })
                            .collect();
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn restoring(&self) -> bool {
        self.history.pending.is_some()
    }
}
