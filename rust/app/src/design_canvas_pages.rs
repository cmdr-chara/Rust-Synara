use super::*;
use crate::design_canvas::DesignWork;

fn title(op: &Value) -> Result<String, WsErr> {
    let value = op["title"].as_str().unwrap_or("Page").trim();
    if value.is_empty() || value.encode_utf16().count() > 120 {
        return Err(err("Page title out of bounds."));
    }
    Ok(value.into())
}

// Dividers are stored relative to the following page. Flatten them while
// editing so moving a page leaves the separator at its original position.
fn order(work: &DesignWork) -> Vec<String> {
    let mut ids = Vec::new();
    for page in &work.pages {
        for d in &work.page_dividers {
            if d["beforePageId"] == page.id {
                if let Some(id) = d["id"].as_str() {
                    ids.push(id.to_owned());
                }
            }
        }
        ids.push(page.id.clone());
    }
    for d in &work.page_dividers {
        if let Some(id) = d["id"].as_str().filter(|id| !ids.iter().any(|s| s == id)) {
            ids.push(id.to_owned());
        }
    }
    ids
}

fn save_order(work: &mut DesignWork, ids: &[String]) {
    let mut next = None;
    let mut dividers = Vec::new();
    for id in ids.iter().rev() {
        if work.pages.iter().any(|p| p.id == *id) {
            next = Some(id);
        } else {
            dividers.push(json!({"id":id,"beforePageId":next}));
        }
    }
    dividers.reverse();
    work.page_dividers = dividers;
    work.pages
        .sort_by_key(|p| ids.iter().position(|s| s == &p.id));
}

pub(super) fn apply(work: &mut DesignWork, op: &Value) -> Result<(), WsErr> {
    let kind = op["type"].as_str().unwrap_or_default();
    let mut ids = order(work);
    let id = if kind == "add" {
        format!("page-{}", uuid_v4())
    } else {
        op.get("id")
            .or_else(|| op.get("pageId"))
            .and_then(Value::as_str)
            .filter(|id| design_canvas::valid_id(id))
            .ok_or_else(|| err("Invalid page ID."))?
            .to_owned()
    };
    let index = ids.iter().position(|s| s == &id);
    if matches!(kind, "add" | "create" | "add_divider") {
        if index.is_some() {
            return Err(err("Duplicate page ID."));
        }
    } else if index.is_none() {
        return Err(err("Unknown page or divider."));
    }
    match kind {
        "add" | "create" => {
            if work.pages.len() >= 32 {
                return Err(err("A canvas holds at most 32 pages."));
            }
            ids.push(id.clone());
            work.pages.push(DesignPage {
                id,
                title: title(op)?,
                camera: design_canvas::DesignViewport {
                    x: 0.,
                    y: 0.,
                    zoom: 1.,
                },
                frames: vec![],
                comment_threads: vec![],
                icon: None,
                color: None,
                export_settings: None,
            });
        }
        "rename" | "set_color" | "set_icon" => {
            let page = work
                .pages
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| err("Unknown page."))?;
            match kind {
                "rename" => page.title = title(op)?,
                "set_icon" => {
                    page.icon = match &op["icon"] {
                        Value::Null => None,
                        Value::String(s)
                            if matches!(
                                s.as_str(),
                                "pen"
                                    | "bezier"
                                    | "image"
                                    | "table"
                                    | "slides"
                                    | "plan"
                                    | "swatch"
                                    | "bar-chart"
                                    | "line-chart"
                                    | "pie-chart"
                                    | "phone"
                                    | "dashboard"
                                    | "components"
                                    | "sparkle"
                                    | "archive"
                            ) =>
                        {
                            Some(s.clone())
                        }
                        _ => return Err(err("Invalid page icon.")),
                    }
                }
                _ => {
                    page.color = match &op["color"] {
                        Value::Null => None,
                        Value::String(s)
                            if s.starts_with('#')
                                && matches!(s.len(), 7 | 9)
                                && s[1..]
                                    .bytes()
                                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) =>
                        {
                            Some(s.clone())
                        }
                        _ => return Err(err("Invalid page color.")),
                    }
                }
            }
            return Ok(());
        }
        "delete" => {
            if work.pages.len() <= 1 {
                return Err(err("cannot delete the last page"));
            }
            let at = work
                .pages
                .iter()
                .position(|p| p.id == id)
                .ok_or_else(|| err("Unknown page."))?;
            work.pages.remove(at);
            ids.retain(|s| s != &id);
            let neighbour = &work.pages[at.min(work.pages.len() - 1)].id;
            for chat in &mut work.chats {
                if chat["pageId"] == id {
                    chat["pageId"] = json!(neighbour);
                }
            }
            if work.cover_frame_id.as_ref().is_some_and(|cover| {
                !work
                    .pages
                    .iter()
                    .any(|p| p.frames.iter().any(|f| &f.id == cover))
            }) {
                work.cover_frame_id = None;
            }
        }
        "delete_divider" => {
            if !work.page_dividers.iter().any(|d| d["id"] == id) {
                return Err(err("Unknown divider."));
            }
            ids.retain(|s| s != &id);
        }
        "add_divider" | "move" => {
            if kind == "add_divider" && work.page_dividers.len() >= 32 {
                return Err(err("Divider limit reached."));
            }
            if op["beforeId"] == id {
                return Ok(());
            }
            ids.retain(|s| s != &id);
            let at = if op["beforeId"].is_null() {
                ids.len()
            } else {
                ids.iter()
                    .position(|s| op["beforeId"] == *s)
                    .ok_or_else(|| err("Unknown destination."))?
            };
            ids.insert(at, id);
        }
        _ => return Err(err(format!("unknown page op {kind}"))),
    }
    save_order(work, &ids);
    Ok(())
}
