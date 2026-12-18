//! Synara Design canvas document model, port of upstream #2345 contracts
//! (`packages/contracts/src/designCanvas.ts`) and the library store
//! persistence layout. A work is a JSON document per app data home under
//! `design-canvases/library/<sha256(id)>.json`; asset bytes are
//! content-addressed under `design-canvases/assets/<sha256>`.
//!
//! The layer forest is the stored truth: element layers carry their tag,
//! attributes (including the inline `style`) and child IDs; text layers
//! carry their text. HTML/CSS import lives in `design_canvas_html`.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::acp_runner::err;
use crate::todo::{WsErr, iso_from_ms};

pub const DESIGN_CANVAS_MAX_FRAMES: usize = 48;
pub const DESIGN_CANVAS_MAX_SOURCE_BYTES: usize = 192 * 1024;
pub const DESIGN_CANVAS_MAX_ASSETS: usize = 192;
pub const DESIGN_CANVAS_MAX_ASSET_BYTES: usize = 2_097_152;
pub const DESIGN_CANVAS_MAX_WORK_BYTES: usize = 8 * 1024 * 1024;
pub const DESIGN_CANVAS_MAX_LAYERS: usize = 3000;
pub use crate::design_canvas_code::DESIGN_CANVAS_MAX_DEPTH;
pub const DESIGN_CANVAS_MAX_SVG_LAYERS: usize = 1000;
pub const DESIGN_FRAME_MIN_SIZE: i64 = 16;
pub const DESIGN_FRAME_MAX_WIDTH: i64 = 4096;
pub const DESIGN_FRAME_MAX_HEIGHT: i64 = 16384;
pub const DESIGN_CANVAS_MIN_ZOOM: f64 = 0.05;
pub const DESIGN_CANVAS_MAX_ZOOM: f64 = 8.0;
const FRAME_STYLE_MAX_BYTES: usize = 16 * 1024;
const TAG_MAX_LEN: usize = 32;
const TITLE_MAX_LEN: usize = 120;
const ASSET_DATA_MAX_LEN: usize = 2_796_204;
const FONT_UNICODE_RANGE_MAX_LEN: usize = 2000;

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn valid_asset_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_asset_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "font/woff2"
    )
}

fn valid_font_weight(weight: &str) -> bool {
    let b = weight.as_bytes();
    if b.len() == 3 {
        return b.iter().all(u8::is_ascii_digit);
    }
    b.len() == 7
        && b[3] == b' '
        && b[..3].iter().all(u8::is_ascii_digit)
        && b[4..].iter().all(u8::is_ascii_digit)
}

fn asset_int(value: &Value, label: &str) -> Result<i64, WsErr> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| err(format!("canvas asset {label} out of bounds"))),
        _ => Err(err(format!("canvas asset {label} out of bounds"))),
    }
}

fn canonical_font_descriptor(font: &Value) -> Result<Value, WsErr> {
    let obj = font
        .as_object()
        .ok_or_else(|| err("canvas asset font out of bounds"))?;
    let raw_family = obj
        .get("family")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset font missing family"))?;
    let family = raw_family.trim();
    if family.is_empty() || family.encode_utf16().count() > TITLE_MAX_LEN {
        return Err(err("canvas asset font family out of bounds"));
    }
    let weight = obj
        .get("weight")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset font missing weight"))?;
    if !valid_font_weight(weight) {
        return Err(err("canvas asset font weight out of bounds"));
    }
    let style = obj
        .get("style")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset font missing style"))?;
    if style != "normal" && style != "italic" {
        return Err(err("canvas asset font style out of bounds"));
    }
    let mut out = Map::new();
    out.insert("family".to_string(), json!(family));
    out.insert("weight".to_string(), json!(weight));
    out.insert("style".to_string(), json!(style));
    if let Some(range) = obj.get("unicodeRange") {
        let range = range
            .as_str()
            .ok_or_else(|| err("canvas asset font unicodeRange out of bounds"))?;
        if range.encode_utf16().count() > FONT_UNICODE_RANGE_MAX_LEN {
            return Err(err("canvas asset font unicodeRange out of bounds"));
        }
        out.insert("unicodeRange".to_string(), json!(range));
    }
    Ok(Value::Object(out))
}

pub(crate) fn decode_asset_data(data: &str) -> Result<Vec<u8>, WsErr> {
    if data.is_empty() || data.len() > ASSET_DATA_MAX_LEN {
        return Err(err("asset data out of bounds"));
    }
    let bytes = data.as_bytes();
    let mut end = bytes.len();
    let mut pad = 0usize;
    while end > 0 && bytes[end - 1] == b'=' {
        pad += 1;
        end -= 1;
        if pad > 2 {
            return Err(err("asset data is not base64"));
        }
    }
    if end == 0
        || !bytes[..end]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
    {
        return Err(err("asset data is not base64"));
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    engine
        .decode(data)
        .map_err(|e| err(format!("asset data decode: {e}")))
}

pub struct PreparedAssetUpload {
    pub metadata: Value,
    pub bytes: Vec<u8>,
    pub hash: String,
}

pub fn prepare_asset_upload(upload: &Value) -> Result<PreparedAssetUpload, WsErr> {
    let obj = upload
        .as_object()
        .ok_or_else(|| err("asset upload must be an object"))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| err("asset upload missing id"))?;
    if !valid_id(id) {
        return Err(err("asset upload id out of bounds"));
    }
    let raw_name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| err("asset upload missing name"))?;
    let name = raw_name.trim();
    if name.is_empty() || name.encode_utf16().count() > TITLE_MAX_LEN {
        return Err(err("asset name out of bounds"));
    }
    let mime = obj
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| err("asset upload missing mimeType"))?;
    if !valid_asset_mime(mime) {
        return Err(err("asset mimeType out of bounds"));
    }
    let data = obj
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| err("asset upload missing data"))?;
    let bytes = decode_asset_data(data)?;
    if bytes.is_empty() || bytes.len() > DESIGN_CANVAS_MAX_ASSET_BYTES {
        return Err(err("Canvas assets must be at most 2 MiB."));
    }
    let hash = sha256_hex(&bytes);
    let mut metadata = Map::new();
    metadata.insert("id".to_string(), json!(id));
    metadata.insert("name".to_string(), json!(name));
    metadata.insert("mimeType".to_string(), json!(mime));
    metadata.insert("sizeBytes".to_string(), json!(bytes.len()));
    metadata.insert("sha256".to_string(), json!(hash));
    if let Some(width) = obj.get("width") {
        metadata.insert("width".to_string(), json!(asset_int(width, "width")?));
    }
    if let Some(height) = obj.get("height") {
        metadata.insert("height".to_string(), json!(asset_int(height, "height")?));
    }
    if let Some(font) = obj.get("font") {
        metadata.insert("font".to_string(), canonical_font_descriptor(font)?);
    }
    Ok(PreparedAssetUpload {
        metadata: Value::Object(metadata),
        bytes,
        hash,
    })
}

pub fn validate_asset_metadata(asset: &Value) -> Result<(), WsErr> {
    let obj = asset
        .as_object()
        .ok_or_else(|| err("canvas asset metadata must be an object"))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset missing id"))?;
    if !valid_id(id) {
        return Err(err("canvas asset id out of bounds"));
    }
    let raw_name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset missing name"))?;
    let name = raw_name.trim();
    if name.is_empty() || name.encode_utf16().count() > TITLE_MAX_LEN {
        return Err(err("canvas asset name out of bounds"));
    }
    let mime = obj
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset missing mimeType"))?;
    if !valid_asset_mime(mime) {
        return Err(err("canvas asset mimeType out of bounds"));
    }
    let size = obj
        .get("sizeBytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| err("canvas asset sizeBytes out of bounds"))?;
    if size < 1 || size as usize > DESIGN_CANVAS_MAX_ASSET_BYTES {
        return Err(err("canvas asset sizeBytes out of bounds"));
    }
    let hash = obj
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| err("canvas asset missing sha256"))?;
    if !valid_asset_hash(hash) {
        return Err(err("canvas asset sha256 out of bounds"));
    }
    if let Some(width) = obj.get("width") {
        asset_int(width, "width")?;
    }
    if let Some(height) = obj.get("height") {
        asset_int(height, "height")?;
    }
    if let Some(font) = obj.get("font") {
        canonical_font_descriptor(font)?;
    }
    Ok(())
}

fn validate_work_assets(work: &DesignWork) -> Result<(), WsErr> {
    if work.assets.len() > DESIGN_CANVAS_MAX_ASSETS {
        return Err(err("A canvas holds at most 192 assets."));
    }
    let mut ids: HashSet<&str> = HashSet::new();
    for asset in &work.assets {
        validate_asset_metadata(asset)?;
        let id = asset.get("id").and_then(Value::as_str).unwrap_or("");
        if !ids.insert(id) {
            return Err(err("Duplicate canvas asset ID."));
        }
    }
    Ok(())
}

pub fn validate_work_storage(work: &DesignWork) -> Result<(), WsErr> {
    let mut stored = work.clone();
    stored.read_only = None;
    let compact = serde_json::to_string(&stored).map_err(|e| err(e.to_string()))?;
    let asset_bytes: u64 = work
        .assets
        .iter()
        .filter_map(|asset| asset.get("sizeBytes").and_then(Value::as_u64))
        .sum();
    if (compact.len() as u64).saturating_add(asset_bytes) > DESIGN_CANVAS_MAX_WORK_BYTES as u64 {
        return Err(err("Canvas exceeds its 8 MiB storage limit."));
    }
    Ok(())
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_iso_ms(value: &str) -> Option<i64> {
    if value.len() != 24 || !value.ends_with('Z') {
        return None;
    }
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: u32 = value.get(5..7)?.parse().ok()?;
    let day: u32 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    let millis: i64 = value.get(20..23)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis)
}

/// Upstream `now()`: timestamps never go backwards, so clients can order work
/// events by `updatedAt` even across rapid writes or a restarted server.
fn next_clock_ms(after: Option<&str>) -> i64 {
    static LAST: OnceLock<Mutex<i64>> = OnceLock::new();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut last = LAST
        .get_or_init(|| Mutex::new(0))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let floor = after
        .and_then(parse_iso_ms)
        .and_then(|ms| ms.checked_add(1))
        .unwrap_or(i64::MIN);
    let next = now_ms.max(last.saturating_add(1)).max(floor);
    *last = next;
    next
}

pub(crate) fn canvas_now() -> String {
    iso_from_ms(next_clock_ms(None))
}

pub(crate) fn canvas_now_after(previous: Option<&str>) -> String {
    iso_from_ms(next_clock_ms(previous))
}

fn valid_coordinate(v: f64) -> bool {
    v.is_finite() && (-1_000_000.0..=1_000_000.0).contains(&v)
}

/// One layer node: either an element with attributes and child ids, or a
/// text node. Serialized exactly in the upstream union shape.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DesignLayer {
    #[serde(rename = "element")]
    Element {
        id: String,
        tag: String,
        attributes: HashMap<String, String>,
        children: Vec<String>,
    },
    #[serde(rename = "text")]
    Text { id: String, text: String },
}

impl DesignLayer {
    pub fn id(&self) -> &str {
        match self {
            DesignLayer::Element { id, .. } => id,
            DesignLayer::Text { id, .. } => id,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DesignLayerTree {
    pub roots: Vec<String>,
    pub nodes: Vec<DesignLayer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignViewport {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignFrame {
    pub id: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub width: i64,
    pub height: i64,
    pub revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    pub layers: DesignLayerTree,
    #[serde(rename = "lastLayerEdit", skip_serializing_if = "Option::is_none")]
    pub last_layer_edit: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
}

/// One comment message, upstream `designCanvas.ts` shape: the author is a
/// tagged object (`{"kind":"user"}` or `{"kind":"agent","threadId":…}`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignCommentMessage {
    pub id: String,
    pub author: Value,
    pub text: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "editedAt", skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
}

/// One comment thread anchored on a page, upstream `designCanvas.ts` shape.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignCommentThread {
    pub id: String,
    pub x: f64,
    pub y: f64,
    #[serde(rename = "frameId", skip_serializing_if = "Option::is_none")]
    pub frame_id: Option<String>,
    #[serde(rename = "layerId", skip_serializing_if = "Option::is_none")]
    pub layer_id: Option<String>,
    pub status: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(rename = "readAt", skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
    pub messages: Vec<DesignCommentMessage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignPage {
    pub id: String,
    pub title: String,
    #[serde(rename = "viewport", alias = "camera")]
    pub camera: DesignViewport,
    #[serde(rename = "exportSettings", skip_serializing_if = "Option::is_none")]
    pub export_settings: Option<std::collections::HashMap<String, Vec<Value>>>,
    pub frames: Vec<DesignFrame>,
    #[serde(rename = "commentThreads", default)]
    pub comment_threads: Vec<DesignCommentThread>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// Work metadata as stored in the library file (version 3).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignWork {
    pub version: i64,
    pub id: String,
    pub title: String,
    #[serde(rename = "projectId", skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(rename = "folderId", skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// Load-time projection of the archive state (this work and any ancestor
    /// folder). Upstream `CanvasWork.readOnly`; never persisted.
    #[serde(rename = "readOnly", skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    pub pages: Vec<DesignPage>,
    /// Asset metadata entries: `{sha256, bytes, mime}` per upstream; the
    /// bytes themselves live in the asset store.
    #[serde(default)]
    pub assets: Vec<Value>,
    /// Linked chat thread ids (chat card surface reads these).
    #[serde(rename = "chatThreadIds", default)]
    pub chat_thread_ids: Vec<String>,
    /// Upstream `chats`: structured `{threadId, pageId, usedAt}` bindings.
    #[serde(rename = "chats", default, skip_serializing_if = "Vec::is_empty")]
    pub chats: Vec<Value>,
    /// Paper-style design tokens: a flat name → value map styles reference
    /// as `var(--name)`. Flat by design — nested token groups are a UI
    /// concern, not a storage one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Value>,
    #[serde(rename = "coverFrameId", skip_serializing_if = "Option::is_none")]
    pub cover_frame_id: Option<String>,
    #[serde(rename = "pageDividers", default)]
    pub page_dividers: Vec<Value>,
}

/// Structural validation shared by every write path, port of upstream
/// `validateDesignLayers`: id shape and uniqueness, reference integrity,
/// layer/depth/size caps, and the SVG containment rules.
pub fn validate_design_layers(tree: &DesignLayerTree) -> Result<(), WsErr> {
    if tree.roots.len() > DESIGN_CANVAS_MAX_LAYERS || tree.nodes.len() > DESIGN_CANVAS_MAX_LAYERS {
        return Err(err(format!(
            "layer count exceeds {DESIGN_CANVAS_MAX_LAYERS}"
        )));
    }
    let mut ids: HashSet<&str> = HashSet::new();
    for node in &tree.nodes {
        let id = node.id();
        if !valid_id(id) {
            return Err(err(format!("invalid layer id {id:?}")));
        }
        if !ids.insert(id) {
            return Err(err(format!("duplicate layer id {id:?}")));
        }
        if let DesignLayer::Element {
            tag,
            attributes,
            children,
            ..
        } = node
        {
            if tag.is_empty() || tag.len() > TAG_MAX_LEN {
                return Err(err(format!("invalid tag {tag:?}")));
            }
            for (name, value) in attributes {
                if name.len() > 128 || value.len() > DESIGN_CANVAS_MAX_SOURCE_BYTES {
                    return Err(err(format!("attribute {name:?} out of bounds")));
                }
            }
            if children.len() > DESIGN_CANVAS_MAX_LAYERS {
                return Err(err("element children out of bounds"));
            }
        }
    }
    // Reference integrity + depth: walk from every root.
    let node_by_id: HashMap<&str, &DesignLayer> = tree.nodes.iter().map(|n| (n.id(), n)).collect();
    for root in &tree.roots {
        if !node_by_id.contains_key(root.as_str()) {
            return Err(err(format!("root {root:?} is missing")));
        }
    }
    fn walk(
        node_by_id: &HashMap<&str, &DesignLayer>,
        id: &str,
        depth: usize,
        in_svg: bool,
        svg_layers: &mut usize,
    ) -> Result<(), WsErr> {
        if depth > DESIGN_CANVAS_MAX_DEPTH {
            return Err(err(format!(
                "layer depth exceeds {DESIGN_CANVAS_MAX_DEPTH}"
            )));
        }
        let node = node_by_id
            .get(id)
            .ok_or_else(|| err(format!("child {id:?} is missing")))?;
        if let DesignLayer::Element { tag, children, .. } = node {
            let now_in_svg = in_svg || tag == "svg";
            if now_in_svg {
                *svg_layers += 1;
                if *svg_layers > DESIGN_CANVAS_MAX_SVG_LAYERS {
                    return Err(err(format!(
                        "svg layer count exceeds {DESIGN_CANVAS_MAX_SVG_LAYERS}"
                    )));
                }
            }
            for child in children {
                walk(node_by_id, child, depth + 1, now_in_svg, svg_layers)?;
            }
        }
        Ok(())
    }
    for root in &tree.roots {
        let mut svg_layers = 0usize;
        walk(&node_by_id, root, 1, false, &mut svg_layers)?;
    }
    Ok(())
}

pub fn validate_frame(frame: &DesignFrame) -> Result<(), WsErr> {
    if !valid_id(&frame.id) {
        return Err(err(format!("invalid frame id {:?}", frame.id)));
    }
    let title = frame.title.trim();
    if title.is_empty() || title.encode_utf16().count() > TITLE_MAX_LEN {
        return Err(err("frame title out of bounds"));
    }
    if !valid_coordinate(frame.x) || !valid_coordinate(frame.y) {
        return Err(err("frame coordinate out of bounds"));
    }
    if !(DESIGN_FRAME_MIN_SIZE..=DESIGN_FRAME_MAX_WIDTH).contains(&frame.width)
        || !(DESIGN_FRAME_MIN_SIZE..=DESIGN_FRAME_MAX_HEIGHT).contains(&frame.height)
    {
        return Err(err("frame size out of bounds"));
    }
    if frame.revision < 1 {
        return Err(err("frame revision must be positive"));
    }
    if let Some(style) = &frame.style {
        if style.len() > FRAME_STYLE_MAX_BYTES {
            return Err(err("frame style out of bounds"));
        }
    }
    validate_design_layers(&frame.layers)
}

fn library_dir() -> PathBuf {
    PathBuf::from(crate::todo::state_dir()).join("design-canvases/library")
}

fn assets_dir() -> PathBuf {
    PathBuf::from(crate::todo::state_dir()).join("design-canvases/assets")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn work_path(id: &str) -> PathBuf {
    library_dir().join(format!("{}.json", sha256_hex(id.as_bytes())))
}

struct LibraryWriteQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

struct QueueState {
    next_ticket: u64,
    now_serving: u64,
}

struct WriteTicket<'a> {
    queue: &'a LibraryWriteQueue,
    ticket: u64,
}

impl<'a> WriteTicket<'a> {
    fn acquire(queue: &'a LibraryWriteQueue) -> Self {
        let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        while state.now_serving != ticket {
            state = queue.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        Self { queue, ticket }
    }
}

impl Drop for WriteTicket<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        state.now_serving = self.ticket + 1;
        self.queue.ready.notify_all();
    }
}

fn library_write_queue() -> Arc<LibraryWriteQueue> {
    static QUEUES: OnceLock<Mutex<HashMap<PathBuf, Arc<LibraryWriteQueue>>>> = OnceLock::new();
    let queues = QUEUES.get_or_init(|| Mutex::new(HashMap::new()));
    let key = library_dir();
    let mut map = queues.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| {
            Arc::new(LibraryWriteQueue {
                state: Mutex::new(QueueState {
                    next_ticket: 0,
                    now_serving: 0,
                }),
                ready: Condvar::new(),
            })
        })
        .clone()
}

/// Serialize every library write in invocation order, upstream `enqueue`:
/// concurrent RPCs load and commit one at a time so no stale document
/// overwrites another writer's changes and events publish in commit order.
pub fn with_library_write<R>(run: impl FnOnce() -> Result<R, WsErr>) -> Result<R, WsErr> {
    let queue = library_write_queue();
    let _ticket = WriteTicket::acquire(&queue);
    run()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResourceHeaderKind {
    Work,
    Folder,
}

struct ResourceHeader {
    kind: ResourceHeaderKind,
    archived: bool,
    folder_id: Option<String>,
}

fn read_resource_header(id: &str) -> Option<ResourceHeader> {
    let text = std::fs::read_to_string(work_path(id)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let folder_id = value
        .get("folderId")
        .and_then(Value::as_str)
        .map(str::to_string);
    if value.get("kind").and_then(Value::as_str) == Some("folder") {
        Some(ResourceHeader {
            kind: ResourceHeaderKind::Folder,
            archived: value.get("archivedAt").and_then(Value::as_str).is_some(),
            folder_id,
        })
    } else {
        let archived = value
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || value.get("archivedAt").and_then(Value::as_str).is_some();
        Some(ResourceHeader {
            kind: ResourceHeaderKind::Work,
            archived,
            folder_id,
        })
    }
}

/// Upstream `isArchived`: a resource is archived when it or any folder in its
/// ancestry is archived. A missing ancestor ends the chain as available; a
/// folder cycle refuses with upstream's error.
pub fn is_archived(id: &str) -> Result<bool, WsErr> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut current = Some(id.to_string());
    while let Some(resource_id) = current {
        if !seen.insert(resource_id.clone()) {
            return Err(err("Canvas folder cycle."));
        }
        let Some(header) = read_resource_header(&resource_id) else {
            return Ok(false);
        };
        if header.archived {
            return Ok(true);
        }
        current = header.folder_id;
    }
    Ok(false)
}

/// Upstream `checkFolder`: the destination and every ancestor must be an
/// unarchived folder, and a folder cannot be moved inside itself.
pub fn check_folder_destination(
    folder_id: Option<&str>,
    moving_id: Option<&str>,
) -> Result<(), WsErr> {
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(moving) = moving_id {
        seen.insert(moving.to_string());
    }
    let mut current = folder_id.map(str::to_string);
    while let Some(resource_id) = current {
        if !seen.insert(resource_id.clone()) {
            return Err(err("A folder cannot be moved inside itself."));
        }
        let Some(header) = read_resource_header(&resource_id) else {
            return Err(err("Destination folder is unavailable."));
        };
        if header.kind != ResourceHeaderKind::Folder || header.archived {
            return Err(err("Destination folder is unavailable."));
        }
        current = header.folder_id;
    }
    Ok(())
}

pub fn load_folder(id: &str) -> Result<Option<DesignFolder>, WsErr> {
    let path = work_path(id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(err(format!("canvas folder {id} unreadable: {error}"))),
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Ok(None);
    };
    if value.get("kind").and_then(Value::as_str) != Some("folder") {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| err(format!("canvas folder {id} corrupt: {e}")))
}

fn validate_loaded_work(work: &DesignWork) -> Result<(), WsErr> {
    let mut page_ids: HashSet<&str> = HashSet::new();
    for page in &work.pages {
        if !page_ids.insert(page.id.as_str()) {
            return Err(err("Duplicate canvas page ID."));
        }
        if page.frames.len() > DESIGN_CANVAS_MAX_FRAMES {
            return Err(err("A canvas page holds at most 48 views."));
        }
        let mut frame_ids: HashSet<&str> = HashSet::new();
        for frame in &page.frames {
            if !frame_ids.insert(frame.id.as_str()) {
                return Err(err("Duplicate canvas object ID."));
            }
            validate_frame(frame)?;
        }
        let mut comment_ids: HashSet<&str> = HashSet::new();
        for thread in &page.comment_threads {
            if !comment_ids.insert(thread.id.as_str()) {
                return Err(err("Duplicate canvas object ID."));
            }
        }
    }
    Ok(())
}

fn legacy_inline_asset_bytes(value: &Value) -> Result<HashMap<String, Vec<u8>>, WsErr> {
    let mut map = HashMap::new();
    let Some(assets) = value.get("assets").and_then(Value::as_array) else {
        return Ok(map);
    };
    if assets.len() > DESIGN_CANVAS_MAX_ASSETS {
        return Err(err("A canvas holds at most 192 assets."));
    }
    for asset in assets {
        let prepared = prepare_asset_upload(asset)?;
        map.insert(prepared.hash, prepared.bytes);
    }
    Ok(map)
}

fn upgrade_legacy_work(
    value: &Value,
    id: &str,
    inline: &mut HashMap<String, Vec<u8>>,
) -> Result<DesignWork, WsErr> {
    let legacy_assets = value
        .get("assets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if legacy_assets.len() > DESIGN_CANVAS_MAX_ASSETS {
        return Err(err("A canvas holds at most 192 assets."));
    }
    let mut metadata = Vec::with_capacity(legacy_assets.len());
    for asset in &legacy_assets {
        let prepared = prepare_asset_upload(asset)
            .map_err(|e| err(format!("canvas work {id} corrupt: {}", e.0)))?;
        inline.insert(prepared.hash.clone(), prepared.bytes);
        metadata.push(prepared.metadata);
    }
    let mut upgraded = value.clone();
    if let Some(obj) = upgraded.as_object_mut() {
        obj.insert("version".to_string(), json!(3));
        if metadata.is_empty() {
            obj.remove("assets");
        } else {
            obj.insert("assets".to_string(), Value::Array(metadata));
        }
    }
    serde_json::from_value(upgraded).map_err(|e| err(format!("canvas work {id} corrupt: {e}")))
}

fn is_legacy_work(value: &Value) -> bool {
    value.get("version").and_then(Value::as_i64) == Some(2)
        && value
            .get("kind")
            .and_then(Value::as_str)
            .is_none_or(|kind| kind == "work")
}

/// Load a work and any inline version-2 asset bytes, which have not reached
/// the content-addressed store yet.
pub fn load_work_with_assets(id: &str) -> Result<(DesignWork, HashMap<String, Vec<u8>>), WsErr> {
    let path = work_path(id);
    let metadata =
        std::fs::metadata(&path).map_err(|e| err(format!("canvas work {id} unreadable: {e}")))?;
    if !metadata.is_file() || metadata.len() as usize > DESIGN_CANVAS_MAX_WORK_BYTES {
        return Err(err("Canvas exceeds its 8 MiB storage limit."));
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| err(format!("canvas work {id} unreadable: {e}")))?;
    let value: Value =
        serde_json::from_str(&raw).map_err(|e| err(format!("canvas work {id} corrupt: {e}")))?;
    if value.get("kind").and_then(Value::as_str) == Some("folder") {
        return Err(err("This resource is a folder, not a canvas."));
    }
    let mut inline = HashMap::new();
    let mut work = if is_legacy_work(&value) {
        upgrade_legacy_work(&value, id, &mut inline)?
    } else {
        serde_json::from_value::<DesignWork>(value)
            .map_err(|e| err(format!("canvas work {id} corrupt: {e}")))?
    };
    if work.id != id {
        return Err(err("Canvas identity mismatch."));
    }
    validate_work_assets(&work)?;
    validate_loaded_work(&work)?;
    work.read_only = Some(is_archived(&work.id)?);
    Ok((work, inline))
}

/// Load a work by id; missing file is a hard error (callers that list use
/// `list_works`).
pub fn load_work(id: &str) -> Result<DesignWork, WsErr> {
    load_work_with_assets(id).map(|(work, _)| work)
}

/// Persist a work, moving any inline base64 asset bytes into the
/// content-addressed asset store (the version-2 to version-3 migration
/// upstream performs on the next write). Asset bytes reach their files
/// before the document that names them is replaced.
pub fn save_work(work: &mut DesignWork) -> Result<(), WsErr> {
    commit_work(work, None)
}

/// Commit a work and name the changed page/frame in its `changed` event.
pub fn save_work_with_detail(work: &mut DesignWork, detail: Value) -> Result<(), WsErr> {
    commit_work(work, Some(detail))
}

fn commit_work(work: &mut DesignWork, detail: Option<Value>) -> Result<(), WsErr> {
    work.read_only = None;
    for frame_page in &work.pages {
        if frame_page.frames.len() > DESIGN_CANVAS_MAX_FRAMES {
            return Err(err(format!(
                "page frame count exceeds {DESIGN_CANVAS_MAX_FRAMES}"
            )));
        }
        for frame in &frame_page.frames {
            validate_frame(frame)?;
        }
    }
    validate_work_assets(work)?;
    let path = work_path(&work.id);
    let previous_updated_at = work.updated_at.clone();
    work.version = 3;
    work.updated_at = canvas_now_after(Some(&previous_updated_at));
    validate_work_storage(work)?;
    let legacy_bytes = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(is_legacy_work)
        .map(|value| legacy_inline_asset_bytes(&value))
        .transpose()?;
    if let Some(inline) = legacy_bytes {
        let needed: HashSet<&str> = work
            .assets
            .iter()
            .filter_map(|asset| asset.get("sha256").and_then(Value::as_str))
            .collect();
        for (hash, bytes) in inline {
            if needed.contains(hash.as_str()) {
                put_asset(&bytes)?;
            }
        }
    }
    let dir = library_dir();
    std::fs::create_dir_all(&dir).map_err(|e| err(format!("canvas library dir: {e}")))?;
    let body = serde_json::to_string(work).map_err(|e| err(e.to_string()))?;
    // Atomic write: the library file must never be half-written.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|e| err(format!("canvas work write: {e}")))?;
    std::fs::rename(&tmp, &path).map_err(|e| err(format!("canvas work rename: {e}")))?;
    publish_work_changed_with_detail(work, Some(&previous_updated_at), detail.as_ref());
    Ok(())
}

/// A library folder, upstream v2 resource: organizes works in the list.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DesignFolder {
    pub version: i64,
    pub kind: String,
    pub id: String,
    pub title: String,
    #[serde(rename = "folderId", skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(rename = "archivedAt", skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
}

pub fn list_folders() -> Result<Vec<DesignFolder>, WsErr> {
    let dir = library_dir();
    let mut folders = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(folders),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        // Folders are version-2 documents with a kind discriminator; works
        // fail this parse and are skipped, and vice versa in list_works.
        if let Ok(folder) = serde_json::from_str::<DesignFolder>(&text) {
            if folder.kind == "folder" {
                folders.push(folder);
            }
        }
    }
    Ok(folders)
}

pub fn save_folder(folder: &DesignFolder) -> Result<(), WsErr> {
    let dir = library_dir();
    std::fs::create_dir_all(&dir).map_err(|e| crate::acp_runner::err(e.to_string()))?;
    let key = sha256_hex(folder.id.as_bytes());
    let target = dir.join(format!("{key}.json"));
    let tmp = dir.join(format!("{key}.json.tmp"));
    let text =
        serde_json::to_string_pretty(folder).map_err(|e| crate::acp_runner::err(e.to_string()))?;
    std::fs::write(&tmp, text).map_err(|e| crate::acp_runner::err(e.to_string()))?;
    std::fs::rename(&tmp, &target).map_err(|e| crate::acp_runner::err(e.to_string()))?;
    Ok(())
}

pub fn list_works() -> Result<Vec<DesignWork>, WsErr> {
    let dir = library_dir();
    let mut works = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(works),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(work) = serde_json::from_str::<DesignWork>(&raw) {
                works.push(work);
            }
        }
    }
    works.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(works)
}

pub fn delete_work(id: &str) -> Result<(), WsErr> {
    let path = work_path(id);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| err(format!("canvas work delete: {e}")))?;
    }
    Ok(())
}

fn write_asset_file(key: &str, bytes: &[u8]) -> Result<(), WsErr> {
    let dir = assets_dir();
    std::fs::create_dir_all(&dir).map_err(|e| err(format!("canvas assets dir: {e}")))?;
    let path = dir.join(key);
    if let Ok(existing) = std::fs::read(&path) {
        if sha256_hex(&existing) == key {
            return Ok(());
        }
        let _ = std::fs::remove_file(&path);
    }
    let tmp = dir.join(format!(".{key}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| err(format!("canvas asset write: {e}")))?;
    match std::fs::rename(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            if let Ok(existing) = std::fs::read(&path) {
                if sha256_hex(&existing) == key {
                    return Ok(());
                }
            }
            Err(err(format!("canvas asset write: {error}")))
        }
    }
}

/// Store asset bytes content-addressed, returning the sha256 hex key.
pub fn put_asset(bytes: &[u8]) -> Result<String, WsErr> {
    if bytes.len() > DESIGN_CANVAS_MAX_ASSET_BYTES {
        return Err(err("Canvas assets must be at most 2 MiB."));
    }
    let key = sha256_hex(bytes);
    write_asset_file(&key, bytes)?;
    Ok(key)
}

/// Store bytes under their expected hash, refusing a mismatch.
pub fn store_asset_bytes(hash: &str, bytes: &[u8]) -> Result<(), WsErr> {
    if !valid_asset_hash(hash) || sha256_hex(bytes) != hash {
        return Err(err("Canvas asset mismatch."));
    }
    if bytes.len() > DESIGN_CANVAS_MAX_ASSET_BYTES {
        return Err(err("Canvas assets must be at most 2 MiB."));
    }
    write_asset_file(hash, bytes)
}

/// Read asset bytes, verifying the hash matches the key (upstream reads
/// with `readAuthorizedFileBytes` and checks the hash).
pub fn get_asset(key: &str) -> Result<Vec<u8>, WsErr> {
    if !valid_asset_hash(key) {
        return Err(err("invalid asset key"));
    }
    let path = assets_dir().join(key);
    let bytes = std::fs::read(&path).map_err(|_| err("Canvas asset is unavailable."))?;
    if bytes.len() > DESIGN_CANVAS_MAX_ASSET_BYTES || sha256_hex(&bytes) != key {
        return Err(err("Canvas asset is unavailable."));
    }
    Ok(bytes)
}

/// Broadcast of canvas stream events (`canvas.subscribe`): every committed
/// work mutation publishes a `changed` event, mirroring upstream's
/// `workEvent`. Receivers that lag simply miss intermediate invalidations,
/// which upstream explicitly allows ("one notification also covers dropped
/// predecessors").
pub fn canvas_events() -> tokio::sync::broadcast::Sender<Value> {
    static TX: std::sync::OnceLock<tokio::sync::broadcast::Sender<Value>> =
        std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, _) = tokio::sync::broadcast::channel(256);
        tx
    })
    .clone()
}

pub fn publish_work_changed(work: &DesignWork, previous_updated_at: Option<&str>) {
    publish_work_changed_with_detail(work, previous_updated_at, None);
}

pub fn publish_work_changed_with_detail(
    work: &DesignWork,
    previous_updated_at: Option<&str>,
    detail: Option<&Value>,
) {
    let mut event = serde_json::json!({
        "type": "changed",
        "scope": "work",
        "workId": work.id,
        "updatedAt": work.updated_at,
    });
    if let Some(previous) = previous_updated_at {
        event["previousUpdatedAt"] = serde_json::json!(previous);
    }
    if let Some(detail) = detail.and_then(Value::as_object) {
        if let Some(obj) = event.as_object_mut() {
            for (key, value) in detail {
                obj.insert(key.clone(), value.clone());
            }
        }
    }
    let _ = canvas_events().send(event);
}

pub fn publish_library_changed() {
    let _ = canvas_events().send(serde_json::json!({
        "type": "changed",
        "scope": "library",
    }));
}

pub fn empty_work(id: &str, title: &str) -> DesignWork {
    let now = canvas_now();
    DesignWork {
        version: 3,
        id: id.to_string(),
        title: title.to_string(),
        project_id: None,
        folder_id: None,
        created_at: now.clone(),
        updated_at: now,
        archived: None,
        read_only: None,
        pages: vec![DesignPage {
            id: "page-1".to_string(),
            title: "Page 1".to_string(),
            camera: DesignViewport {
                x: 0.0,
                y: 0.0,
                zoom: 1.0,
            },
            frames: Vec::new(),
            comment_threads: Vec::new(),
            icon: None,
            color: None,
            export_settings: None,
        }],
        assets: Vec::new(),
        chat_thread_ids: Vec::new(),
        chats: Vec::new(),
        tokens: None,
        cover_frame_id: None,
        page_dividers: Vec::new(),
    }
}

pub fn work_summary(work: &DesignWork) -> Value {
    json!({
        "id": work.id,
        "title": work.title,
        "projectId": work.project_id,
        "createdAt": work.created_at,
        "updatedAt": work.updated_at,
        "archived": work.archived.unwrap_or(false),
        "pageCount": work.pages.len(),
        "frameCount": work.pages.iter().map(|p| p.frames.len()).sum::<usize>(),
        "coverFrameId": work.cover_frame_id,
        "chatThreadIds": work.chat_thread_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(id: &str, tag: &str, children: Vec<String>) -> DesignLayer {
        DesignLayer::Element {
            id: id.to_string(),
            tag: tag.to_string(),
            attributes: HashMap::new(),
            children,
        }
    }

    fn text(id: &str, body: &str) -> DesignLayer {
        DesignLayer::Text {
            id: id.to_string(),
            text: body.to_string(),
        }
    }

    fn valid_tree() -> DesignLayerTree {
        DesignLayerTree {
            roots: vec!["root".to_string()],
            nodes: vec![
                element("root", "div", vec!["t1".to_string()]),
                text("t1", "hello"),
            ],
        }
    }

    #[test]
    fn valid_tree_passes_validation() {
        validate_design_layers(&valid_tree()).unwrap();
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let mut tree = valid_tree();
        tree.nodes.push(text("t1", "dup"));
        assert!(validate_design_layers(&tree).is_err());
    }

    #[test]
    fn missing_child_is_rejected() {
        let mut tree = valid_tree();
        tree.nodes[0] = element("root", "div", vec!["ghost".to_string()]);
        assert!(validate_design_layers(&tree).is_err());
    }

    #[test]
    fn depth_cap_is_enforced() {
        // Build a chain deeper than DESIGN_CANVAS_MAX_DEPTH.
        let mut nodes = Vec::new();
        let depth = DESIGN_CANVAS_MAX_DEPTH + 2;
        for i in 0..depth {
            let id = format!("n{i}");
            let child = if i + 1 < depth {
                vec![format!("n{}", i + 1)]
            } else {
                Vec::new()
            };
            nodes.push(element(&id, "div", child));
        }
        let tree = DesignLayerTree {
            roots: vec!["n0".to_string()],
            nodes,
        };
        assert!(validate_design_layers(&tree).is_err());
    }

    #[test]
    fn frame_validation_enforces_size_bounds() {
        let mut frame = DesignFrame {
            id: "f1".to_string(),
            title: "Frame".to_string(),
            x: 0.0,
            y: 0.0,
            width: 10,
            height: 100,
            revision: 1,
            style: None,
            layers: valid_tree(),
            last_layer_edit: None,
            hidden: None,
            locked: None,
        };
        assert!(validate_frame(&frame).is_err());
        frame.width = 320;
        assert!(validate_frame(&frame).is_ok());
    }

    #[test]
    fn invalid_layer_id_is_rejected() {
        let mut tree = valid_tree();
        tree.nodes[0] = element("-bad", "div", Vec::new());
        assert!(validate_design_layers(&tree).is_err());
    }

    #[test]
    fn asset_roundtrip_verifies_hash() {
        let _guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let home = std::env::temp_dir().join(format!(
            "synara-canvas-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
        }
        let bytes = b"png-bytes-here";
        let key = put_asset(bytes).unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(get_asset(&key).unwrap(), bytes);
        assert!(get_asset("zzzz").is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn work_roundtrip_through_library() {
        let _guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let home = std::env::temp_dir().join(format!(
            "synara-canvas-work-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
        }
        let mut work = empty_work("work-1", "My design");
        save_work(&mut work).unwrap();
        let loaded = load_work("work-1").unwrap();
        assert_eq!(loaded.title, "My design");
        assert_eq!(loaded.version, 3);
        assert_eq!(list_works().unwrap().len(), 1);
        delete_work("work-1").unwrap();
        assert!(list_works().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&home);
    }

    fn with_test_home<F: FnOnce(std::path::PathBuf)>(f: F) {
        let _guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let home = std::env::temp_dir().join(format!(
            "synara-canvas-model-test-{}-{}-{}",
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
        }
        f(home.clone());
        unsafe {
            std::env::remove_var("SYNARA_HOME");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn asset_store_deduplicates_and_repairs_damage() {
        with_test_home(|home| {
            let bytes = b"same-content-bytes";
            let key = put_asset(bytes).unwrap();
            assert_eq!(put_asset(bytes).unwrap(), key, "same bytes share one key");
            let path = home
                .join("userdata")
                .join("design-canvases")
                .join("assets")
                .join(&key);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);

            std::fs::write(&path, b"damaged").unwrap();
            assert!(get_asset(&key).is_err(), "hash mismatch is unavailable");
            assert_eq!(put_asset(bytes).unwrap(), key);
            assert_eq!(get_asset(&key).unwrap(), bytes, "damaged file is repaired");
        });
    }

    #[test]
    fn legacy_v2_work_upgrades_assets_on_read_and_migrates_on_write() {
        with_test_home(|_home| {
            use base64::Engine as _;
            let bytes = b"legacy-png-bytes";
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            let hash = sha256_hex(bytes);
            let legacy = json!({
                "version": 2,
                "kind": "work",
                "id": "legacy",
                "title": "Legacy",
                "folderId": null,
                "projectId": null,
                "createdAt": "2026-11-01T00:00:00.000Z",
                "updatedAt": "2026-11-01T00:00:00.000Z",
                "archivedAt": null,
                "assets": [{
                    "id": "logo",
                    "name": "logo.png",
                    "mimeType": "image/png",
                    "sizeBytes": 4096,
                    "data": data,
                    "width": 1,
                    "height": 1,
                }],
                "pages": [{
                    "id": "page-main",
                    "title": "Page 1",
                    "viewport": {"x": 0, "y": 0, "zoom": 1},
                    "frames": [],
                    "comments": [],
                }],
                "chats": [],
            });
            std::fs::create_dir_all(library_dir()).unwrap();
            let path = work_path("legacy");
            std::fs::write(&path, legacy.to_string()).unwrap();

            let (work, inline) = load_work_with_assets("legacy").unwrap();
            assert_eq!(work.version, 3, "legacy work reads as version 3");
            assert_eq!(work.assets.len(), 1);
            assert_eq!(work.assets[0]["id"], json!("logo"));
            assert_eq!(work.assets[0]["sizeBytes"], json!(bytes.len()));
            assert_eq!(work.assets[0]["sha256"], json!(hash));
            assert_eq!(work.assets[0]["width"], json!(1));
            assert!(work.assets[0].get("data").is_none());
            assert_eq!(inline.get(&hash).map(Vec::as_slice), Some(bytes.as_slice()));
            assert!(
                get_asset(&hash).is_err(),
                "reading does not write asset files"
            );
            let on_disk: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(on_disk["version"], json!(2), "disk stays v2 until a write");

            let mut work = work;
            work.title = "Migrated".to_string();
            save_work(&mut work).unwrap();
            assert_eq!(get_asset(&hash).unwrap(), bytes);
            let on_disk: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(on_disk["version"], json!(3));
            assert!(on_disk["assets"][0].get("data").is_none());
            let reopened = load_work("legacy").unwrap();
            assert_eq!(reopened.title, "Migrated");
            assert_eq!(reopened.assets.len(), 1);
            assert!(
                load_work_with_assets("legacy").unwrap().1.is_empty(),
                "upgraded work has no inline bytes left"
            );
        });
    }

    #[test]
    fn work_storage_limit_counts_document_plus_asset_bytes() {
        with_test_home(|_home| {
            let mut work = empty_work("big", "Big");
            let hash = sha256_hex(b"x");
            for index in 0..5 {
                work.assets.push(json!({
                    "id": format!("asset-{index}"),
                    "name": "big.png",
                    "mimeType": "image/png",
                    "sizeBytes": DESIGN_CANVAS_MAX_ASSET_BYTES,
                    "sha256": hash,
                }));
            }
            let error = save_work(&mut work).unwrap_err();
            assert!(error.0.contains("8 MiB"));
            assert!(!work_path("big").exists());
        });
    }

    #[test]
    fn read_only_projection_is_computed_on_load_and_never_persisted() {
        with_test_home(|_home| {
            let mut work = empty_work("ro-work", "Read only");
            work.archived = Some(true);
            save_work(&mut work).unwrap();
            assert!(
                work.read_only.is_none(),
                "commit strips the read-only projection"
            );
            let on_disk: Value =
                serde_json::from_str(&std::fs::read_to_string(work_path("ro-work")).unwrap())
                    .unwrap();
            assert!(on_disk.get("readOnly").is_none());
            assert_eq!(load_work("ro-work").unwrap().read_only, Some(true));

            let mut restored = load_work("ro-work").unwrap();
            restored.archived = None;
            save_work(&mut restored).unwrap();
            assert_eq!(load_work("ro-work").unwrap().read_only, Some(false));
            let on_disk: Value =
                serde_json::from_str(&std::fs::read_to_string(work_path("ro-work")).unwrap())
                    .unwrap();
            assert!(on_disk.get("readOnly").is_none());
        });
    }

    #[test]
    fn library_write_queue_serializes_concurrent_writers() {
        with_test_home(|_home| {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::mpsc;

            let active = Arc::new(AtomicUsize::new(0));
            let max_active = Arc::new(AtomicUsize::new(0));
            let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (second_ready_tx, second_ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();

            let active_first = active.clone();
            let max_first = max_active.clone();
            let order_first = order.clone();
            let first = std::thread::spawn(move || {
                with_library_write(|| {
                    let current = active_first.fetch_add(1, Ordering::SeqCst) + 1;
                    max_first.fetch_max(current, Ordering::SeqCst);
                    order_first.lock().unwrap().push("first-start");
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    order_first.lock().unwrap().push("first-end");
                    active_first.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
            });
            entered_rx.recv().unwrap();

            let active_second = active.clone();
            let max_second = max_active.clone();
            let order_second = order.clone();
            let second = std::thread::spawn(move || {
                second_ready_tx.send(()).unwrap();
                with_library_write(|| {
                    let current = active_second.fetch_add(1, Ordering::SeqCst) + 1;
                    max_second.fetch_max(current, Ordering::SeqCst);
                    order_second.lock().unwrap().push("second-start");
                    order_second.lock().unwrap().push("second-end");
                    active_second.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
            });
            second_ready_rx.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(*order.lock().unwrap(), vec!["first-start"]);
            assert_eq!(max_active.load(Ordering::SeqCst), 1);

            release_tx.send(()).unwrap();
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
            assert_eq!(max_active.load(Ordering::SeqCst), 1);
            assert_eq!(
                *order.lock().unwrap(),
                vec!["first-start", "first-end", "second-start", "second-end"]
            );
        });
    }
}
