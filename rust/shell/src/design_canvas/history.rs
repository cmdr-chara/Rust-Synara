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
        cs.load_edit(&doc, Some("a"));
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
        assert_eq!(cs.selected_frame_id.as_deref(), Some("a"));
        doc["work"]["pages"][0]["frames"][0]["title"] = json!("External edit");
        cs.load_document(&doc);
        assert!(!cs.can_replay(false));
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
        assert!(cs.handle_key(&command('z', false)));
        assert_eq!(cs.pages[0].frames, original);
        assert_eq!(cs.pages[0].viewport.zoom, 2.0);
        assert!(cs.can_replay(true));
        assert!(cs.handle_key(&command('z', true)));
        assert_ne!(cs.pages[0].frames, original);
        assert!(cs.handle_key(&command('z', false)));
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

#[derive(Clone, Default)]
struct Stack {
    past: Vec<Entry>,
    future: Vec<Entry>,
}

#[derive(Clone, Default)]
struct Preview {
    current: Vec<DesignFrame>,
    past: Vec<Vec<DesignFrame>>,
    future: Vec<Vec<DesignFrame>>,
}

impl Stack {
    fn steps(&mut self, redo: bool) -> &mut Vec<Entry> {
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
    // Only commands issued by this editor produce a history step. A refresh
    // from another writer invalidates steps touching the same frame.
    pub(super) fn sync(&mut self, work: &Value, edited: Option<&str>) {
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
            let unchanged = |entry: &Entry| {
                let matches = |f: &&Value| f["id"] == entry.id;
                Some(entry.id.as_str()) == edited
                    || before.iter().find(matches) == after.iter().find(matches)
            };
            stack.past.retain(unchanged);
            stack.future.retain(unchanged);
            let Some(id) = edited else { continue };
            let prior = Entry::snapshot(old, id);
            if prior.frame.as_ref() == after.iter().find(|f| f["id"] == id) {
                continue;
            }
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
                if !frames
                    .iter()
                    .any(|frame| Some(&frame.id) == self.selected_frame_id.as_ref())
                {
                    self.selected_frame_id = frames.last().map(|f| f.id.clone());
                }
                self.selected_layer_id = None;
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
        let mut payload = json!({
            "workId": self.active_work_id, "pageId": page,
            "expectedUpdatedAt": self.history.document["updatedAt"],
            "frames": [], "removeFrameIds": []
        });
        if let Some(frame) = &entry.frame {
            payload["frames"] = json!([frame]);
            payload["comments"] = json!(entry.comments);
            payload["insertAt"] = json!(entry.index);
        } else {
            payload["removeFrameIds"] = json!([entry.id]);
        }
        self.history.pending = Some((page, redo));
        crate::commands::send(crate::commands::ShellCommand::CanvasRestore(payload));
    }

    pub(crate) fn restore_failed(&mut self) {
        self.history.pending = None;
    }

    pub(crate) fn restored(&mut self, response: &Value) {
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
        let Some(entry) = stack.steps(redo).pop() else {
            return;
        };
        stack.steps(!redo).push(Entry::snapshot(old, &entry.id));
        self.history.document = response["work"].clone();
        self.load_document(response);
        if self.active_page().is_some_and(|p| p.id == page) && entry.frame.is_some() {
            if self.selected_frame_id.as_ref() != Some(&entry.id) {
                self.selected_layer_id = None;
            }
            self.selected_frame_id = Some(entry.id);
        }
    }
}
