//! `canvas.*` WS RPC surface, port of upstream #2345's `wsCanvasRpc.ts`
//! core document methods. The upstream surface is Pro-gated: here the same
//! gate applies through `SYNARA_DESIGN_CANVAS` (dev opt-in) or the Pro
//! billing flag once that lands — until then the dev flag is the only way
//! in, matching upstream's development override semantics.
//!
//! Implemented in this slice: create/list/get/update/duplicate/delete,
//! putFrame, editLayers, changePages, getAsset. Deferred upstream methods
//! (fonts, renders, image import, chat binding, turn history) refuse with a
//! stable `not implemented` error instead of pretending.

use serde_json::{Value, json};

use crate::acp_runner::err;
use crate::design_canvas::{
    self, DesignCommentMessage, DesignFrame, DesignLayerTree, DesignPage, delete_work, empty_work,
    list_works, load_work, save_work, save_work_with_detail, validate_frame, work_summary,
};
use crate::design_canvas_edit::apply_layer_edits;
use crate::orchestration_engine::uuid_v4;
use crate::todo::WsErr;

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "canvas.create"
            | "canvas.renderFrame"
            | "canvas.list"
            | "canvas.get"
            | "canvas.update"
            | "canvas.duplicate"
            | "canvas.delete"
            | "canvas.putFrame"
            | "canvas.editLayers"
            | "canvas.changePages"
            | "canvas.layout"
            | "canvas.changeComments"
            | "canvas.restoreFrames"
            | "canvas.importImage"
            | "canvas.createFolder"
            | "canvas.fontCatalog"
            | "canvas.addFont"
            | "canvas.copyAssets"
            | "canvas.bindChat"
            | "canvas.setChatSelection"
            | "canvas.turnActivity"
            | "canvas.restoreTurn"
            | "canvas.getAsset"
            | "canvas.putAsset"
    ) || (tag.starts_with("canvas.") && is_deferred(tag))
}

fn is_deferred(tag: &str) -> bool {
    matches!(tag, "canvas.subscribe")
}

fn gate() -> Result<(), WsErr> {
    // Upstream: Synara Alto requires Pro; SYNARA_DESIGN_CANVAS=1 is the
    // development override. Billing does not exist in this port yet, so the
    // dev flag is the admission path and the refusal is the same stable
    // PRO_REQUIRED shape upstream clients match on.
    if std::env::var("SYNARA_DESIGN_CANVAS").ok().as_deref() == Some("1") {
        Ok(())
    } else {
        Err(err("PRO_REQUIRED: Synara Alto requires Synara Pro"))
    }
}

pub(crate) fn png_dimensions_pub(bytes: &[u8]) -> Option<(u32, u32)> {
    png_dimensions(bytes)
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((w, h))
}

fn gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 {
        return None;
    }
    let sig = std::str::from_utf8(&bytes[0..6]).ok()?;
    if sig != "GIF87a" && sig != "GIF89a" {
        return None;
    }
    let w = u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32;
    let h = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32;
    Some((w, h))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 9 < bytes.len() {
        if bytes[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = bytes[pos + 1];
        // stand-alone markers
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        if pos + 4 > bytes.len() {
            return None;
        }
        let len = u16::from_be_bytes(bytes[pos + 2..pos + 4].try_into().ok()?) as usize;
        if len < 2 {
            return None;
        }
        // SOF markers (excluding DHT/DAC/RST which share the range edges)
        if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
            if pos + 9 >= bytes.len() {
                return None;
            }
            let h = u16::from_be_bytes(bytes[pos + 5..pos + 7].try_into().ok()?) as u32;
            let w = u16::from_be_bytes(bytes[pos + 7..pos + 9].try_into().ok()?) as u32;
            return Some((w, h));
        }
        pos += 2 + len;
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let fourcc = &bytes[12..16];
    if fourcc == b"VP8X" {
        let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
        let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
        return Some((w, h));
    }
    if fourcc == b"VP8 " && bytes.len() >= 30 {
        // lossy: dimensions in the frame header at 26..30 (14 bits each)
        let w = (u16::from_le_bytes(bytes[26..28].try_into().ok()?) & 0x3FFF) as u32;
        let h = (u16::from_le_bytes(bytes[28..30].try_into().ok()?) & 0x3FFF) as u32;
        return Some((w, h));
    }
    if fourcc == b"VP8L" && bytes.len() >= 25 {
        let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
        let w = (bits & 0x3FFF) + 1;
        let h = ((bits >> 14) & 0x3FFF) + 1;
        return Some((w, h));
    }
    None
}

/// Restore only the turn's reordered or missing frames, retaining later frames and their order.
fn restore_turn_frame_order(
    frames: Vec<Value>,
    saved_order: &[String],
    reordered_ids: &std::collections::HashSet<String>,
    returned: &std::collections::HashSet<String>,
) -> Vec<Value> {
    let by_id: std::collections::HashMap<String, Value> = frames
        .iter()
        .filter_map(|frame| {
            frame
                .get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), frame.clone()))
        })
        .collect();
    let original: std::collections::HashSet<&str> =
        saved_order.iter().map(String::as_str).collect();
    let mut targets: Vec<Value> = Vec::new();
    for id in saved_order {
        if let Some(frame) = by_id.get(id) {
            if reordered_ids.contains(id) && !returned.contains(id) {
                targets.push(frame.clone());
            }
        }
    }
    let mut slot = 0usize;
    let mut ordered: Vec<Value> = Vec::new();
    for frame in frames {
        let id = frame
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if original.contains(id.as_str()) && returned.contains(&id) {
            continue;
        }
        if original.contains(id.as_str()) && reordered_ids.contains(&id) {
            if let Some(target) = targets.get(slot) {
                ordered.push(target.clone());
                slot += 1;
                continue;
            }
        }
        ordered.push(frame);
    }
    for (index, id) in saved_order.iter().enumerate() {
        if !returned.contains(id) {
            continue;
        }
        let Some(frame) = by_id.get(id) else {
            continue;
        };
        let has_frame = |wanted: &str| {
            ordered
                .iter()
                .any(|item| item.get("id").and_then(Value::as_str) == Some(wanted))
        };
        let following = saved_order[index + 1..]
            .iter()
            .find(|candidate| has_frame(candidate));
        let previous = saved_order[..index]
            .iter()
            .rev()
            .find(|candidate| has_frame(candidate));
        let at = if let Some(following) = following {
            ordered
                .iter()
                .position(|item| item.get("id").and_then(Value::as_str) == Some(following.as_str()))
                .unwrap_or(ordered.len())
        } else if let Some(previous) = previous {
            ordered
                .iter()
                .position(|item| item.get("id").and_then(Value::as_str) == Some(previous.as_str()))
                .map(|position| position + 1)
                .unwrap_or(ordered.len())
        } else {
            ordered.len()
        };
        ordered.insert(at, frame.clone());
    }
    ordered
}

/// Shared upstream putAssets semantics: metadata rows live on the work,
/// bytes go to the content-addressed store. Returns nothing; mutates work.
fn put_assets(work: &mut design_canvas::DesignWork, uploads: Vec<Value>) -> Result<(), WsErr> {
    let mut prepared = Vec::with_capacity(uploads.len());
    for upload in &uploads {
        prepared.push(design_canvas::prepare_asset_upload(upload)?);
    }
    let mut assets = work.assets.clone();
    let mut added: Vec<Vec<u8>> = Vec::new();
    for item in prepared {
        let id = item
            .metadata
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mime = item
            .metadata
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(previous) = assets
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(id))
        {
            let same = previous.get("sha256").and_then(Value::as_str) == Some(item.hash.as_str())
                && previous.get("mimeType").and_then(Value::as_str) == Some(mime);
            if !same {
                return Err(err(
                    "Asset ID already exists; use a new ID for different bytes.",
                ));
            }
            continue;
        }
        assets.push(item.metadata);
        added.push(item.bytes);
    }
    if assets.len() > design_canvas::DESIGN_CANVAS_MAX_ASSETS {
        return Err(err("A canvas holds at most 192 assets."));
    }
    let mut candidate = work.clone();
    candidate.assets = assets;
    design_canvas::validate_work_storage(&candidate)?;
    for bytes in &added {
        design_canvas::put_asset(bytes)?;
    }
    work.assets = candidate.assets;
    Ok(())
}

const CANVAS_ADD_FONT_MAX_FAMILY_CODE_UNITS: usize = 120;

pub(crate) fn add_font_with<F>(payload: &Value, download: F) -> Result<Value, WsErr>
where
    F: FnOnce(&str) -> Result<Vec<Value>, WsErr>,
{
    let work_id = payload
        .get("workId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas.addFont missing workId"))?;
    let family = payload
        .get("family")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas.addFont missing family"))?;
    let family_len = family.encode_utf16().count();
    if family_len == 0 || family_len > CANVAS_ADD_FONT_MAX_FAMILY_CODE_UNITS {
        return Err(err("canvas.addFont family out of bounds"));
    }
    let uploads = download(family)?;
    let mut work = load_editable_work(work_id)?;
    put_assets(&mut work, uploads)?;
    save_work(&mut work)?;
    Ok(json!({"work": work}))
}

const CHAT_SELECTION_TTL_MS: u64 = 30 * 60 * 1000;

pub(crate) fn read_chat_selection(thread_id: &str) -> Option<Value> {
    let mut store = chat_selections().lock().unwrap_or_else(|e| e.into_inner());
    let selection = store.get(thread_id)?;
    let updated_at = selection
        .get("updatedAt")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if now.saturating_sub(updated_at) > CHAT_SELECTION_TTL_MS {
        store.remove(thread_id);
        return None;
    }
    Some(selection.clone())
}

fn chat_selections() -> &'static std::sync::Mutex<std::collections::HashMap<String, Value>> {
    static STORE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Value>>> =
        std::sync::OnceLock::new();
    STORE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Read the current canvas selection for a chat thread (agent tools slice).
#[allow(dead_code)]
pub fn chat_selection(thread_id: &str) -> Option<Value> {
    chat_selections()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(thread_id)
        .cloned()
}

fn is_library_write(tag: &str) -> bool {
    matches!(
        tag,
        "canvas.create"
            | "canvas.update"
            | "canvas.duplicate"
            | "canvas.delete"
            | "canvas.putFrame"
            | "canvas.editLayers"
            | "canvas.changePages"
            | "canvas.layout"
            | "canvas.changeComments"
            | "canvas.restoreFrames"
            | "canvas.importImage"
            | "canvas.createFolder"
            | "canvas.bindChat"
            | "canvas.restoreTurn"
            | "canvas.copyAssets"
            | "canvas.addFont"
            | "canvas.putAsset"
    )
}

fn ensure_work_editable(work_id: &str) -> Result<(), WsErr> {
    if design_canvas::is_archived(work_id)? {
        return Err(err("Restore this canvas from Archive before editing."));
    }
    Ok(())
}

fn load_editable_work(work_id: &str) -> Result<design_canvas::DesignWork, WsErr> {
    ensure_work_editable(work_id)?;
    load_work(work_id)
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    gate()?;
    if is_deferred(tag) {
        return Err(err(format!(
            "{tag} is not implemented in the native port yet"
        )));
    }
    if is_library_write(tag) {
        design_canvas::with_library_write(|| handle_request(tag, payload))
    } else {
        handle_request(tag, payload)
    }
}

// A library query can include every local document. Bound the extra response
// size independently of the work storage limit and omit oversized previews.
fn library_preview(work: &design_canvas::DesignWork, remaining: &mut usize) -> Option<Value> {
    if *remaining == 0 {
        return None;
    }
    let mut visible = work.pages.iter().flat_map(|page| &page.frames)
        .filter(|frame| !frame.hidden.unwrap_or(false));
    let frame = visible.clone()
        .find(|frame| Some(&frame.id) == work.cover_frame_id.as_ref())
        .or_else(|| visible.next())?;
    if frame.layers.nodes.len() > 256 {
        return None;
    }
    let preview = json!({
        "width": frame.width,
        "height": frame.height,
        "layers": frame.layers,
        "style": frame.style.as_deref().unwrap_or_default(),
    });
    let size = serde_json::to_vec(&preview).ok()?.len();
    if size > (*remaining).min(32 * 1024) {
        return None;
    }
    *remaining -= size;
    Some(preview)
}

#[path = "design_canvas_pages.rs"]
mod pages;

fn copy_assets(work: &mut design_canvas::DesignWork, source: &Value) -> Result<Vec<Value>, WsErr> {
    let source_work_id = source
        .get("workId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas.copyAssets missing source workId"))?;
    let wanted_refs = source
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| err("canvas.copyAssets missing source assets"))?;
    if wanted_refs.is_empty() || wanted_refs.len() > design_canvas::DESIGN_CANVAS_MAX_ASSETS
    {
        return Err(err("canvas.copyAssets source assets out of bounds"));
    }
    for reference in wanted_refs {
        let id = reference.get("id").and_then(Value::as_str);
        let hash = reference.get("sha256").and_then(Value::as_str);
        if !id.is_some_and(design_canvas::valid_id)
            || !hash
                .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(err("Copied canvas asset is unavailable."));
        }
    }
    let (source_work, source_inline) =
        design_canvas::load_work_with_assets(source_work_id)?;
    let by_id: std::collections::HashMap<&str, &Value> = source_work
        .assets
        .iter()
        .filter_map(|a| a.get("id").and_then(Value::as_str).map(|id| (id, a)))
        .collect();
    let mut wanted: Vec<Value> = Vec::new();
    for reference in wanted_refs {
        let id = reference.get("id").and_then(Value::as_str).unwrap_or("");
        let hash = reference
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        match by_id.get(id) {
            Some(asset) if asset.get("sha256").and_then(Value::as_str) == Some(hash) => {
                wanted.push((*asset).clone())
            }
            _ => return Err(err("Copied canvas asset is unavailable.")),
        }
    }
    // Verify byte availability before mutating.
    let mut bytes_by_hash: std::collections::HashMap<String, Vec<u8>> =
        std::collections::HashMap::new();
    for asset in &wanted {
        let hash = asset
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if bytes_by_hash.contains_key(&hash) {
            continue;
        }
        let bytes = match source_inline.get(&hash) {
            Some(bytes) => bytes.clone(),
            None => crate::design_canvas::get_asset(&hash)
                .map_err(|_| err("Copied canvas asset is unavailable."))?,
        };
        bytes_by_hash.insert(hash, bytes);
    }
    let font_family = |asset: &Value| -> String {
        asset
            .get("font")
            .and_then(|f| f.get("family"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "Canvas-{}",
                    asset.get("id").and_then(Value::as_str).unwrap_or("")
                )
            })
    };
    let mut assets: Vec<Value> = work.assets.clone();
    // Resolve font family aliasing per upstream.
    let mut font_families: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for source_asset in &wanted {
        if source_asset.get("mimeType").and_then(Value::as_str) != Some("font/woff2") {
            continue;
        }
        let family = font_family(source_asset);
        let name = family.to_lowercase();
        if font_families.contains_key(&name) {
            continue;
        }
        let mut hashes: Vec<String> = wanted
            .iter()
            .filter(|a| {
                a.get("mimeType").and_then(Value::as_str) == Some("font/woff2")
                    && font_family(a).to_lowercase() == name
            })
            .filter_map(|a| a.get("sha256").and_then(Value::as_str).map(str::to_string))
            .collect();
        hashes.sort();
        let occupied = assets.iter().any(|a| {
            a.get("mimeType").and_then(Value::as_str) == Some("font/woff2")
                && font_family(a).to_lowercase() == name
                && !hashes
                    .iter()
                    .any(|h| Some(h.as_str()) == a.get("sha256").and_then(Value::as_str))
        });
        let alias = crate::design_canvas::sha256_hex(
            serde_json::to_string(&json!([name, hashes]))
                .unwrap_or_default()
                .as_bytes(),
        )[..20]
            .to_string();
        font_families.insert(
            name,
            if occupied {
                format!("Canvas {alias}")
            } else {
                family
            },
        );
    }
    let compatible = |asset: &Value, source_asset: &Value, family: Option<&String>| {
        if asset.get("sha256") != source_asset.get("sha256")
            || asset.get("mimeType") != source_asset.get("mimeType")
        {
            return false;
        }
        if source_asset.get("mimeType").and_then(Value::as_str) != Some("font/woff2") {
            return true;
        }
        let weight_of = |a: &Value| -> String {
            a.get("font")
                .and_then(|f| f.get("weight"))
                .and_then(Value::as_str)
                .unwrap_or("100 900")
                .to_string()
        };
        let style_of = |a: &Value| -> String {
            a.get("font")
                .and_then(|f| f.get("style"))
                .and_then(Value::as_str)
                .unwrap_or("normal")
                .to_string()
        };
        let range_of =
            |a: &Value| a.get("font").and_then(|f| f.get("unicodeRange")).cloned();
        family.is_some_and(|family| *family == font_family(asset))
            && weight_of(asset) == weight_of(source_asset)
            && style_of(asset) == style_of(source_asset)
            && range_of(asset) == range_of(source_asset)
    };
    let mut mapped: Vec<Value> = Vec::new();
    let mut imported: Vec<(String, Vec<u8>)> = Vec::new();
    for source_asset in &wanted {
        let source_id = source_asset
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let is_font =
            source_asset.get("mimeType").and_then(Value::as_str) == Some("font/woff2");
        let family = if is_font {
            font_families
                .get(&font_family(source_asset).to_lowercase())
                .cloned()
        } else {
            None
        };
        let occupied = assets
            .iter()
            .position(|a| a.get("id").and_then(Value::as_str) == Some(source_id.as_str()));
        let id = match occupied {
            Some(pos) if !compatible(&assets[pos], source_asset, family.as_ref()) => {
                let key = crate::design_canvas::sha256_hex(
                    serde_json::to_string(&json!([
                        source_id,
                        source_asset.get("sha256"),
                        family
                    ]))
                    .unwrap_or_default()
                    .as_bytes(),
                );
                format!("copy_{key}")
            }
            _ => source_id.clone(),
        };
        let existing = assets
            .iter()
            .position(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()));
        if let Some(pos) = existing {
            if !compatible(&assets[pos], source_asset, family.as_ref()) {
                return Err(err("Copied canvas asset ID is occupied."));
            }
        }
        let destination = match existing {
            Some(pos) => assets[pos].clone(),
            None => {
                let mut dest = source_asset.clone();
                dest["id"] = json!(id);
                if let Some(family) = &family {
                    if source_asset.get("font").is_some()
                        || id != source_id
                        || family != &font_family(source_asset)
                    {
                        let mut font = json!({"weight": "100 900", "style": "normal"});
                        if let Some(source_font) =
                            source_asset.get("font").and_then(Value::as_object)
                        {
                            if let Some(target) = font.as_object_mut() {
                                for (key, value) in source_font {
                                    target.insert(key.clone(), value.clone());
                                }
                            }
                        }
                        if let Some(target) = font.as_object_mut() {
                            target.insert("family".to_string(), json!(family));
                        }
                        dest["font"] = font;
                    }
                }
                assets.push(dest.clone());
                let hash = dest
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let bytes = bytes_by_hash
                    .get(&hash)
                    .cloned()
                    .ok_or_else(|| err("Copied canvas asset is unavailable."))?;
                imported.push((hash, bytes));
                dest
            }
        };
        mapped.push(json!({
            "source": source_asset,
            "destination": destination,
        }));
    }
    if assets.len() > crate::design_canvas::DESIGN_CANVAS_MAX_ASSETS {
        return Err(err("A canvas holds at most 192 assets."));
    }
    let mut candidate = work.clone();
    candidate.assets = assets;
    design_canvas::validate_work_storage(&candidate)?;
    for (hash, bytes) in &imported {
        design_canvas::store_asset_bytes(hash, bytes)?;
    }
    work.assets = candidate.assets;
    Ok(mapped)
}

fn handle_request(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "canvas.create" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled design")
                .trim();
            if title.is_empty() || title.encode_utf16().count() > 120 {
                return Err(err("canvas title out of bounds"));
            }
            let folder_id = match payload.get("folderId") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if design_canvas::valid_id(value) => Some(value.clone()),
                Some(_) => return Err(err("canvas folderId out of bounds")),
            };
            design_canvas::check_folder_destination(folder_id.as_deref(), None)?;
            let id = format!("work-{}", uuid_v4());
            let mut work = empty_work(&id, title);
            work.project_id = payload
                .get("projectId")
                .and_then(Value::as_str)
                .map(str::to_string);
            work.folder_id = folder_id;
            save_work(&mut work)?;
            crate::design_canvas::publish_library_changed();
            Ok(json!({"work": work, "summary": work_summary(&work)}))
        }
        "canvas.list" => {
            let works = list_works()?;
            let project_filter = payload.get("projectId").and_then(Value::as_str);
            let include_archived = payload
                .get("includeArchived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut preview_budget = if payload["includePreviews"] == true { 1024 * 1024 } else { 0 };
            let mut summaries: Vec<Value> = Vec::new();
            for work in &works {
                if design_canvas::is_archived(&work.id)? != include_archived {
                    continue;
                }
                if project_filter.is_none_or(|p| work.project_id.as_deref() == Some(p)) {
                    let mut summary = work_summary(work);
                    summary["folderId"] = json!(work.folder_id);
                    if let Some(preview) = library_preview(work, &mut preview_budget) {
                        summary["preview"] = preview;
                    }
                    summaries.push(summary);
                }
            }
            let mut folders: Vec<crate::design_canvas::DesignFolder> = Vec::new();
            for folder in crate::design_canvas::list_folders()? {
                if design_canvas::is_archived(&folder.id)? == include_archived {
                    folders.push(folder);
                }
            }
            let total = summaries.len() + folders.len();
            Ok(
                json!({"works": summaries, "folders": folders, "unavailableIds": [], "total": total}),
            )
        }
        "canvas.get" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.get missing id"))?;
            let work = load_work(id)?;
            Ok(json!({"work": work}))
        }
        "canvas.update" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.update missing id"))?;
            if let Some(mut folder) = design_canvas::load_folder(id)? {
                if payload
                    .get("coverFrameId")
                    .and_then(Value::as_str)
                    .is_some()
                {
                    return Err(err("Only a canvas has a cover."));
                }
                if let Some(title) = payload.get("title").and_then(Value::as_str) {
                    let title = title.trim();
                    if title.is_empty() || title.encode_utf16().count() > 120 {
                        return Err(err("canvas title out of bounds"));
                    }
                    folder.title = title.to_string();
                }
                if let Some(parent) = payload.get("folderId") {
                    let parent_id = match parent {
                        Value::Null => None,
                        Value::String(value) if design_canvas::valid_id(value) => {
                            Some(value.clone())
                        }
                        _ => return Err(err("canvas folderId out of bounds")),
                    };
                    design_canvas::check_folder_destination(parent_id.as_deref(), Some(id))?;
                    folder.folder_id = parent_id;
                }
                if let Some(archived) = payload.get("archived").and_then(Value::as_bool) {
                    folder.archived_at = if archived {
                        Some(design_canvas::canvas_now())
                    } else {
                        None
                    };
                }
                folder.updated_at = design_canvas::canvas_now_after(Some(&folder.updated_at));
                crate::design_canvas::save_folder(&folder)?;
                crate::design_canvas::publish_library_changed();
                return Ok(json!({"folder": folder}));
            }
            let currently_archived = design_canvas::is_archived(id)?;
            let mut work = load_work(id)?;
            if let Some(project) = payload.get("projectId") {
                if currently_archived {
                    return Err(err("Restore this canvas from Archive before editing."));
                }
                work.project_id = match project {
                    Value::Null => None,
                    Value::String(id) if !id.trim().is_empty() && id.len() <= 512 => Some(id.clone()),
                    _ => return Err(err("Invalid canvas project.")),
                };
            }
            if let Some(title) = payload.get("title").and_then(Value::as_str) {
                let title = title.trim();
                if title.is_empty() || title.encode_utf16().count() > 120 {
                    return Err(err("canvas title out of bounds"));
                }
                work.title = title.to_string();
            }
            if let Some(parent) = payload.get("folderId") {
                let parent_id = match parent {
                    Value::Null => None,
                    Value::String(value) if design_canvas::valid_id(value) => Some(value.clone()),
                    _ => return Err(err("canvas folderId out of bounds")),
                };
                design_canvas::check_folder_destination(parent_id.as_deref(), Some(id))?;
                work.folder_id = parent_id;
            }
            if let Some(archived) = payload.get("archived").and_then(Value::as_bool) {
                work.archived = if archived { Some(true) } else { None };
            }
            if let Some(cover) = payload.get("coverFrameId") {
                if currently_archived {
                    return Err(err("Restore this canvas from Archive before editing."));
                }
                work.cover_frame_id = match cover {
                    Value::Null => None,
                    Value::String(id) if work.pages.iter().flat_map(|p| &p.frames).any(|f| &f.id == id) => Some(id.clone()),
                    _ => return Err(err("Choose a frame in this canvas.")),
                };
            }
            if let Some(tokens) = payload.get("tokens") {
                if !tokens.is_object() && !tokens.is_null() {
                    return Err(err("canvas tokens must be an object"));
                }
                if tokens.is_object() && tokens.as_object().map(|m| m.len()).unwrap_or(0) > 256 {
                    return Err(err("canvas tokens out of bounds"));
                }
                work.tokens = if tokens.is_null() {
                    None
                } else {
                    Some(tokens.clone())
                };
            }
            save_work(&mut work)?;
            crate::design_canvas::publish_library_changed();
            Ok(json!({"work": work, "summary": work_summary(&work)}))
        }
        "canvas.duplicate" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.duplicate missing id"))?;
            let source_archived = design_canvas::is_archived(id)?;
            let (source, source_inline) = design_canvas::load_work_with_assets(id)?;
            let new_id = format!("work-{}", uuid_v4());
            let mut copy: design_canvas::DesignWork = serde_json::from_value(
                serde_json::to_value(&source).map_err(|e| err(e.to_string()))?,
            )
            .map_err(|e| err(e.to_string()))?;
            copy.id = new_id.clone();
            // Leave room for the suffix in the UTF-16 title limit.
            let prefix: String = source.title.chars().scan(105_usize, |available, ch| {
                *available = available.checked_sub(ch.len_utf16())?;
                Some(ch)
            }).collect();
            copy.title = format!("{prefix} copy");
            copy.created_at = design_canvas::canvas_now();
            copy.archived = None;
            if source_archived {
                copy.folder_id = None;
            }
            design_canvas::check_folder_destination(copy.folder_id.as_deref(), None)?;
            for bytes in source_inline.values() {
                design_canvas::put_asset(bytes)?;
            }
            save_work(&mut copy)?;
            crate::design_canvas::publish_library_changed();
            Ok(json!({"work": copy, "summary": work_summary(&copy)}))
        }
        "canvas.delete" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.delete missing id"))?;
            delete_work(id)?;
            crate::design_canvas::publish_library_changed();
            Ok(json!({"ok": true}))
        }
        "canvas.putFrame" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.putFrame missing workId"))?;
            let mut work = load_editable_work(work_id)?;
            let page_id = payload
                .get("pageId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| work.pages[0].id.clone());
            let html = payload
                .get("html")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.putFrame missing html"))?;
            let css = payload.get("css").and_then(Value::as_str);
            if html.len() + css.map(str::len).unwrap_or(0)
                > design_canvas::DESIGN_CANVAS_MAX_SOURCE_BYTES
            {
                return Err(err("frame source out of bounds"));
            }
            let import = crate::design_canvas_html::import_html(html, css);
            let frame_id = payload
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!("frame-{}", uuid_v4().chars().take(8).collect::<String>())
                });
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Frame")
                .to_string();
            let width = payload.get("width").and_then(Value::as_i64).unwrap_or(375);
            let height = payload.get("height").and_then(Value::as_i64).unwrap_or(500);
            let expected_revision = payload.get("expectedRevision").and_then(Value::as_i64);
            let dropped = import.dropped.clone();
            let tree = import.tree;
            let x = payload.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = payload.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            let style_arg = payload
                .get("style")
                .and_then(Value::as_str)
                .map(str::to_string);
            let frame_revision = {
                let page = work
                    .pages
                    .iter_mut()
                    .find(|p| p.id == page_id)
                    .ok_or_else(|| err("canvas page missing"))?;
                if let Some(existing) = page.frames.iter_mut().find(|f| f.id == frame_id) {
                    if let Some(expected) = expected_revision {
                        if expected != existing.revision {
                            return Err(err("stale frame revision"));
                        }
                    }
                    existing.title = title;
                    existing.width = width;
                    existing.height = height;
                    existing.layers = tree;
                    if let Some(style) = style_arg {
                        existing.style = Some(style);
                    }
                    existing.revision += 1;
                    existing.revision
                } else {
                    if page.frames.len() >= design_canvas::DESIGN_CANVAS_MAX_FRAMES {
                        return Err(err("frame count out of bounds"));
                    }
                    let frame = DesignFrame {
                        id: frame_id.clone(),
                        title,
                        x,
                        y,
                        width,
                        height,
                        revision: 1,
                        style: style_arg,
                        layers: tree,
                        last_layer_edit: None,
                        hidden: None,
                        locked: None,
                    };
                    validate_frame(&frame)?;
                    page.frames.push(frame);
                    1
                }
            };
            save_work_with_detail(
                &mut work,
                json!({
                    "pageId": page_id,
                    "frameId": frame_id,
                    "revision": frame_revision,
                }),
            )?;
            let frame_json = work
                .pages
                .iter()
                .flat_map(|p| p.frames.iter())
                .find(|f| f.id == frame_id)
                .map(|f| serde_json::to_value(f).unwrap_or(Value::Null))
                .ok_or_else(|| err("frame vanished"))?;
            Ok(json!({"frame": frame_json, "dropped": dropped, "work": work_summary(&work)}))
        }
        "canvas.editLayers" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.editLayers missing workId"))?;
            let frame_id = payload
                .get("frameId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.editLayers missing frameId"))?;
            let mut work = load_editable_work(work_id)?;
            let mut result = None;
            for page in &mut work.pages {
                if let Some(frame) = page.frames.iter_mut().find(|f| f.id == frame_id) {
                    result = Some(apply_layer_edits(frame, payload)?);
                    break;
                }
            }
            let result = result.ok_or_else(|| err("canvas frame missing"))?;
            save_work(&mut work)?;
            Ok(result)
        }
        "canvas.changePages" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.changePages missing workId"))?;
            let mut work = load_editable_work(work_id)?;
            if let Some(ops) = payload["operations"].as_array() {
                for op in ops {
                    pages::apply(&mut work, op)?;
                }
            } else if let Some(op) = payload.get("operation") {
                pages::apply(&mut work, op)?;
            } else {
                return Err(err("canvas.changePages missing operations"));
            }
            save_work(&mut work)?;
            Ok(json!({"work": work}))
        }
        "canvas.layout" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.layout missing workId"))?;
            let page_id = payload
                .get("pageId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.layout missing pageId"))?;
            let mut work = load_editable_work(work_id)?;
            if let Some(expected) = payload.get("expectedUpdatedAt").and_then(Value::as_str) {
                if work.updated_at != expected {
                    return Err(err("Canvas changed before the layout could be saved."));
                }
            }
            let page = work
                .pages
                .iter_mut()
                .find(|p| p.id == page_id)
                .ok_or_else(|| err(format!("canvas.layout unknown page {page_id}")))?;
            if let Some(vp) = payload.get("viewport") {
                page.camera = serde_json::from_value(vp.clone())
                    .map_err(|e| err(format!("canvas.layout invalid viewport: {e}")))?;
            }
            let patches: Vec<&Value> = payload
                .get("frames")
                .and_then(Value::as_array)
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            if patches.len() > 48 {
                return Err(err("canvas.layout patches at most 48 frames"));
            }
            let order: Vec<String> = payload
                .get("order")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            {
                let mut seen = std::collections::HashSet::new();
                for id in &order {
                    if !seen.insert(id.clone()) {
                        return Err(err("Duplicate frame ID in layout order."));
                    }
                    if !page.frames.iter().any(|f| &f.id == id) {
                        return Err(err(format!("canvas.layout unknown frame {id}")));
                    }
                }
            }
            for patch in &patches {
                let id = patch
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| err("canvas.layout patch missing id"))?;
                if !page.frames.iter().any(|f| f.id == id) {
                    return Err(err(format!("canvas.layout unknown frame {id}")));
                }
                if let Some(w) = patch.get("width").and_then(Value::as_i64) {
                    if !(16..=4096).contains(&w) {
                        return Err(err("canvas.layout width out of bounds"));
                    }
                }
                if let Some(h) = patch.get("height").and_then(Value::as_i64) {
                    if !(16..=16384).contains(&h) {
                        return Err(err("canvas.layout height out of bounds"));
                    }
                }
            }
            if !order.is_empty() {
                let preferred: std::collections::HashSet<&String> = order.iter().collect();
                let mut ordered: Vec<DesignFrame> = Vec::new();
                for id in &order {
                    if let Some(pos) = page.frames.iter().position(|f| &f.id == id) {
                        ordered.push(page.frames[pos].clone());
                    }
                }
                for frame in &page.frames {
                    if !preferred.contains(&frame.id) {
                        ordered.push(frame.clone());
                    }
                }
                page.frames = ordered;
            }
            let mut removed: std::collections::HashSet<String> = std::collections::HashSet::new();
            for patch in &patches {
                let id = patch.get("id").and_then(Value::as_str).unwrap_or("");
                if patch.get("remove").and_then(Value::as_bool) == Some(true) {
                    removed.insert(id.to_string());
                }
            }
            let mut frames = std::mem::take(&mut page.frames);
            frames.retain(|f| !removed.contains(&f.id));
            for frame in frames.iter_mut() {
                let Some(patch) = patches
                    .iter()
                    .find(|p| p.get("id").and_then(Value::as_str) == Some(frame.id.as_str()))
                else {
                    continue;
                };
                let mut content_changed = false;
                if let Some(w) = patch.get("width").and_then(Value::as_i64) {
                    if w != frame.width {
                        frame.width = w;
                        content_changed = true;
                    }
                }
                if let Some(h) = patch.get("height").and_then(Value::as_i64) {
                    if h != frame.height {
                        frame.height = h;
                        content_changed = true;
                    }
                }
                if let Some(t) = patch.get("title").and_then(Value::as_str) {
                    if t != frame.title {
                        frame.title = t.to_string();
                        content_changed = true;
                    }
                }
                if let Some(x) = patch.get("x").and_then(Value::as_f64) {
                    frame.x = x;
                }
                if let Some(y) = patch.get("y").and_then(Value::as_f64) {
                    frame.y = y;
                }
                if let Some(hidden) = patch.get("hidden").and_then(Value::as_bool) {
                    frame.hidden = if hidden { Some(true) } else { None };
                }
                if let Some(locked) = patch.get("locked").and_then(Value::as_bool) {
                    frame.locked = if locked { Some(true) } else { None };
                }
                if content_changed {
                    frame.revision += 1;
                }
            }
            page.frames = frames;
            page.comment_threads
                .retain(|thread| !removed.contains(thread.frame_id.as_deref().unwrap_or("")));
            if let Some(rows) = payload.get("exportSettings").and_then(Value::as_array) {
                if rows.len() > 200 {
                    return Err(err("canvas.layout export settings at most 200 rows"));
                }
                let mut settings = page.export_settings.take().unwrap_or_default();
                for row in rows {
                    let key = row.get("key").and_then(Value::as_str).unwrap_or("");
                    if key.is_empty() {
                        continue;
                    }
                    match row.get("entries") {
                        Some(Value::Array(entries)) if !entries.is_empty() => {
                            let parsed: Vec<Value> = entries.clone();
                            settings.insert(key.to_string(), parsed);
                        }
                        _ => {
                            settings.remove(key);
                        }
                    }
                }
                let keys: Vec<String> = settings.keys().cloned().collect();
                for key in keys {
                    let mut parts = key.split(':');
                    let _scope = parts.next();
                    let frame_id = parts.next().unwrap_or("");
                    let layer_id = parts.next();
                    let frame = page.frames.iter().find(|f| f.id == frame_id);
                    let alive = match (frame, layer_id) {
                        (Some(f), Some(layer)) => f.layers.nodes.iter().any(|n| n.id() == layer),
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if !alive {
                        settings.remove(&key);
                    }
                }
                if settings.len() > 500 {
                    return Err(err(
                        "A canvas page keeps export settings for at most 500 layers.",
                    ));
                }
                page.export_settings = if settings.is_empty() {
                    None
                } else {
                    Some(settings)
                };
            }
            save_work_with_detail(&mut work, json!({"pageId": page_id}))?;
            Ok(json!({"work": work}))
        }
        "canvas.changeComments" => {
            const MAX_THREADS: usize = 200;
            const MAX_MESSAGES: usize = 50;
            const MAX_LEN: usize = 4000;
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.changeComments missing workId"))?;
            let page_id = payload
                .get("pageId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.changeComments missing pageId"))?;
            let op = payload
                .get("operation")
                .cloned()
                .ok_or_else(|| err("canvas.changeComments missing operation"))?;
            let op_type = op.get("type").and_then(Value::as_str).unwrap_or("");
            let author = payload
                .get("author")
                .cloned()
                .unwrap_or_else(|| json!({"kind": "user"}));
            let mut work = load_editable_work(work_id)?;
            let now = design_canvas::canvas_now();
            {
                let page = work
                    .pages
                    .iter_mut()
                    .find(|p| p.id == page_id)
                    .ok_or_else(|| err(format!("canvas.changeComments unknown page {page_id}")))?;
                let thread_pos = page.comment_threads.iter().position(|t| {
                    Some(t.id.as_str()) == op.get("threadId").and_then(Value::as_str)
                });
                let check_text = |text: &str| -> Result<(), WsErr> {
                    if text.trim().is_empty() || text.encode_utf16().count() > MAX_LEN {
                        return Err(err("comment text out of bounds"));
                    }
                    Ok(())
                };
                match op_type {
                    "create" => {
                        let thread_id = op.get("threadId").and_then(Value::as_str).unwrap_or("");
                        let message_id = op.get("messageId").and_then(Value::as_str).unwrap_or("");
                        if let Some(pos) = thread_pos {
                            if page.comment_threads[pos]
                                .messages
                                .first()
                                .map(|m| m.id.as_str())
                                == Some(message_id)
                            {
                                // replay: same first message id, no-op
                            } else {
                                return Err(err("Comment thread ID is already used."));
                            }
                        } else {
                            if page.comment_threads.len() >= MAX_THREADS {
                                return Err(err(
                                    "This page has reached its comment limit; resolve or delete some.",
                                ));
                            }
                            let frame_id = op
                                .get("frameId")
                                .and_then(Value::as_str)
                                .ok_or_else(|| err("canvas.changeComments missing frameId"))?;
                            let frame = page
                                .frames
                                .iter()
                                .find(|f| f.id == frame_id)
                                .ok_or_else(|| err("canvas.changeComments unknown frame"))?;
                            let layer_id = op.get("layerId").and_then(Value::as_str);
                            if let Some(layer) = layer_id {
                                if !frame.layers.nodes.iter().any(|n| n.id() == layer) {
                                    return Err(err("Commented layer not found."));
                                }
                            }
                            let text = op.get("text").and_then(Value::as_str).unwrap_or("");
                            check_text(text)?;
                            page.comment_threads
                                .push(crate::design_canvas::DesignCommentThread {
                                    id: thread_id.to_string(),
                                    x: op.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                                    y: op.get("y").and_then(Value::as_f64).unwrap_or(0.0),
                                    frame_id: Some(frame_id.to_string()),
                                    layer_id: layer_id.map(str::to_string),
                                    status: "open".to_string(),
                                    created_at: now.clone(),
                                    updated_at: now.clone(),
                                    read_at: None,
                                    messages: vec![DesignCommentMessage {
                                        id: message_id.to_string(),
                                        author: author.clone(),
                                        text: text.to_string(),
                                        created_at: now.clone(),
                                        edited_at: None,
                                    }],
                                });
                        }
                    }
                    "delete" => {
                        if let Some(pos) = thread_pos {
                            page.comment_threads.remove(pos);
                        }
                    }
                    _ => {
                        let Some(pos) = thread_pos else {
                            return Err(err("Comment thread not found."));
                        };
                        match op_type {
                            "reply" => {
                                let message_id =
                                    op.get("messageId").and_then(Value::as_str).unwrap_or("");
                                if page.comment_threads[pos]
                                    .messages
                                    .iter()
                                    .any(|m| m.id == message_id)
                                {
                                    // replay no-op
                                } else {
                                    if page.comment_threads[pos].messages.len() >= MAX_MESSAGES {
                                        return Err(err(
                                            "This thread has reached its reply limit.",
                                        ));
                                    }
                                    let text = op.get("text").and_then(Value::as_str).unwrap_or("");
                                    check_text(text)?;
                                    page.comment_threads[pos]
                                        .messages
                                        .push(DesignCommentMessage {
                                            id: message_id.to_string(),
                                            author: author.clone(),
                                            text: text.to_string(),
                                            created_at: now.clone(),
                                            edited_at: None,
                                        });
                                    page.comment_threads[pos].updated_at = now.clone();
                                }
                            }
                            "set_status" => {
                                let status = op.get("status").and_then(Value::as_str).unwrap_or("");
                                if status != "open" && status != "resolved" {
                                    return Err(err("comment status must be open or resolved"));
                                }
                                page.comment_threads[pos].status = status.to_string();
                                page.comment_threads[pos].updated_at = now.clone();
                            }
                            "move" => {
                                page.comment_threads[pos].x =
                                    op.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                                page.comment_threads[pos].y =
                                    op.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                                page.comment_threads[pos].updated_at = now.clone();
                            }
                            "mark_read" => {
                                page.comment_threads[pos].read_at = Some(now.clone());
                            }
                            "edit_message" | "delete_message" => {
                                let message_id =
                                    op.get("messageId").and_then(Value::as_str).unwrap_or("");
                                let at = page.comment_threads[pos]
                                    .messages
                                    .iter()
                                    .position(|m| m.id == message_id);
                                let Some(at) = at else {
                                    if op_type == "delete_message" {
                                        save_work_with_detail(
                                            &mut work,
                                            json!({"pageId": page_id}),
                                        )?;
                                        return Ok(json!({"work": work}));
                                    }
                                    return Err(err("Comment message not found."));
                                };
                                let message = &page.comment_threads[pos].messages[at];
                                let same_author = message.author.get("kind") == author.get("kind")
                                    && (message.author.get("kind") != Some(&json!("agent"))
                                        || message.author.get("threadId")
                                            == author.get("threadId"));
                                if !same_author {
                                    return Err(err("Only the author can change this message."));
                                }
                                if op_type == "edit_message" {
                                    let text = op.get("text").and_then(Value::as_str).unwrap_or("");
                                    check_text(text)?;
                                    let message = &mut page.comment_threads[pos].messages[at];
                                    message.text = text.to_string();
                                    message.edited_at = Some(now.clone());
                                } else {
                                    if at == 0 {
                                        return Err(err(
                                            "Delete the comment to remove its first message.",
                                        ));
                                    }
                                    page.comment_threads[pos].messages.remove(at);
                                }
                                page.comment_threads[pos].updated_at = now.clone();
                            }
                            _ => return Err(err(format!("unknown comment operation {op_type}"))),
                        }
                    }
                }
            }
            save_work_with_detail(&mut work, json!({"pageId": page_id}))?;
            Ok(json!({"work": work}))
        }
        "canvas.restoreFrames" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.restoreFrames missing workId"))?;
            let page_id = payload
                .get("pageId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.restoreFrames missing pageId"))?;
            let restored_list = payload
                .get("frames")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| err("canvas.restoreFrames missing frames"))?;
            if restored_list.len() > 48 {
                return Err(err("canvas.restoreFrames restores at most 48 frames"));
            }
            let remove_list = payload
                .get("removeFrameIds")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| err("canvas.restoreFrames missing removeFrameIds"))?;
            if remove_list.len() > 48 {
                return Err(err("canvas.restoreFrames removes at most 48 frames"));
            }
            let mut removed: std::collections::HashSet<String> = std::collections::HashSet::new();
            for value in &remove_list {
                let id = value
                    .as_str()
                    .ok_or_else(|| err("canvas.restoreFrames removeFrameIds out of bounds"))?;
                if !design_canvas::valid_id(id) {
                    return Err(err("canvas.restoreFrames removeFrameIds out of bounds"));
                }
                removed.insert(id.to_string());
            }
            let comment_values = match payload.get("comments") {
                None => Vec::new(),
                Some(Value::Array(values)) if values.len() <= 200 => values.clone(),
                Some(Value::Array(_)) => {
                    return Err(err("canvas.restoreFrames comments out of bounds"));
                }
                Some(_) => return Err(err("canvas.restoreFrames comments out of bounds")),
            };
            let mut parsed_comments = Vec::with_capacity(comment_values.len());
            for value in comment_values {
                let thread: crate::design_canvas::DesignCommentThread =
                    serde_json::from_value(value)
                        .map_err(|e| err(format!("canvas.restoreFrames invalid comment: {e}")))?;
                parsed_comments.push(thread);
            }
            let mut work = load_editable_work(work_id)?;
            if let Some(expected) = payload.get("expectedUpdatedAt").and_then(Value::as_str) {
                if work.updated_at != expected {
                    return Err(err("Canvas changed before the edit could be restored."));
                }
            }
            // Paste images in the same document transaction as their frame.
            let mapped = match payload.get("source") {
                Some(source) => copy_assets(&mut work, source)?,
                None => Vec::new(),
            };
            {
                let page = work
                    .pages
                    .iter_mut()
                    .find(|p| p.id == page_id)
                    .ok_or_else(|| err(format!("canvas.restoreFrames unknown page {page_id}")))?;
                page.frames.retain(|f| !removed.contains(&f.id));
                for restored in restored_list {
                    let mut frame: DesignFrame = serde_json::from_value(restored)
                        .map_err(|e| err(format!("canvas.restoreFrames invalid frame: {e}")))?;
                    let current = page.frames.iter().find(|f| f.id == frame.id);
                    let current_revision = current.map(|f| f.revision).unwrap_or(0);
                    if !mapped.is_empty() {
                        for node in &mut frame.layers.nodes {
                            let design_canvas::DesignLayer::Element {id, tag, attributes, ..} = node else { continue };
                            // An existing image in the target can already own the source ID.
                            if tag != "img" || current.is_some_and(|f| f.layers.nodes.iter().any(|n| n.id() == id)) {
                                continue;
                            }
                            let Some(source) = attributes.get("src").and_then(|s| s.strip_prefix("synara-asset:")) else { continue };
                            let dest = mapped.iter().find(|m| m["source"]["id"] == source)
                                .and_then(|m| m["destination"]["id"].as_str())
                                .ok_or_else(|| err("Pasted image is missing from source assets."))?;
                            attributes.insert("src".into(),format!("synara-asset:{dest}"));
                        }
                    }
                    frame.revision = frame.revision.max(current_revision) + 1;
                    validate_frame(&frame)?;
                    if let Some(pos) = page.frames.iter().position(|f| f.id == frame.id) {
                        page.frames[pos] = frame;
                    } else if let Some(index) = payload.get("insertAt").and_then(Value::as_u64) {
                        page.frames.insert((index as usize).min(page.frames.len()), frame);
                    } else {
                        page.frames.push(frame);
                    }
                }
                if page.frames.len() > 48 {
                    return Err(err("A canvas page holds at most 48 views."));
                }
                // Undo can reinsert several non-adjacent frames in one transaction.
                if let Some(order) = payload.get("order") {
                    let order: Vec<String> = serde_json::from_value(order.clone())
                        .map_err(|_| err("Invalid restore order."))?;
                    let positions: std::collections::HashMap<_, _> = order.iter().enumerate()
                        .map(|(index, id)| (id, index)).collect();
                    if order.len() != page.frames.len() || positions.len() != order.len()
                        || page.frames.iter().any(|f| !positions.contains_key(&f.id))
                    {
                        return Err(err("Restore order must contain each frame exactly once."));
                    }
                    page.frames.sort_by_key(|frame| positions[&frame.id]);
                }
                page.comment_threads
                    .retain(|thread| !removed.contains(thread.frame_id.as_deref().unwrap_or("")));
                for thread in parsed_comments {
                    let frame_alive = thread
                        .frame_id
                        .as_deref()
                        .is_some_and(|fid| page.frames.iter().any(|f| f.id == fid));
                    if !frame_alive {
                        continue;
                    }
                    if page.comment_threads.iter().any(|t| t.id == thread.id) {
                        continue;
                    }
                    if page.comment_threads.len() >= 200 {
                        break;
                    }
                    page.comment_threads.push(thread);
                }
            }
            save_work_with_detail(&mut work, json!({"pageId": page_id}))?;
            Ok(json!({"work": work}))
        }
        "canvas.importImage" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.importImage missing workId"))?;
            let asset_id = payload
                .get("assetId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.importImage missing assetId"))?;
            if !design_canvas::valid_id(asset_id) {
                return Err(err("canvas.importImage assetId out of bounds"));
            }
            let raw_name = payload
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.importImage missing name"))?;
            let name = raw_name.trim();
            if name.is_empty() || name.encode_utf16().count() > 120 {
                return Err(err("canvas.importImage name out of bounds"));
            }
            let mime = payload
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(
                mime,
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            ) {
                return Err(err(
                    "canvas.importImage mimeType must be png, jpeg, webp or gif",
                ));
            }
            let data = payload
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.importImage missing data"))?;
            let bytes = design_canvas::decode_asset_data(data)
                .map_err(|e| err(format!("canvas.importImage decode: {}", e.0)))?;
            if bytes.is_empty() || bytes.len() > design_canvas::DESIGN_CANVAS_MAX_ASSET_BYTES {
                return Err(err(
                    "Canvas images must be at most 2 MiB. Resize it and try again.",
                ));
            }
            let dimensions = match mime {
                "image/png" => png_dimensions(&bytes),
                "image/jpeg" => jpeg_dimensions(&bytes),
                "image/gif" => gif_dimensions(&bytes),
                _ => webp_dimensions(&bytes),
            };
            let Some((w, h)) = dimensions else {
                return Err(err("The file is not a valid PNG, JPEG, WebP or GIF image."));
            };
            if w < 1 || h < 1 {
                return Err(err("The file is not a valid PNG, JPEG, WebP or GIF image."));
            }
            if (w as u64) * (h as u64) > 40_000_000 {
                return Err(err("Canvas images must not exceed 40 megapixels."));
            }
            let mut work = load_editable_work(work_id)?;
            let upload = json!({
                "id": asset_id,
                "name": name,
                "mimeType": mime,
                "sizeBytes": bytes.len(),
                "data": data,
                "width": w,
                "height": h,
            });
            put_assets(&mut work, vec![upload])?;
            save_work(&mut work)?;
            Ok(json!({"work": work}))
        }
        "canvas.createFolder" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.createFolder missing id"))?;
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled folder")
                .trim()
                .to_string();
            if title.is_empty() || title.encode_utf16().count() > 120 {
                return Err(err("canvas folder title out of bounds"));
            }
            let folder_id = payload
                .get("folderId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let folders = crate::design_canvas::list_folders()?;
            if let Some(existing) = folders.iter().find(|f| f.id == id) {
                if existing.title != title || existing.folder_id != folder_id {
                    return Err(err("Resource ID is already used."));
                }
                return Ok(json!({"folder": existing}));
            }
            design_canvas::check_folder_destination(folder_id.as_deref(), None)?;
            if load_work(id).is_ok() {
                return Err(err("Resource ID is already used."));
            }
            let now = design_canvas::canvas_now();
            let folder = crate::design_canvas::DesignFolder {
                version: 2,
                kind: "folder".to_string(),
                id: id.to_string(),
                title,
                folder_id,
                created_at: now.clone(),
                updated_at: now,
                archived_at: None,
            };
            crate::design_canvas::save_folder(&folder)?;
            crate::design_canvas::publish_library_changed();
            Ok(json!({"folder": folder}))
        }
        "canvas.fontCatalog" => Ok(crate::canvas_fonts::catalog()),
        "canvas.setChatSelection" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.setChatSelection missing threadId"))?;
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.len() > 50 {
                return Err(err("canvas chat selection holds at most 50 items"));
            }
            let mut store = chat_selections().lock().unwrap_or_else(|e| e.into_inner());
            if items.is_empty() {
                store.remove(thread_id);
            } else {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let mut entry = payload.clone();
                entry["updatedAt"] = json!(now);
                store.insert(thread_id.to_string(), entry);
            }
            Ok(json!({}))
        }
        "canvas.renderFrame" => {
            // Native export path: upstream rasterizes the DOM in the client;
            // the port renders server-side with the same subset the GPUI
            // shell draws, so the PNG matches what the user sees.
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.renderFrame missing workId"))?;
            let page_id = payload
                .get("pageId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.renderFrame missing pageId"))?;
            let scale = payload.get("scale").and_then(Value::as_f64).unwrap_or(2.0) as f32;
            let work = load_work(work_id)?;
            let page = work
                .pages
                .iter()
                .find(|p| p.id == page_id)
                .ok_or_else(|| err("Canvas page not found."))?;
            let (png, width, height) =
                if let Some(frame_id) = payload.get("frameId").and_then(Value::as_str) {
                    let frame = page
                        .frames
                        .iter()
                        .find(|f| f.id == frame_id)
                        .ok_or_else(|| err("Canvas frame not found."))?;
                    crate::design_canvas_raster::rasterize_frame(
                        frame,
                        &work.assets,
                        scale,
                        2048,
                        payload.get("layerId").and_then(Value::as_str),
                    )
                    .map_err(|e| err(e))?
                } else {
                    crate::design_canvas_raster::rasterize_page(page, &work.assets, scale, 2048)
                        .map_err(|e| err(e))?
                };
            use base64::Engine as _;
            Ok(json!({
                "png": base64::engine::general_purpose::STANDARD.encode(&png),
                "width": width,
                "height": height,
                "mimeType": "image/png",
            }))
        }
        "canvas.submitRender" => {
            // Editor clients answer agent screenshot requests; the native
            // shell renders locally, so acceptance is unconditional.
            Ok(json!({"accepted": true}))
        }

        "canvas.bindChat" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.bindChat missing workId"))?;
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.bindChat missing threadId"))?;
            let page_id = payload
                .get("pageId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.bindChat missing pageId"))?;
            let mut work = load_editable_work(work_id)?;
            if !work.pages.iter().any(|p| p.id == page_id) {
                return Err(err("Canvas page not found."));
            }
            let mut chats: Vec<Value> = serde_json::from_value(
                serde_json::to_value(&work.chat_thread_ids)
                    .unwrap_or_else(|_| json!([]))
                    .clone(),
            )
            .unwrap_or_default();
            // Upstream stores structured {threadId,pageId,usedAt} entries in
            // work.chats; the port keeps chatThreadIds for the legacy readers
            // and the structured entries alongside.
            let mut structured: Vec<Value> = work.chats.clone();
            structured.retain(|c| c.get("threadId").and_then(Value::as_str) != Some(thread_id));
            structured.push(json!({
                "threadId": thread_id,
                "pageId": page_id,
                "usedAt": design_canvas::canvas_now(),
            }));
            if structured.len() > 200 {
                structured = structured.split_off(structured.len() - 200);
            }
            work.chats = structured;
            if !work.chat_thread_ids.iter().any(|t| t == thread_id) {
                work.chat_thread_ids.push(thread_id.to_string());
            }
            let _ = &mut chats;
            save_work(&mut work)?;
            Ok(json!({"work": work}))
        }
        "canvas.turnActivity" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.turnActivity missing threadId"))?;
            Ok(json!({
                "activities": crate::canvas_turn_history::list(thread_id)?,
            }))
        }
        "canvas.restoreTurn" => {
            let thread_id = payload
                .get("threadId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.restoreTurn missing threadId"))?;
            let turn_id = payload
                .get("turnId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.restoreTurn missing turnId"))?;
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.restoreTurn missing workId"))?;
            let entries = crate::canvas_turn_history::entries(thread_id, turn_id, work_id)?;
            if entries.is_empty() {
                return Err(err("This canvas change is no longer in history."));
            }
            if entries
                .iter()
                .any(|entry| entry.get("restorable").and_then(Value::as_bool) == Some(false))
            {
                return Err(err("This change is too old to restore."));
            }
            ensure_work_editable(work_id)?;
            let mut work = load_work(work_id)?;
            for entry in &entries {
                let page_id = entry.get("pageId").and_then(Value::as_str).unwrap_or("");
                if !work.pages.iter().any(|p| p.id == page_id) {
                    return Err(err(
                        "Cannot restore this canvas change because a page was deleted.",
                    ));
                }
            }
            for entry in &entries {
                let page_id = entry
                    .get("pageId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let before = entry
                    .get("before")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let Some(page) = work.pages.iter_mut().find(|p| p.id == page_id) else {
                    continue;
                };
                let mut frames: Vec<Value> = page
                    .frames
                    .iter()
                    .map(|f| serde_json::to_value(f).unwrap_or(Value::Null))
                    .collect();
                let mut returned: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for (id, before_frame) in &before {
                    let pos = frames
                        .iter()
                        .position(|f| f.get("id").and_then(Value::as_str) == Some(id.as_str()));
                    if before_frame.is_null() {
                        if let Some(pos) = pos {
                            frames.remove(pos);
                        }
                        continue;
                    }
                    let mut restored = before_frame.clone();
                    let existing_revision = pos
                        .and_then(|i| frames[i].get("revision"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let before_revision = restored
                        .get("revision")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    restored["revision"] = json!(before_revision.max(existing_revision) + 1);
                    match pos {
                        Some(i) => frames[i] = restored,
                        None => {
                            returned.insert(id.clone());
                            frames.push(restored);
                        }
                    }
                }
                let frame_order: Vec<String> = entry
                    .get("frameOrder")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .filter_map(|value| value.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                if !frame_order.is_empty() {
                    let reordered: std::collections::HashSet<String> = entry
                        .get("reorderedFrameIds")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    frames = restore_turn_frame_order(frames, &frame_order, &reordered, &returned);
                }
                let mut restored_frames = Vec::new();
                for f in frames {
                    match serde_json::from_value::<crate::design_canvas::DesignFrame>(f) {
                        Ok(frame) => restored_frames.push(frame),
                        Err(_) => return Err(err("canvas frame restore shape mismatch")),
                    }
                }
                page.frames = restored_frames;
                let kept: std::collections::HashSet<String> =
                    page.frames.iter().map(|frame| frame.id.clone()).collect();
                let mut comments: Vec<crate::design_canvas::DesignCommentThread> = page
                    .comment_threads
                    .iter()
                    .filter(|thread| {
                        thread
                            .frame_id
                            .as_deref()
                            .is_some_and(|frame_id| kept.contains(frame_id))
                    })
                    .cloned()
                    .collect();
                let mut comment_ids: std::collections::HashSet<String> =
                    comments.iter().map(|thread| thread.id.clone()).collect();
                let mut export_settings: std::collections::HashMap<String, Vec<Value>> =
                    page.export_settings.clone().unwrap_or_default();
                if let Some(metadata) = entry.get("deletedFrameMetadata").and_then(Value::as_object)
                {
                    for (frame_id, meta) in metadata {
                        if !kept.contains(frame_id) {
                            continue;
                        }
                        if let Some(list) = meta.get("comments").and_then(Value::as_array) {
                            for value in list {
                                if let Ok(thread) = serde_json::from_value::<
                                    crate::design_canvas::DesignCommentThread,
                                >(value.clone())
                                {
                                    if comment_ids.insert(thread.id.clone()) {
                                        comments.push(thread);
                                    }
                                }
                            }
                        }
                        if let Some(rows) = meta.get("exportSettings").and_then(Value::as_object) {
                            for (key, value) in rows {
                                if !export_settings.contains_key(key) {
                                    if let Some(list) = value.as_array() {
                                        export_settings.insert(key.clone(), list.clone());
                                    }
                                }
                            }
                        }
                    }
                }
                let mut dead_keys: Vec<String> = Vec::new();
                for key in export_settings.keys() {
                    let mut parts = key.split(':');
                    let _scope = parts.next();
                    let Some(frame_id) = parts.next() else {
                        continue;
                    };
                    if !before.contains_key(frame_id) {
                        continue;
                    }
                    let layer_id = parts.next();
                    let alive = match page.frames.iter().find(|frame| frame.id == frame_id) {
                        Some(frame) => match layer_id {
                            Some(layer) => frame.layers.nodes.iter().any(|node| node.id() == layer),
                            None => true,
                        },
                        None => false,
                    };
                    if !alive {
                        dead_keys.push(key.clone());
                    }
                }
                for key in dead_keys {
                    export_settings.remove(&key);
                }
                if export_settings.len() > 500 {
                    return Err(err(
                        "A canvas page keeps export settings for at most 500 layers.",
                    ));
                }
                page.comment_threads = comments;
                page.export_settings = if export_settings.is_empty() {
                    None
                } else {
                    Some(export_settings)
                };
            }
            save_work(&mut work)?;
            crate::canvas_turn_history::mark_restored(thread_id, turn_id, work_id)?;
            // Upstream publishes again after marking restored so turn cards refresh.
            design_canvas::publish_work_changed(&work, None);
            Ok(json!({"work": work}))
        }

        "canvas.copyAssets" => {
            let work_id = payload["workId"].as_str().ok_or_else(|| err("canvas.copyAssets missing workId"))?;
            let source = payload.get("source").ok_or_else(|| err("canvas.copyAssets missing source"))?;
            let mut work = load_editable_work(work_id)?;
            let mapped = copy_assets(&mut work, source)?;
            save_work(&mut work)?;
            Ok(json!({"work": work, "mapped": mapped}))
        }

        "canvas.addFont" => add_font_with(payload, |family| crate::canvas_fonts::download(family)),
        "canvas.getAsset" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.getAsset missing workId"))?;
            let asset_id = payload
                .get("assetId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.getAsset missing assetId"))?;
            let (work, inline) = design_canvas::load_work_with_assets(work_id)?;
            let asset = work
                .assets
                .iter()
                .find(|item| item.get("id").and_then(Value::as_str) == Some(asset_id))
                .ok_or_else(|| err("Canvas asset not found."))?;
            let sha = asset
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or_else(|| err("Canvas asset is unavailable."))?;
            let mime = asset.get("mimeType").and_then(Value::as_str).unwrap_or("");
            let bytes = match inline.get(sha) {
                Some(bytes) => bytes.clone(),
                None => crate::design_canvas::get_asset(sha)
                    .map_err(|_| err("Canvas asset is unavailable."))?,
            };
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(json!({
                "assetId": asset_id,
                "sha256": sha,
                "mimeType": mime,
                "data": encoded,
            }))
        }
        "canvas.putAsset" => {
            let work_id = payload
                .get("workId")
                .and_then(Value::as_str)
                .ok_or_else(|| err("canvas.putAsset missing workId"))?;
            let uploads = payload
                .get("assets")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| err("canvas.putAsset missing assets"))?;
            let mut work = load_editable_work(work_id)?;
            put_assets(&mut work, uploads)?;
            save_work(&mut work)?;
            Ok(json!({"work": work}))
        }
        _ => Err(err(format!("unknown canvas rpc {tag}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_home_path<F: FnOnce(std::path::PathBuf)>(f: F) {
        let _guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _guard2 = ENV_LOCK.lock().unwrap();
        let home = std::env::temp_dir().join(format!(
            "synara-canvas-rpc-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
            {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            }
        ));
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
            std::env::set_var("SYNARA_DESIGN_CANVAS", "1");
        }
        f(home.clone());
        unsafe {
            std::env::remove_var("SYNARA_DESIGN_CANVAS");
            std::env::remove_var("SYNARA_HOME");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    fn with_home<F: FnOnce()>(f: F) {
        with_home_path(|_| f());
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn work_event_for(rx: &mut tokio::sync::broadcast::Receiver<Value>, work_id: &str) -> Value {
        loop {
            match rx.try_recv() {
                Ok(event)
                    if event.get("scope").and_then(Value::as_str) == Some("work")
                        && event.get("workId").and_then(Value::as_str) == Some(work_id) =>
                {
                    return event;
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(error) => panic!("no work event for {work_id}: {error:?}"),
            }
        }
    }

    fn png_1x1() -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
            )
            .unwrap()
    }

    fn asset_upload(id: &str, name: &str, mime: &str, bytes: &[u8]) -> Value {
        json!({
            "id": id,
            "name": name,
            "mimeType": mime,
            "sizeBytes": bytes.len(),
            "data": b64(bytes),
        })
    }

    #[test]
    fn gate_refuses_without_dev_flag() {
        let _guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        unsafe {
            std::env::remove_var("SYNARA_DESIGN_CANVAS");
        }
        for (tag, payload) in [
            ("canvas.list", json!({})),
            ("canvas.fontCatalog", json!({})),
            ("canvas.addFont", json!({"workId": "w", "family": "Inter"})),
        ] {
            let out = handle(tag, &payload);
            assert!(
                out.unwrap_err().0.contains("PRO_REQUIRED"),
                "{tag} should require Pro"
            );
        }
    }

    #[test]
    fn create_list_get_update_delete_roundtrip() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "My board"})).unwrap();
            let id = created["work"]["id"].as_str().unwrap().to_string();
            let listed = handle("canvas.list", &json!({})).unwrap();
            assert_eq!(listed["works"].as_array().unwrap().len(), 1);
            let got = handle("canvas.get", &json!({"id": id})).unwrap();
            assert_eq!(got["work"]["title"], json!("My board"));
            handle("canvas.update", &json!({"id": id, "title": "Renamed"})).unwrap();
            let got = handle("canvas.get", &json!({"id": id})).unwrap();
            assert_eq!(got["work"]["title"], json!("Renamed"));
            handle("canvas.delete", &json!({"id": id})).unwrap();
            let listed = handle("canvas.list", &json!({})).unwrap();
            assert!(listed["works"].as_array().unwrap().is_empty());
        });
    }

    #[test]
    fn put_frame_then_edit_layers() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "T"})).unwrap();
            let id = created["work"]["id"].as_str().unwrap().to_string();
            let put = handle(
                "canvas.putFrame",
                &json!({
                    "workId": id,
                    "html": "<div style=\"color: red\"><p>hi</p></div>",
                    "title": "Login",
                    "width": 375,
                    "height": 600,
                }),
            )
            .unwrap();
            let frame_id = put["frame"]["id"].as_str().unwrap().to_string();
            assert_eq!(put["frame"]["revision"], json!(1));
            let edited = handle(
                "canvas.editLayers",
                &json!({
                    "workId": id,
                    "frameId": frame_id,
                    "mutationId": "m-rpc-1",
                    "operations": [{"type": "set_frame_styles", "styles": {"background": "#fff"}}],
                }),
            )
            .unwrap();
            assert_eq!(edited["revision"], json!(2));
            let list = handle("canvas.list", &json!({"includePreviews": true})).unwrap();
            let preview = &list["works"][0]["preview"];
            assert_eq!(preview["width"], 375);
            assert!(preview["style"].as_str().unwrap().contains("#fff"));
            assert!(!preview["layers"]["nodes"].as_array().unwrap().is_empty());
            let compact = handle("canvas.list", &json!({})).unwrap();
            assert!(compact["works"][0].get("preview").is_none());
        });
    }

    #[test]
    fn asset_roundtrip_through_rpc() {
        with_home_path(|home| {
            let created = handle("canvas.create", &json!({"title": "Assets"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let bytes = b"pngdata";
            let data = b64(bytes);
            let sha = crate::design_canvas::sha256_hex(bytes);
            let upload = json!({
                "id": "asset-1",
                "name": "  pixel.png  ",
                "mimeType": "image/png",
                "sizeBytes": 999_999,
                "data": data,
                "width": 2,
                "height": 3,
            });
            let put = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [upload.clone()]}),
            )
            .unwrap();
            let asset = &put["work"]["assets"][0];
            assert_eq!(asset["id"], json!("asset-1"));
            assert_eq!(asset["name"], json!("pixel.png"));
            assert_eq!(asset["sizeBytes"], json!(bytes.len()));
            assert_eq!(asset["sha256"], json!(sha));
            assert_eq!(asset["width"], json!(2));
            assert_eq!(asset["height"], json!(3));
            assert!(asset.get("data").is_none());

            let got = handle(
                "canvas.getAsset",
                &json!({"workId": work_id, "assetId": "asset-1"}),
            )
            .unwrap();
            assert_eq!(
                got,
                json!({
                    "assetId": "asset-1",
                    "sha256": sha,
                    "mimeType": "image/png",
                    "data": data,
                })
            );

            // Re-putting identical bytes is idempotent and keeps one asset file.
            let again = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [upload.clone()]}),
            )
            .unwrap();
            assert_eq!(again["work"]["assets"], put["work"]["assets"]);
            let asset_dir = home.join("userdata/design-canvases/assets");
            assert_eq!(
                std::fs::read_dir(&asset_dir).unwrap().count(),
                1,
                "one content-addressed file"
            );

            let mut other = upload.clone();
            other["data"] = json!(b64(b"other-bytes"));
            let conflict = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [other]}),
            )
            .unwrap_err();
            assert!(conflict.0.contains("Asset ID already exists"));
            assert!(
                !asset_dir
                    .join(crate::design_canvas::sha256_hex(b"other-bytes"))
                    .exists()
            );

            let missing = handle(
                "canvas.getAsset",
                &json!({"workId": work_id, "assetId": "missing"}),
            )
            .unwrap_err();
            assert_eq!(missing.0, "Canvas asset not found.");

            std::fs::remove_file(asset_dir.join(&sha)).unwrap();
            let unavailable = handle(
                "canvas.getAsset",
                &json!({"workId": work_id, "assetId": "asset-1"}),
            )
            .unwrap_err();
            assert_eq!(unavailable.0, "Canvas asset is unavailable.");
        });
    }

    #[test]
    fn asset_upload_validates_type_size_and_capacity() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Assets"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();

            let bad_mime = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [asset_upload("a1", "a.txt", "text/plain", b"hi")]}),
            )
            .unwrap_err();
            assert!(bad_mime.0.contains("mimeType"));

            let bad_id = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [asset_upload("-bad", "a.png", "image/png", b"hi")]}),
            )
            .unwrap_err();
            assert!(bad_id.0.contains("id out of bounds"));

            let bad_name = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [asset_upload("a1", "   ", "image/png", b"hi")]}),
            )
            .unwrap_err();
            assert!(bad_name.0.contains("name out of bounds"));

            let bad_base64 = handle(
                "canvas.putAsset",
                &json!({
                    "workId": work_id,
                    "assets": [{
                        "id": "a1", "name": "a.png", "mimeType": "image/png",
                        "sizeBytes": 1, "data": "not base64!!",
                    }],
                }),
            )
            .unwrap_err();
            assert!(bad_base64.0.contains("base64"));

            let huge = vec![0u8; design_canvas::DESIGN_CANVAS_MAX_ASSET_BYTES + 1];
            let too_big = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": [asset_upload("huge", "big.png", "image/png", &huge)]}),
            )
            .unwrap_err();
            assert!(too_big.0.contains("2 MiB"));

            let many: Vec<Value> = (0..=design_canvas::DESIGN_CANVAS_MAX_ASSETS)
                .map(|index| asset_upload(&format!("asset-{index}"), "tiny.png", "image/png", b"x"))
                .collect();
            let over_cap = handle(
                "canvas.putAsset",
                &json!({"workId": work_id, "assets": many}),
            )
            .unwrap_err();
            assert!(over_cap.0.contains("at most 192 assets"));

            let got = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert!(
                got["work"]["assets"]
                    .as_array()
                    .is_none_or(|assets| assets.is_empty())
            );
        });
    }

    #[test]
    fn import_image_validates_and_returns_asset_bytes() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Images"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let png = png_1x1();
            let data = b64(&png);
            let sha = crate::design_canvas::sha256_hex(&png);
            let imported = handle(
                "canvas.importImage",
                &json!({
                    "workId": work_id,
                    "assetId": "img-1",
                    "name": "  dot.png  ",
                    "mimeType": "image/png",
                    "data": data,
                }),
            )
            .unwrap();
            let asset = &imported["work"]["assets"][0];
            assert_eq!(asset["name"], json!("dot.png"));
            assert_eq!(asset["sizeBytes"], json!(png.len()));
            assert_eq!(asset["width"], json!(1));
            assert_eq!(asset["height"], json!(1));
            assert_eq!(asset["sha256"], json!(sha));
            let got = handle(
                "canvas.getAsset",
                &json!({"workId": work_id, "assetId": "img-1"}),
            )
            .unwrap();
            assert_eq!(got["data"], json!(data));
            assert_eq!(got["mimeType"], json!("image/png"));

            let empty_name = handle(
                "canvas.importImage",
                &json!({
                    "workId": work_id, "assetId": "img-2", "name": "  ",
                    "mimeType": "image/png", "data": data,
                }),
            )
            .unwrap_err();
            assert!(empty_name.0.contains("name out of bounds"));

            let bad_id = handle(
                "canvas.importImage",
                &json!({
                    "workId": work_id, "assetId": "-bad", "name": "a.png",
                    "mimeType": "image/png", "data": data,
                }),
            )
            .unwrap_err();
            assert!(bad_id.0.contains("assetId out of bounds"));

            let wrong_type = handle(
                "canvas.importImage",
                &json!({
                    "workId": work_id, "assetId": "img-3", "name": "a.jpg",
                    "mimeType": "image/jpeg", "data": data,
                }),
            )
            .unwrap_err();
            assert!(wrong_type.0.contains("not a valid PNG"));
        });
    }

    #[test]
    fn copy_assets_resolves_collisions_and_is_idempotent() {
        with_home(|| {
            let created_src = handle("canvas.create", &json!({"title": "Source"})).unwrap();
            let src_id = created_src["work"]["id"].as_str().unwrap().to_string();
            let created_dst = handle("canvas.create", &json!({"title": "Target"})).unwrap();
            let dst_id = created_dst["work"]["id"].as_str().unwrap().to_string();

            let original_image = b"original image";
            let other_image = b"other image";
            let original_font = b"original font";
            let other_font = b"other font";
            let font = json!({"family": "Example", "weight": "400", "style": "normal"});
            let mut source_image = asset_upload("photo", "photo.png", "image/png", original_image);
            let mut source_font = asset_upload("type", "Example", "font/woff2", original_font);
            source_font["font"] = font.clone();
            let mut target_image = asset_upload("photo", "photo.png", "image/png", other_image);
            let mut target_font = asset_upload("type", "Example", "font/woff2", other_font);
            target_font["font"] = font.clone();
            source_image["width"] = json!(1);
            handle(
                "canvas.putAsset",
                &json!({"workId": src_id, "assets": [source_image, source_font]}),
            )
            .unwrap();
            handle(
                "canvas.putAsset",
                &json!({"workId": dst_id, "assets": [target_image, target_font]}),
            )
            .unwrap();
            let source_hash = crate::design_canvas::sha256_hex(original_image);
            let font_hash = crate::design_canvas::sha256_hex(original_font);
            let input = json!({
                "workId": dst_id,
                "source": {
                    "workId": src_id,
                    "assets": [
                        {"id": "photo", "sha256": source_hash},
                        {"id": "type", "sha256": font_hash},
                    ],
                },
            });
            let mut paste = json!({
                "workId": dst_id, "pageId":created_dst["work"]["pages"][0]["id"],
                "source":input["source"], "removeFrameIds":[],
                "frames":[{"id":"pasted","title":"Image","x":0,"y":0,"width":80,"height":60,
                    "revision":0,"layers":{"roots":["image"],"nodes":[{"type":"element","id":"image",
                        "tag":"img","attributes":{"src":"synara-asset:photo"},"children":[]}]}}],
                "order":["unknown"]
            });
            assert!(handle("canvas.restoreFrames", &paste).is_err());
            let unchanged=load_work(&dst_id).unwrap();
            assert_eq!(unchanged.assets.len(),2);
            assert!(unchanged.pages[0].frames.is_empty());
            paste["order"]=json!(["pasted"]);
            let pasted=handle("canvas.restoreFrames",&paste).unwrap();
            let first = handle("canvas.copyAssets", &input).unwrap();
            let mapped = first["mapped"].as_array().unwrap();
            assert_eq!(mapped.len(), 2);
            let copied_image = &mapped[0]["destination"];
            assert_eq!(pasted["work"]["pages"][0]["frames"][0]["layers"]["nodes"][0]["attributes"]["src"],
                format!("synara-asset:{}",copied_image["id"].as_str().unwrap()));
            let copied_font = &mapped[1]["destination"];
            assert_ne!(copied_image["id"], json!("photo"));
            assert_eq!(
                first["work"]["assets"].as_array().unwrap().len(),
                4,
                "both collisions append copies"
            );
            assert_ne!(
                copied_font["font"]["family"],
                json!("Example"),
                "font family alias resolves collision"
            );
            let original = handle(
                "canvas.getAsset",
                &json!({"workId": dst_id, "assetId": "photo"}),
            )
            .unwrap();
            assert_eq!(original["data"], json!(b64(other_image)));
            let copied = handle(
                "canvas.getAsset",
                &json!({
                    "workId": dst_id,
                    "assetId": copied_image["id"].as_str().unwrap(),
                }),
            )
            .unwrap();
            assert_eq!(copied["data"], json!(b64(original_image)));
            let font_copy = handle(
                "canvas.getAsset",
                &json!({
                    "workId": dst_id,
                    "assetId": copied_font["id"].as_str().unwrap(),
                }),
            )
            .unwrap();
            assert_eq!(font_copy["data"], json!(b64(original_font)));

            let second = handle("canvas.copyAssets", &input).unwrap();
            assert_eq!(second["mapped"], first["mapped"]);
            assert_eq!(
                second["work"]["assets"].as_array().unwrap().len(),
                4,
                "repeating the copy adds nothing"
            );

            handle(
                "canvas.createFolder",
                &json!({"id": "folder-1", "title": "Folder"}),
            )
            .unwrap();
            let into_folder = handle(
                "canvas.copyAssets",
                &json!({
                    "workId": "folder-1",
                    "source": {"workId": src_id, "assets": [{"id": "photo", "sha256": source_hash}]},
                }),
            )
            .unwrap_err();
            assert!(into_folder.0.contains("folder, not a canvas"));
            let from_folder = handle(
                "canvas.copyAssets",
                &json!({
                    "workId": dst_id,
                    "source": {"workId": "folder-1", "assets": [{"id": "photo", "sha256": source_hash}]},
                }),
            )
            .unwrap_err();
            assert!(from_folder.0.contains("folder, not a canvas"));
        });
    }

    #[test]
    fn pages_keep_dividers_and_metadata_and_reject_partial_updates() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title":"Pages"})).unwrap();
            let work = &created["work"];
            let a = &work["pages"][0]["id"];
            let change = |ops: Value| handle("canvas.changePages", &json!({"workId":work["id"],"operations":ops}));
            let saved = change(json!([
                {"type":"create","id":"b","title":"B"},
                {"type":"set_icon","id":"b","icon":"phone"},
                {"type":"set_color","id":"b","color":"#00cc44"},
                {"type":"add_divider","id":"line","beforeId":a},
                {"type":"move","id":"b","beforeId":a},
                {"type":"rename","pageId":a,"title":"A"}
            ])).unwrap();
            assert_eq!(saved["work"]["pageDividers"][0]["beforePageId"],"b");
            assert_eq!(saved["work"]["pages"][0]["icon"],"phone");
            assert_eq!(saved["work"]["pages"][0]["color"],"#00cc44");
            assert_eq!(saved["work"]["pages"][1]["title"],"A");
            assert!(change(json!([{"type":"delete","id":"b"},{"type":"delete","id":a}])).is_err());
            assert!(change(json!([{"type":"move","id":a,"beforeId":"unknown"}])).is_err());
            assert!(change(json!([{"type":"set_color","id":"b","color":"bad"}])).is_err());
            let loaded=handle("canvas.get",&json!({"id":work["id"]})).unwrap();
            assert_eq!(loaded["work"]["pages"],saved["work"]["pages"]);
            let after=change(json!([{"type":"delete","id":"b"}])).unwrap();
            assert_eq!(&after["work"]["pageDividers"][0]["beforePageId"],a);
        });
    }

    #[test]
    fn restore_order_is_atomic_and_rejects_incomplete_permutations() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title":"Order"})).unwrap();
            let work = &created["work"];
            let mut request = json!({"workId":work["id"],"pageId":work["pages"][0]["id"],
                "frames":[],"removeFrameIds":[],"order":["b","a"]});
            for id in ["a","b"] {
                request["frames"].as_array_mut().unwrap().push(json!({"id":id,"title":id,
                    "width":100,"height":100,"revision":1,"x":0,"y":0,"layers":{"roots":[],"nodes":[]}}));
            }
            let result = handle("canvas.restoreFrames", &request).unwrap();
            assert_eq!(result["work"]["pages"][0]["frames"][0]["id"], "b");
            request["order"] = json!(["a","a"]);
            request["frames"][0]["x"] = json!(91);
            assert!(handle("canvas.restoreFrames", &request).is_err());
            let saved = handle("canvas.get",&json!({"id":work["id"]})).unwrap();
            assert_eq!(saved["work"]["pages"],result["work"]["pages"]);
        });
    }

    #[test]
    fn restore_frames_keeps_assets_and_publishes_page_detail() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Restore"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            let png = png_1x1();
            handle(
                "canvas.putAsset",
                &json!({
                    "workId": work_id,
                    "assets": [asset_upload("logo", "logo.png", "image/png", &png)],
                }),
            )
            .unwrap();
            let put = handle(
                "canvas.putFrame",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "html": "<div><img src=\"synara-asset:logo\"></div>",
                    "title": "Home", "width": 320, "height": 480,
                }),
            )
            .unwrap();
            let snapshot = put["frame"].clone();
            let frame_id = snapshot["id"].as_str().unwrap().to_string();
            handle(
                "canvas.layout",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "frames": [{"id": frame_id, "remove": true}],
                }),
            )
            .unwrap();
            let before_restore = handle("canvas.get", &json!({"id": work_id})).unwrap();
            let before_restore_at = before_restore["work"]["updatedAt"].clone();
            let mut rx = design_canvas::canvas_events().subscribe();
            let restored = handle(
                "canvas.restoreFrames",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "frames": [snapshot],
                    "removeFrameIds": [],
                }),
            )
            .unwrap();
            assert_eq!(
                restored["work"]["assets"].as_array().unwrap().len(),
                1,
                "restore keeps the work's assets"
            );
            let frame = &restored["work"]["pages"][0]["frames"][0];
            assert_eq!(frame["id"], json!(frame_id));
            assert_eq!(frame["revision"], json!(2));
            let event = work_event_for(&mut rx, &work_id);
            assert_eq!(event["pageId"], json!(page_id));
            assert_eq!(event["updatedAt"], restored["work"]["updatedAt"]);
            assert_eq!(event["previousUpdatedAt"], before_restore_at);

            let stale = handle("canvas.restoreFrames", &json!({
                "workId": work_id, "pageId": page_id, "frames": [],
                "removeFrameIds": [frame_id], "expectedUpdatedAt": before_restore_at
            })).unwrap_err();
            assert!(stale.0.contains("Canvas changed"));
            let mut other = snapshot.clone();
            other["id"] = json!("inserted");
            let ordered = handle("canvas.restoreFrames", &json!({
                "workId": work_id, "pageId": page_id, "frames": [other],
                "insertAt": 0, "removeFrameIds": [], "expectedUpdatedAt": restored["work"]["updatedAt"]
            })).unwrap();
            assert_eq!(ordered["work"]["pages"][0]["frames"][1]["id"], frame_id);

            let missing = handle(
                "canvas.restoreFrames",
                &json!({"workId": work_id, "pageId": page_id, "removeFrameIds": []}),
            )
            .unwrap_err();
            assert!(missing.0.contains("missing frames"));
        });
    }

    #[test]
    fn work_events_keep_updated_at_monotonic() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Order"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let mut rx = design_canvas::canvas_events().subscribe();
            let first = handle("canvas.update", &json!({"id": work_id, "title": "First"})).unwrap();
            let event1 = work_event_for(&mut rx, &work_id);
            assert_eq!(event1["previousUpdatedAt"], created["work"]["updatedAt"]);
            assert_eq!(event1["updatedAt"], first["work"]["updatedAt"]);
            let second =
                handle("canvas.update", &json!({"id": work_id, "title": "Second"})).unwrap();
            let event2 = work_event_for(&mut rx, &work_id);
            assert_eq!(event2["previousUpdatedAt"], first["work"]["updatedAt"]);
            assert_eq!(event2["updatedAt"], second["work"]["updatedAt"]);
            assert!(
                event2["updatedAt"].as_str().unwrap() > event1["updatedAt"].as_str().unwrap(),
                "rapid writes still advance updatedAt"
            );
        });
    }

    #[test]
    fn restore_turn_keeps_assets_and_restores_deleted_metadata() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Turn"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            let png = png_1x1();
            handle(
                "canvas.putAsset",
                &json!({
                    "workId": work_id,
                    "assets": [asset_upload("logo", "logo.png", "image/png", &png)],
                }),
            )
            .unwrap();
            for (id, title) in [("home", "Home"), ("detail", "Detail")] {
                handle(
                    "canvas.putFrame",
                    &json!({
                        "id": id,
                        "workId": work_id, "pageId": page_id,
                        "html": "<div>hello</div>",
                        "title": title, "width": 320, "height": 480,
                    }),
                )
                .unwrap();
            }
            handle(
                "canvas.layout",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "exportSettings": [{
                        "key": "frame:detail",
                        "entries": [{"format": "png", "scale": "2x", "suffix": "@2x"}],
                    }],
                }),
            )
            .unwrap();

            let before = crate::design_canvas::load_work(&work_id).unwrap();
            let mut after = before.clone();
            after.pages[0].frames.retain(|frame| frame.id != "detail");
            if let Some(settings) = after.pages[0].export_settings.as_mut() {
                settings.remove("frame:detail");
            }
            crate::canvas_turn_history::record("thread-1", "turn-1", &before, &after, &page_id)
                .unwrap();
            crate::design_canvas::save_work(&mut after).unwrap();

            let mut rx = design_canvas::canvas_events().subscribe();
            let restored = handle(
                "canvas.restoreTurn",
                &json!({"threadId": "thread-1", "turnId": "turn-1", "workId": work_id}),
            )
            .unwrap();
            let work = &restored["work"];
            assert_eq!(
                work["assets"].as_array().unwrap().len(),
                1,
                "restore keeps work assets"
            );
            let frames = work["pages"][0]["frames"].as_array().unwrap();
            assert_eq!(
                frames
                    .iter()
                    .map(|frame| frame["id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["home", "detail"]
            );
            assert!(
                work["pages"][0]["exportSettings"]
                    .get("frame:detail")
                    .is_some_and(Value::is_array)
            );
            let first = work_event_for(&mut rx, &work_id);
            assert_eq!(first["updatedAt"], work["updatedAt"]);
            let second = work_event_for(&mut rx, &work_id);
            assert_eq!(second["updatedAt"], work["updatedAt"]);
            assert!(second.get("previousUpdatedAt").is_none());
        });
    }

    #[test]
    fn restore_turn_unknown_history_is_refused() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Turn"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let error = handle(
                "canvas.restoreTurn",
                &json!({"threadId": "thread-1", "turnId": "missing", "workId": work_id}),
            )
            .unwrap_err();
            assert_eq!(error.0, "This canvas change is no longer in history.");
        });
    }

    #[test]
    fn layout_moves_frames_together_and_rejects_stale_positions() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Group"})).unwrap();
            let work = &created["work"]["id"];
            let page = &created["work"]["pages"][0]["id"];
            let add = |title: &str| {
                handle("canvas.putFrame", &json!({
                    "workId":work, "pageId":page, "title":title,
                    "html":"<div>hello</div>", "width":100, "height":100,
                })).unwrap()["frame"]["id"].clone()
            };
            let a = add("A");
            let b = add("B");
            let read = || handle("canvas.get", &json!({"id":work})).unwrap()["work"].clone();
            let mut payload = json!({
                "workId":work, "pageId":page, "expectedUpdatedAt":read()["updatedAt"],
                "frames":[{"id":a,"x":-12.0,"y":5.0},{"id":b,"x":150.0,"y":5.0}]
            });
            handle("canvas.layout", &payload).unwrap();
            let saved = read();
            let frames = &saved["pages"][0]["frames"];
            assert_eq!(frames[0]["x"], json!(-12.0));
            assert_eq!(frames[1]["x"], json!(150.0));
            payload["frames"][0]["x"] = json!(90.0);
            assert!(handle("canvas.layout", &payload).is_err());
            assert_eq!(read(), saved);

            // Two editors submit different layouts based on the same snapshot.
            payload["expectedUpdatedAt"] = saved["updatedAt"].clone();
            let mut other = payload.clone();
            other["frames"][0]["x"] = json!(-10.0);
            other["frames"][1]["x"] = json!(50.0);
            let accepted = std::thread::scope(|scope| {
                let first = scope.spawn(|| handle("canvas.layout", &payload).is_ok());
                let second = scope.spawn(|| handle("canvas.layout", &other).is_ok());
                (first.join().unwrap(), second.join().unwrap())
            });
            assert_ne!(accepted.0, accepted.1);
            let winner = if accepted.0 { payload } else { other };
            let result = read();
            for i in 0..2 {
                assert_eq!(result["pages"][0]["frames"][i]["x"], winner["frames"][i]["x"]);
            }
        });
    }

    #[test]
    fn layout_patches_frames_through_rpc() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Layout"})).unwrap();
            let id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            let put = handle(
                "canvas.putFrame",
                &json!({
                    "workId": id,
                    "pageId": page_id,
                    "html": "<div>hello</div>",
                    "frame": {
                        "title": "One", "x": 0, "y": 0, "width": 320, "height": 480,
                    },
                }),
            )
            .unwrap();
            let frame_id = put["frame"]["id"].as_str().unwrap().to_string();
            let out = handle(
                "canvas.layout",
                &json!({
                    "workId": id,
                    "pageId": page_id,
                    "viewport": {"x": 10.0, "y": 20.0, "zoom": 1.5},
                    "frames": [{"id": frame_id, "x": 40.0, "y": 50.0, "width": 400, "hidden": true}],
                }),
            )
            .unwrap();
            let page = &out["work"]["pages"][0];
            assert_eq!(page["viewport"]["x"], json!(10.0));
            let frame = &page["frames"][0];
            assert_eq!(frame["x"], json!(40.0));
            assert_eq!(frame["width"], json!(400));
            assert_eq!(frame["hidden"], json!(true));
            assert_eq!(frame["revision"], json!(2));
            let out2 = handle(
                "canvas.layout",
                &json!({
                    "workId": id,
                    "pageId": page_id,
                    "frames": [{"id": frame_id, "remove": true}],
                }),
            )
            .unwrap();
            assert_eq!(
                out2["work"]["pages"][0]["frames"].as_array().unwrap().len(),
                0
            );
            let dup = handle(
                "canvas.layout",
                &json!({
                    "workId": id,
                    "pageId": page_id,
                    "order": ["missing", "missing"],
                }),
            );
            assert!(dup.is_err());
        });
    }

    #[test]
    fn comment_operations_through_rpc() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "C"})).unwrap();
            let id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            let put = handle(
                "canvas.putFrame",
                &json!({
                    "workId": id, "pageId": page_id,
                    "html": "<div>hello</div>",
                    "frame": {"title": "F", "x": 0, "y": 0, "width": 320, "height": 480},
                }),
            )
            .unwrap();
            let frame_id = put["frame"]["id"].as_str().unwrap().to_string();
            let out = handle(
                "canvas.changeComments",
                &json!({
                    "workId": id, "pageId": page_id,
                    "operation": {
                        "type": "create", "threadId": "t-1", "messageId": "m-1",
                        "frameId": frame_id, "layerId": null, "x": 5.0, "y": 6.0,
                        "text": "first",
                    },
                }),
            )
            .unwrap();
            let thread = &out["work"]["pages"][0]["commentThreads"][0];
            assert_eq!(thread["status"], json!("open"));
            assert_eq!(thread["messages"][0]["text"], json!("first"));
            // replaying the same create is a no-op
            let replay = handle(
                "canvas.changeComments",
                &json!({
                    "workId": id, "pageId": page_id,
                    "operation": {
                        "type": "create", "threadId": "t-1", "messageId": "m-1",
                        "frameId": frame_id, "layerId": null, "x": 5.0, "y": 6.0,
                        "text": "first",
                    },
                }),
            )
            .unwrap();
            assert_eq!(
                replay["work"]["pages"][0]["commentThreads"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            let replied = handle(
                "canvas.changeComments",
                &json!({
                    "workId": id, "pageId": page_id,
                    "operation": {"type": "reply", "threadId": "t-1", "messageId": "m-2", "text": "second"},
                }),
            )
            .unwrap();
            assert_eq!(
                replied["work"]["pages"][0]["commentThreads"][0]["messages"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            // deleting the first message is refused
            let bad = handle(
                "canvas.changeComments",
                &json!({
                    "workId": id, "pageId": page_id,
                    "operation": {"type": "delete_message", "threadId": "t-1", "messageId": "m-1"},
                }),
            );
            assert!(bad.is_err());
            let resolved = handle(
                "canvas.changeComments",
                &json!({
                    "workId": id, "pageId": page_id,
                    "operation": {"type": "set_status", "threadId": "t-1", "status": "resolved"},
                }),
            )
            .unwrap();
            assert_eq!(
                resolved["work"]["pages"][0]["commentThreads"][0]["status"],
                json!("resolved")
            );
            let deleted = handle(
                "canvas.changeComments",
                &json!({
                    "workId": id, "pageId": page_id,
                    "operation": {"type": "delete", "threadId": "t-1"},
                }),
            )
            .unwrap();
            assert_eq!(
                deleted["work"]["pages"][0]["commentThreads"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );
        });
    }

    #[test]
    fn copy_assets_clones_into_target_work() {
        with_home(|| {
            // source work with one image asset
            let mut source = empty_work("work-src-copy", "Source");
            let png: Vec<u8> = png_1x1();
            let hash = crate::design_canvas::put_asset(&png).unwrap();
            source.assets = vec![json!({
                "id": "asset-1",
                "name": "dot.png",
                "mimeType": "image/png",
                "sizeBytes": png.len(),
                "sha256": hash,
            })];
            save_work(&mut source).unwrap();
            let mut target = empty_work("work-dst-copy", "Target");
            save_work(&mut target).unwrap();

            let input = json!({
                "workId": "work-dst-copy",
                "source": {"workId": "work-src-copy", "assets": [{"id": "asset-1", "sha256": hash}]},
            });
            let out = handle("canvas.copyAssets", &input).unwrap();
            let mapped = out.get("mapped").and_then(Value::as_array).unwrap();
            assert_eq!(mapped.len(), 1);
            let work = out.get("work").unwrap();
            assert_eq!(
                work.get("assets").and_then(Value::as_array).unwrap().len(),
                1
            );
            let again = handle("canvas.copyAssets", &input).unwrap();
            assert_eq!(again["mapped"], out["mapped"]);
            assert_eq!(again["work"]["assets"].as_array().unwrap().len(), 1);

            // unknown asset refuses
            let bad = handle(
                "canvas.copyAssets",
                &json!({
                    "workId": "work-dst-copy",
                    "source": {"workId": "work-src-copy", "assets": [{"id": "missing", "sha256": hash}]},
                }),
            );
            assert!(bad.unwrap_err().0.contains("unavailable"));
        });
    }

    #[test]
    fn font_catalog_reads_fresh_cache_without_network() {
        with_home_path(|home| {
            let dir = home.join("userdata").join("design-canvases").join("fonts");
            std::fs::create_dir_all(&dir).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            let file = json!({
                "version": 1,
                "fetchedAt": now,
                "families": [{
                    "family": "Inter",
                    "category": "Sans Serif",
                    "axis": {"min": 100, "max": 900},
                    "upright": [100, 900],
                    "italic": [100, 900]
                }]
            });
            std::fs::write(dir.join("catalog.json"), file.to_string()).unwrap();
            let out = handle("canvas.fontCatalog", &json!({})).unwrap();
            assert_eq!(out["available"], json!(true));
            assert_eq!(
                out["families"],
                json!([{
                    "family": "Inter",
                    "category": "Sans Serif",
                    "weights": [100, 900],
                    "italic": true,
                    "variable": true
                }])
            );
        });
    }

    #[test]
    fn add_font_with_validates_and_appends_idempotently() {
        with_home_path(|home| {
            let created = handle("canvas.create", &json!({"title": "Fonts"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let bytes = b"woff2-test-bytes".to_vec();
            use base64::Engine;
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let hash = crate::design_canvas::sha256_hex(&bytes);
            let upload = json!({
                "id": "font_inter_400_normal_latin",
                "name": "Inter",
                "mimeType": "font/woff2",
                "sizeBytes": bytes.len(),
                "data": data,
                "font": {"family": "Inter", "weight": "400", "style": "normal"},
            });
            let payload = json!({"workId": work_id, "family": "Inter"});
            let first = add_font_with(&payload, |_| Ok(vec![upload.clone()])).unwrap();
            let assets = first["work"]["assets"].as_array().unwrap();
            assert_eq!(assets.len(), 1);
            assert_eq!(assets[0]["id"], json!("font_inter_400_normal_latin"));
            assert_eq!(assets[0]["sha256"], json!(hash));
            assert_eq!(assets[0]["sizeBytes"], json!(bytes.len()));
            assert!(assets[0].get("data").is_none());
            assert_eq!(crate::design_canvas::get_asset(&hash).unwrap(), bytes);

            let second = add_font_with(&payload, |_| Ok(vec![upload.clone()])).unwrap();
            assert_eq!(second["work"]["assets"], first["work"]["assets"]);
            let got = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(got["work"]["assets"].as_array().unwrap().len(), 1);

            let other_bytes = b"different-font-bytes".to_vec();
            let other_data = base64::engine::general_purpose::STANDARD.encode(&other_bytes);
            let other_hash = crate::design_canvas::sha256_hex(&other_bytes);
            let mut different = upload.clone();
            different["data"] = json!(other_data);
            let error = add_font_with(&payload, |_| Ok(vec![different])).unwrap_err();
            assert!(error.0.contains("Asset ID already exists"));
            assert!(crate::design_canvas::get_asset(&other_hash).is_err());

            let missing =
                add_font_with(&json!({"workId": work_id}), |_| Ok(Vec::new())).unwrap_err();
            assert!(missing.0.contains("missing family"));
            let empty = add_font_with(
                &json!({"workId": work_id, "family": ""}),
                |_| Ok(Vec::new()),
            )
            .unwrap_err();
            assert!(empty.0.contains("out of bounds"));
            let too_long = "x".repeat(121);
            let long_error = add_font_with(&json!({"workId": work_id, "family": too_long}), |_| {
                Ok(Vec::new())
            })
            .unwrap_err();
            assert!(long_error.0.contains("out of bounds"));

            let production_missing =
                handle("canvas.addFont", &json!({"workId": work_id})).unwrap_err();
            assert!(production_missing.0.contains("missing family"));
            let production_empty =
                handle("canvas.addFont", &json!({"workId": work_id, "family": ""})).unwrap_err();
            assert!(production_empty.0.contains("out of bounds"));

            let uploaded_dir = home.join("userdata").join("design-canvases").join("assets");
            let mut entries: Vec<String> = std::fs::read_dir(&uploaded_dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect();
            entries.sort();
            assert_eq!(entries, vec![hash]);
        });
    }

    #[test]
    fn deferred_methods_refuse_stably() {
        with_home(|| {
            for method in ["canvas.subscribe"] {
                let out = handle(method, &json!({}));
                assert!(
                    out.unwrap_err().0.contains("not implemented"),
                    "{method} should refuse"
                );
            }
        });
    }

    fn work_file_path(home: &std::path::Path, work_id: &str) -> std::path::PathBuf {
        home.join("userdata")
            .join("design-canvases")
            .join("library")
            .join(format!(
                "{}.json",
                crate::design_canvas::sha256_hex(work_id.as_bytes())
            ))
    }

    #[test]
    fn archived_work_rejects_edits_and_unarchive_restores_editing() {
        with_home_path(|home| {
            let created = handle("canvas.create", &json!({"title": "Archive"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            handle(
                "canvas.putFrame",
                &json!({
                    "id": "f1",
                    "workId": work_id,
                    "pageId": page_id,
                    "html": "<div>hello</div>",
                    "title": "Frame",
                    "width": 320,
                    "height": 480,
                }),
            )
            .unwrap();

            let archived =
                handle("canvas.update", &json!({"id": work_id, "archived": true})).unwrap();
            assert_eq!(archived["work"]["archived"], json!(true));
            assert!(archived["work"].get("readOnly").is_none());
            let loaded = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(loaded["work"]["readOnly"], json!(true));
            let file_before = std::fs::read(work_file_path(&home, &work_id)).unwrap();

            let cases = [
                (
                    "canvas.putFrame",
                    json!({
                        "workId": work_id, "pageId": page_id,
                        "id": "f2", "html": "<div>changed</div>",
                        "title": "Second", "width": 320, "height": 480,
                    }),
                ),
                (
                    "canvas.layout",
                    json!({
                        "workId": work_id, "pageId": page_id,
                        "frames": [{"id": "f1", "width": 400}],
                    }),
                ),
                (
                    "canvas.changePages",
                    json!({
                        "workId": work_id,
                        "operations": [{"type": "rename", "pageId": page_id, "title": "Renamed"}],
                    }),
                ),
                (
                    "canvas.putAsset",
                    json!({
                        "workId": work_id,
                        "assets": [asset_upload("asset-1", "a.png", "image/png", b"bytes")],
                    }),
                ),
                (
                    "canvas.changeComments",
                    json!({
                        "workId": work_id, "pageId": page_id,
                        "operation": {
                            "type": "create", "threadId": "t1", "messageId": "m1",
                            "frameId": "f1", "layerId": null, "x": 0.0, "y": 0.0,
                            "text": "hi",
                        },
                    }),
                ),
            ];
            for (tag, payload) in cases {
                let error = handle(tag, &payload).unwrap_err();
                assert_eq!(
                    error.0, "Restore this canvas from Archive before editing.",
                    "{tag} must refuse archived edits"
                );
            }
            let cover = handle(
                "canvas.update",
                &json!({"id": work_id, "coverFrameId": "f1"}),
            )
            .unwrap_err();
            assert_eq!(cover.0, "Restore this canvas from Archive before editing.");
            assert_eq!(
                std::fs::read(work_file_path(&home, &work_id)).unwrap(),
                file_before,
                "refused edits leave the document unchanged"
            );
            let still = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(still["work"]["pages"][0]["frames"][0]["width"], json!(320));
            assert_eq!(still["work"]["pages"][0]["title"], json!("Page 1"));

            let restored =
                handle("canvas.update", &json!({"id": work_id, "archived": false})).unwrap();
            assert!(restored["work"].get("readOnly").is_none());
            let loaded = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(loaded["work"]["readOnly"], json!(false));
            let edited = handle(
                "canvas.layout",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "frames": [{"id": "f1", "width": 400}],
                }),
            )
            .unwrap();
            assert_eq!(edited["work"]["pages"][0]["frames"][0]["width"], json!(400));
        });
    }

    #[test]
    fn canvas_creation_keeps_unicode_title_project_and_blank_drawn_frame() {
        with_home(|| {
            let name = "é".repeat(120);
            assert!(handle("canvas.create", &json!({"title": " " })).is_err());
            assert!(handle("canvas.create", &json!({"title": "é".repeat(121) })).is_err());
            handle("canvas.createFolder", &json!({"title": name, "id": "design"})).unwrap();
            let created = handle(
                "canvas.create",
                &json!({"title": name, "projectId": "app", "folderId": "design"}),
            ).unwrap();
            let work = &created["work"];
            assert_eq!(work["title"], name);
            assert_eq!(work["pages"][0]["frames"], json!([]));
            handle("canvas.putFrame", &json!({
                "title": "Frame 1", "workId": work["id"], "pageId": work["pages"][0]["id"],
                "x": -186, "y": -224, "width": 289, "height": 214, "html": "",
                "style": "background:#ffffff"
            })).unwrap();
            let loaded = handle("canvas.get", &json!({"id": work["id"]})).unwrap();
            assert_eq!(loaded["work"]["projectId"], "app");
            assert_eq!(loaded["work"]["folderId"], "design");
            let frame = &loaded["work"]["pages"][0]["frames"][0];
            assert_eq!(frame["width"], 289);
            assert_eq!(frame["layers"]["nodes"], json!([]));
            let cover = |id: &Value| handle("canvas.update", &json!({"id":work["id"],"coverFrameId":id}));
            assert_eq!(cover(&frame["id"]).unwrap()["summary"]["coverFrameId"], frame["id"]);
            let other = handle("canvas.putFrame", &json!({
                "workId":work["id"],"width":152,"height":90,"title":"Cover","html":"<p>Two</p>"
            })).unwrap();
            let preview_width = || handle("canvas.list", &json!({"includePreviews": true}))
                .unwrap()["works"][0]["preview"]["width"].clone();
            assert_eq!(preview_width(), 289);
            cover(&other["frame"]["id"]).unwrap();
            assert_eq!(preview_width(), 152);
            assert!(cover(&json!("missing")).is_err());
            assert!(cover(&Value::Null).unwrap()["summary"]["coverFrameId"].is_null());
            assert_eq!(preview_width(), 289);
        });
    }

    #[test]
    fn folder_ancestry_archive_guards_and_move_constraints() {
        with_home(|| {
            handle(
                "canvas.createFolder",
                &json!({"id": "outer", "title": "Outer"}),
            )
            .unwrap();
            handle(
                "canvas.createFolder",
                &json!({"id": "inner", "title": "Inner", "folderId": "outer"}),
            )
            .unwrap();
            let created = handle(
                "canvas.create",
                &json!({"title": "Nested", "folderId": "inner"}),
            )
            .unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            assert_eq!(created["work"]["folderId"], json!("inner"));
            let listing = handle("canvas.list", &json!({})).unwrap();
            assert_eq!(listing["works"][0]["folderId"], "inner");
            let assigned = handle("canvas.update", &json!({"id":work_id, "projectId":"p1"})).unwrap();
            assert_eq!(assigned["summary"]["projectId"], "p1");
            let standalone = handle("canvas.update", &json!({"id":work_id,"projectId":null})).unwrap();
            assert!(standalone["summary"]["projectId"].is_null());
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            handle(
                "canvas.putFrame",
                &json!({
                    "id": "f1",
                    "workId": work_id,
                    "pageId": page_id,
                    "html": "<div>nested</div>",
                    "title": "Nested",
                    "width": 320,
                    "height": 480,
                }),
            )
            .unwrap();
            let loaded = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(loaded["work"]["readOnly"], json!(false));

            for (id, folder, expected) in [
                ("outer", "inner", "A folder cannot be moved inside itself."),
                ("outer", "outer", "A folder cannot be moved inside itself."),
                (
                    work_id.as_str(),
                    "missing",
                    "Destination folder is unavailable.",
                ),
            ] {
                let error =
                    handle("canvas.update", &json!({"id": id, "folderId": folder})).unwrap_err();
                assert_eq!(error.0, expected);
            }

            let archived =
                handle("canvas.update", &json!({"id": "outer", "archived": true})).unwrap();
            assert!(archived["folder"]["archivedAt"].is_string());
            let loaded = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(loaded["work"]["readOnly"], json!(true));
            let edit = handle(
                "canvas.layout",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "frames": [{"id": "f1", "width": 400}],
                }),
            )
            .unwrap_err();
            assert_eq!(edit.0, "Restore this canvas from Archive before editing.");

            let listed = handle("canvas.list", &json!({})).unwrap();
            assert!(listed["works"].as_array().unwrap().is_empty());
            assert!(listed["folders"].as_array().unwrap().is_empty());
            let archived_list = handle("canvas.list", &json!({"includeArchived": true})).unwrap();
            assert_eq!(archived_list["works"].as_array().unwrap().len(), 1);
            let mut folder_ids: Vec<String> = archived_list["folders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|folder| folder["id"].as_str().unwrap().to_string())
                .collect();
            folder_ids.sort();
            assert_eq!(folder_ids, vec!["inner", "outer"]);

            let late = handle(
                "canvas.create",
                &json!({"title": "Late", "folderId": "inner"}),
            )
            .unwrap_err();
            assert_eq!(late.0, "Destination folder is unavailable.");
            let move_into = handle(
                "canvas.update",
                &json!({"id": work_id, "folderId": "inner"}),
            )
            .unwrap_err();
            assert_eq!(move_into.0, "Destination folder is unavailable.");

            let copy = handle("canvas.duplicate", &json!({"id": work_id})).unwrap();
            assert!(copy["work"].get("folderId").is_none());
            assert!(copy["work"].get("readOnly").is_none());
            assert!(copy["work"].get("archived").is_none());
            assert_eq!(copy["summary"]["archived"], json!(false));

            let restored =
                handle("canvas.update", &json!({"id": "outer", "archived": false})).unwrap();
            assert!(restored["folder"].get("archivedAt").is_none());
            let loaded = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(loaded["work"]["readOnly"], json!(false));
            handle(
                "canvas.layout",
                &json!({
                    "workId": work_id, "pageId": page_id,
                    "frames": [{"id": "f1", "width": 400}],
                }),
            )
            .unwrap();
            let listed = handle("canvas.list", &json!({})).unwrap();
            assert_eq!(
                listed["works"].as_array().unwrap().len(),
                2,
                "the restored work and its detached duplicate list at the root"
            );
            assert_eq!(listed["folders"].as_array().unwrap().len(), 2);
        });
    }

    #[test]
    fn concurrent_mutations_serialize_and_publish_in_order() {
        with_home(|| {
            let created = handle("canvas.create", &json!({"title": "Concurrent"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            for index in 0..8 {
                handle(
                    "canvas.putFrame",
                    &json!({
                        "id": format!("f{index}"),
                        "workId": work_id,
                        "pageId": page_id,
                        "html": "<div>hi</div>",
                        "title": format!("Frame {index}"),
                        "width": 320,
                        "height": 480,
                    }),
                )
                .unwrap();
            }
            let before = handle("canvas.get", &json!({"id": work_id})).unwrap();
            let before_updated = before["work"]["updatedAt"].as_str().unwrap().to_string();
            let mut rx = design_canvas::canvas_events().subscribe();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let mut threads = Vec::new();
            for index in 0..8 {
                let work_id = work_id.clone();
                let page_id = page_id.clone();
                let barrier = barrier.clone();
                threads.push(std::thread::spawn(move || {
                    barrier.wait();
                    handle(
                        "canvas.layout",
                        &json!({
                            "workId": work_id,
                            "pageId": page_id,
                            "frames": [{
                                "id": format!("f{index}"),
                                "width": 400 + index as i64,
                            }],
                        }),
                    )
                }));
            }
            for thread in threads {
                thread.join().unwrap().unwrap();
            }
            let after = handle("canvas.get", &json!({"id": work_id})).unwrap();
            let frames = after["work"]["pages"][0]["frames"].as_array().unwrap();
            for index in 0..8 {
                let frame = frames
                    .iter()
                    .find(|frame| frame["id"] == json!(format!("f{index}")))
                    .unwrap();
                assert_eq!(
                    frame["width"],
                    json!(400 + index as i64),
                    "each queued mutation survives"
                );
                assert_eq!(frame["revision"], json!(2));
            }
            let mut previous = before_updated;
            let mut last_updated = None;
            for _ in 0..8 {
                let event = work_event_for(&mut rx, &work_id);
                assert_eq!(event["previousUpdatedAt"], json!(previous));
                let updated = event["updatedAt"].as_str().unwrap().to_string();
                assert!(updated > previous, "events publish in commit order");
                previous = updated.clone();
                last_updated = Some(updated);
            }
            assert_eq!(after["work"]["updatedAt"].as_str(), last_updated.as_deref());
        });
    }

    #[test]
    fn archive_and_edit_serialize_without_losing_archive_state() {
        with_home(|| {
            for attempt in 0..4 {
                let created = handle(
                    "canvas.create",
                    &json!({"title": format!("Race {attempt}")}),
                )
                .unwrap();
                let work_id = created["work"]["id"].as_str().unwrap().to_string();
                let page_id = created["work"]["pages"][0]["id"]
                    .as_str()
                    .unwrap()
                    .to_string();
                handle(
                    "canvas.putFrame",
                    &json!({
                        "id": "f1",
                        "workId": work_id,
                        "pageId": page_id,
                        "html": "<div>race</div>",
                        "title": "Race",
                        "width": 320,
                        "height": 480,
                    }),
                )
                .unwrap();
                let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
                let archive = {
                    let work_id = work_id.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        handle("canvas.update", &json!({"id": work_id, "archived": true}))
                    })
                };
                let edit = {
                    let work_id = work_id.clone();
                    let page_id = page_id.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        handle(
                            "canvas.layout",
                            &json!({
                                "workId": work_id,
                                "pageId": page_id,
                                "frames": [{"id": "f1", "width": 400}],
                            }),
                        )
                    })
                };
                archive.join().unwrap().unwrap();
                let edit_result = edit.join().unwrap();
                let after = handle("canvas.get", &json!({"id": work_id})).unwrap();
                assert_eq!(after["work"]["archived"], json!(true));
                assert_eq!(after["work"]["readOnly"], json!(true));
                let frame = &after["work"]["pages"][0]["frames"][0];
                match edit_result {
                    Ok(_) => {
                        assert_eq!(frame["width"], json!(400));
                        assert_eq!(frame["revision"], json!(2));
                    }
                    Err(error) => {
                        assert_eq!(error.0, "Restore this canvas from Archive before editing.");
                        assert_eq!(frame["width"], json!(320));
                        assert_eq!(frame["revision"], json!(1));
                    }
                }
            }
        });
    }

    #[test]
    fn failed_validation_leaves_document_and_events_untouched() {
        with_home_path(|home| {
            let created = handle("canvas.create", &json!({"title": "Atomic"})).unwrap();
            let work_id = created["work"]["id"].as_str().unwrap().to_string();
            let page_id = created["work"]["pages"][0]["id"]
                .as_str()
                .unwrap()
                .to_string();
            handle(
                "canvas.putFrame",
                &json!({
                    "id": "f1",
                    "workId": work_id,
                    "pageId": page_id,
                    "html": "<div>atomic</div>",
                    "title": "Frame",
                    "width": 320,
                    "height": 480,
                }),
            )
            .unwrap();
            let path = work_file_path(&home, &work_id);
            let bytes_before = std::fs::read(&path).unwrap();
            let before = handle("canvas.get", &json!({"id": work_id})).unwrap();
            let before_updated = before["work"]["updatedAt"].clone();
            let mut rx = design_canvas::canvas_events().subscribe();

            let error = handle(
                "canvas.layout",
                &json!({
                    "workId": work_id,
                    "pageId": page_id,
                    "viewport": {"x": 9.0, "y": 9.0, "zoom": 2.0},
                    "order": ["f1", "f1"],
                }),
            )
            .unwrap_err();
            assert!(error.0.contains("Duplicate frame ID"));
            assert_eq!(std::fs::read(&path).unwrap(), bytes_before);
            assert_eq!(
                handle("canvas.get", &json!({"id": work_id})).unwrap()["work"]["updatedAt"],
                before_updated
            );
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));

            let error = handle(
                "canvas.update",
                &json!({
                    "id": work_id,
                    "title": "Should not persist",
                    "folderId": "missing",
                }),
            )
            .unwrap_err();
            assert_eq!(error.0, "Destination folder is unavailable.");
            assert_eq!(std::fs::read(&path).unwrap(), bytes_before);
            let still = handle("canvas.get", &json!({"id": work_id})).unwrap();
            assert_eq!(still["work"]["title"], json!("Atomic"));
            assert_eq!(still["work"]["updatedAt"], before_updated);

            handle(
                "canvas.putAsset",
                &json!({
                    "workId": work_id,
                    "assets": [asset_upload("a1", "a.png", "image/png", b"bytes")],
                }),
            )
            .unwrap();
            let _ = work_event_for(&mut rx, &work_id);
            let bytes_after_asset = std::fs::read(&path).unwrap();
            let new_hash = crate::design_canvas::sha256_hex(b"new bytes");
            let asset_dir = home.join("userdata").join("design-canvases").join("assets");
            let error = handle(
                "canvas.putAsset",
                &json!({
                    "workId": work_id,
                    "assets": [
                        asset_upload("new-asset", "new.png", "image/png", b"new bytes"),
                        asset_upload("a1", "a.png", "image/png", b"conflicting bytes"),
                    ],
                }),
            )
            .unwrap_err();
            assert!(error.0.contains("Asset ID already exists"));
            assert_eq!(std::fs::read(&path).unwrap(), bytes_after_asset);
            assert!(!asset_dir.join(&new_hash).exists());
            assert!(matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
        });
    }
}
