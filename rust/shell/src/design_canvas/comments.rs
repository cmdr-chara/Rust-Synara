use super::*;
use crate::commands::{send, ShellCommand};
use serde_json::json;

pub(super) fn parse(thread: &Value) -> Option<CanvasComment> {
    let mut messages = thread["messages"].as_array()?.iter().filter_map(|message| {
        let author = if message["author"]["kind"] == "agent" {
            "Agent"
        } else {
            "You"
        };
        Some((author.to_owned(), message["text"].as_str()?.to_owned()))
    });
    let (author, text) = messages.next()?;
    Some(CanvasComment {
        id: thread["id"].as_str()?.into(),
        frame_id: thread["frameId"].as_str()?.into(),
        layer_id: thread["layerId"].as_str().map(str::to_owned),
        author,
        text,
        replies: messages.collect(),
        resolved: thread["status"] == "resolved",
        x: thread["x"].as_f64().unwrap_or_default(),
        y: thread["y"].as_f64().unwrap_or_default(),
    })
}

#[derive(Clone, Default)]
pub(super) struct Composer {
    pub(super) hidden: bool,
    draft: Option<Value>,
    input: rune::TextEdit,
    saving: bool,
}

impl Composer {
    pub(super) fn cancel(&mut self) -> bool {
        if self.saving {
            return false;
        }
        self.input = Default::default();
        self.draft.take().is_some()
    }
}

impl CanvasEditorState {
    pub(super) fn start_comment(&mut self, x: f64, y: f64, tx: &mut rune::Tx) {
        if self.read_only || self.comment.saving {
            return;
        }
        let Some(anchor) = self.comment_anchor(x, y) else {
            self.status_msg = "Comments attach to a frame.".into();
            return;
        };
        self.comment.draft = Some(anchor);
        self.left_tab = "comments".into();
        self.ui_hidden = false;
        self.set_tool("select");
        tx.focus_when_shown("dc-comment-input", true);
    }

    fn comment_anchor(&self, x: f64, y: f64) -> Option<Value> {
        let page = self.active_page()?;
        let window_x = self.stage_origin[0] + x as f32;
        let window_y = self.stage_origin[1] + y as f32;
        let vp = &page.viewport;
        let x = (x - vp.x) / vp.zoom;
        let y = (y - vp.y) / vp.zoom;
        let frame = page.frames.iter().rev().find(|f| {
            !f.hidden && (f.x..=f.x + f.width).contains(&x) && (f.y..=f.y + f.height).contains(&y)
        })?;
        let layer = self.layer_at(frame, window_x, window_y);
        let [left, top, ..] = self.world_rect(&Item::new(&frame.id, layer.as_deref()))?;
        Some(
            json!({"type":"create","threadId":uuid::Uuid::new_v4().to_string(),
            "messageId":uuid::Uuid::new_v4().to_string(),"frameId":frame.id,"layerId":layer,
            "x":x-left,"y":y-top}),
        )
    }

    fn reply(&mut self, id: &str, tx: &mut rune::Tx) {
        if self.comment.saving {
            return;
        }
        self.left_tab = "comments".into();
        self.ui_hidden = false;
        if self.read_only {
            return;
        }
        self.comment.draft = Some(
            json!({"type":"reply","threadId":id,"messageId":uuid::Uuid::new_v4().to_string()}),
        );
        tx.focus_when_shown("dc-comment-input", true);
    }

    fn submit_comment(&mut self) {
        let Some(mut op) = self.comment.draft.clone() else {
            return;
        };
        let body = self.comment.input.text.trim();
        if body.is_empty() || body.encode_utf16().count() > 4000 {
            return;
        }
        op["text"] = json!(body);
        self.change_comment(op);
    }

    fn change_comment(&mut self, op: Value) {
        if self.read_only || self.comment.saving {
            return;
        }
        let Some(page) = self.active_page() else {
            return;
        };
        if self.can_persist() {
            let request = json!({"workId":self.active_work_id,"pageId":page.id,"operation":op});
            self.comment.saving = true;
            send(ShellCommand::CanvasComment(request));
            return;
        }
        let comments = &mut self.pages[self.active_page_idx].comments;
        let id = op["threadId"].as_str().unwrap_or_default();
        let body = op["text"].as_str().unwrap_or_default().to_owned();
        if op["type"] == "create" {
            comments.push(CanvasComment {
                id: id.into(),
                frame_id: op["frameId"].as_str().unwrap_or_default().into(),
                layer_id: op["layerId"].as_str().map(str::to_owned),
                author: "You".into(),
                text: body,
                replies: vec![],
                resolved: false,
                x: op["x"].as_f64().unwrap_or_default(),
                y: op["y"].as_f64().unwrap_or_default(),
            });
        } else if op["type"] == "delete" {
            comments.retain(|c| c.id != id);
        } else if let Some(thread) = comments.iter_mut().find(|c| c.id == id) {
            if op["type"] == "reply" {
                thread.replies.push(("You".into(), body));
            } else if op["type"] == "set_status" {
                thread.resolved = op["status"] == "resolved";
            }
        }
        self.comment_result(true);
    }

    pub(crate) fn comment_result(&mut self, success: bool) {
        self.comment.saving = false;
        if success {
            self.comment.cancel();
        }
    }
}

pub(super) fn panel(cs: &CanvasEditorState, page: &CanvasPage, mut body: El, k: &Kit) -> El {
    body = body.min_h(0.).scroll(rune::ScrollSpec::default());
    if let Some(draft) = &cs.comment.draft {
        let label = if draft["type"] == "reply" {
            "Reply"
        } else {
            "Add comment"
        };
        body = body
            .child(
                rune::text_input(&cs.comment.input, type_::body())
                    .key("dc-comment-input")
                    .label(label)
                    .placeholder(label, k.c.text_faint)
                    .w_full()
                    .h(32.)
                    .px(8.)
                    .disabled(cs.comment.saving)
                    .fill(k.c.layer_02)
                    .color(k.c.text_base)
                    .on_edit(|s: &mut ShellState| &mut s.canvas.comment.input)
                    .on_input_key(|s: &mut ShellState, ev, tx| {
                        if ev.key == rune::Key::Escape && s.canvas.comment.cancel() {
                            tx.blur();
                            return true;
                        }
                        false
                    })
                    .on_submit(|s: &mut ShellState, _| s.canvas.submit_comment()),
            )
            .child(
                row()
                    .w_full()
                    .gap(6.)
                    .child(
                        chrome::button("Post", k)
                            .disabled(
                                cs.comment.saving
                                    || cs.comment.input.text.trim().is_empty()
                                    || cs.comment.input.text.trim().encode_utf16().count() > 4000,
                            )
                            .child(text("Post").font(type_::body()).color(k.c.text_base))
                            .on_press(|s: &mut ShellState| s.canvas.submit_comment()),
                    )
                    .child(
                        chrome::button("Cancel", k)
                            .disabled(cs.comment.saving)
                            .child(text("Cancel").font(type_::body()).color(k.c.text_muted))
                            .on_press(|s: &mut ShellState| {
                                s.canvas.comment.cancel();
                            }),
                    ),
            );
    } else if page.comments.is_empty() {
        body = body.child(
            text("No comments on this page")
                .font(type_::ui_sm())
                .color(k.c.text_faint),
        );
    }
    for thread in &page.comments {
        let mut card = col()
            .key(format!("dc-cmt-{}", thread.id))
            .w_full()
            .px(8.)
            .py(7.)
            .gap(3.)
            .radius(8.)
            .fill(k.c.layer_01)
            .border(1., k.c.border_base);
        for (author, message) in std::iter::once((&thread.author, &thread.text))
            .chain(thread.replies.iter().map(|(a, t)| (a, t)))
        {
            card = card
                .child(
                    text(author.clone())
                        .font(type_::ui_sm())
                        .color(k.c.text_muted),
                )
                .child(
                    text(message.clone())
                        .w_full()
                        .wrap()
                        .font(type_::body())
                        .color(k.c.text_base),
                );
        }
        let mut buttons = row().w_full().gap(2.);
        for label in [
            "Reply",
            if thread.resolved { "Reopen" } else { "Resolve" },
            "Delete",
        ] {
            let id = thread.id.clone();
            buttons=buttons.child(chrome::button(label,k).key(format!("dc-{label}-{id}")).px(4.)
                .disabled(cs.read_only||cs.comment.draft.is_some()||cs.comment.saving)
                .child(text(label).font(type_::ui_sm()).color(k.c.text_muted))
                .on_press_tx(move|s:&mut ShellState,tx|match label{
                    "Reply"=>s.canvas.reply(&id,tx),
                    "Delete"=>s.canvas.change_comment(json!({"threadId":id,"type":"delete"})),
                    _=>s.canvas.change_comment(json!({"threadId":id,"type":"set_status","status":if label=="Resolve"{"resolved"}else{"open"}})),
                }));
        }
        body = body.child(card.child(buttons));
    }
    body
}

pub(super) fn pins(cs: &CanvasEditorState, page: &CanvasPage, mut stage: El, k: &Kit) -> El {
    if cs.comment.hidden {
        return stage;
    }
    let vp = &page.viewport;
    for thread in page.comments.iter().filter(|t| !t.resolved) {
        let item = Item::new(&thread.frame_id, thread.layer_id.as_deref());
        let Some([x, y, w, h]) = cs.world_rect(&item) else {
            continue;
        };
        let inset = |p: f64, size: f64| {
            if size <= 4. {
                size / 2.
            } else {
                p.clamp(2., size - 2.)
            }
        };
        let sx = (vp.x + (x + inset(thread.x, w)) * vp.zoom) as f32;
        let sy = (vp.y + (y + inset(thread.y, h)) * vp.zoom) as f32;
        let id = thread.id.clone();
        stage = stage.child(
            el().key(format!("dc-pin-{id}"))
                .role("button")
                .label(thread.text.clone())
                .focusable(true)
                .press_on_return()
                .absolute(sx, sy)
                .size(24., 24.)
                .radius(12.)
                .center()
                .fill(crate::theme::c("#3478ff"))
                .border(1., k.c.layer_01)
                .child(rune::icon(&icons::COMMENT, 15.).color(crate::theme::c("#ffffff")))
                .on_press_tx(move |s: &mut ShellState, tx| s.canvas.reply(&id, tx)),
        );
    }
    stage
}

#[test]
fn comments_follow_the_deepest_visible_layer_at_double_zoom() {
    let mut cs = CanvasEditorState::default();
    cs.stage_origin = [100., 60.];
    let page = &mut cs.pages[0];
    page.viewport = DesignViewport {
        x: 10.,
        y: 20.,
        zoom: 2.,
    };
    page.frames[0].x = 0.;
    page.frames[0].y = 0.;
    cs.selection.bounds.insert(
        "frame-hero".into(),
        [
            ("l-cta-row".into(), [120., 90., 240., 50.]),
            ("l-btn-sec".into(), [150., 100., 80., 35.]),
        ]
        .into(),
    );
    let mut op = cs.comment_anchor(60., 48.).unwrap();
    assert_eq!(op["layerId"], "l-btn-sec");
    assert_eq!(op["x"], 5.);
    assert_eq!(op["y"], 4.);
    op["text"] = json!("First");
    cs.change_comment(op.clone());
    let id = &op["threadId"];
    cs.change_comment(json!({"type":"reply","threadId":id,"text":"Second"}));
    let thread = cs.pages[0].comments.last().unwrap();
    assert_eq!(thread.layer_id.as_deref(), Some("l-btn-sec"));
    assert_eq!(thread.replies.len(), 1);
    cs.change_comment(json!({"type":"set_status","threadId":id,"status":"resolved"}));
    assert!(cs.pages[0].comments.last().unwrap().resolved);
    cs.change_comment(json!({"type":"delete","threadId":id}));
    assert!(cs.pages[0].comments.iter().all(|c| c.id != *id));
}

#[test]
fn comments_load_from_rpc_and_keep_anchor_and_replies() {
    let work = json!({"work":{"pages":[{"commentThreads":[{"id":"a","frameId":"f","layerId":"l","x":8,"y":42,"status":"resolved",
        "messages":[{"author":{"kind":"agent"},"text":"Done"},{"author":{"kind":"user"},"text":"Thanks"}]}]}]}});
    let (_, pages) = parse_canvas_work(&work).unwrap();
    let comment = &pages[0].comments[0];
    assert_eq!((comment.x, comment.y), (8., 42.));
    assert_eq!(comment.layer_id.as_deref(), Some("l"));
    assert_eq!(comment.author, "Agent");
    assert_eq!(comment.replies[0].1, "Thanks");
    assert!(comment.resolved);
}
