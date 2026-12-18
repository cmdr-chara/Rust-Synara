use super::*;
use crate::commands::{self, ShellCommand};
use crate::ws_client::Client;
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{imageops::FilterType, DynamicImage, ImageFormat, ImageReader};
use rune_image::Pixels;
use serde_json::json;
use std::{collections::HashMap, io::Cursor, path::PathBuf};

const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct LayerImage {
    pub(super) asset: String,
    pub(super) hash: String,
    pub(super) pixels: Pixels,
    filtered: std::sync::Arc<std::sync::Mutex<Option<Filtered>>>,
}

struct Filtered {
    source: (u64, u64),
    filters: Vec<color_filters::Filter>,
    pixels: Pixels,
}

impl LayerImage {
    pub(super) fn new(asset: &str) -> Self {
        Self {
            asset: asset.into(),
            hash: String::new(),
            pixels: Pixels::new(),
            filtered: Default::default(),
        }
    }

    pub(super) fn display(&self, filters: &[color_filters::Filter]) -> Pixels {
        if filters.is_empty() || self.pixels.size().0 == 0 {
            return self.pixels.clone();
        }
        let source = self.pixels.signature();
        let mut cache = self.filtered.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hit) = cache.as_ref() {
            if hit.source == source && hit.filters == filters {
                return hit.pixels.clone();
            }
        }
        let Some((width, height, mut rgba)) = self.pixels.to_rgba() else {
            return self.pixels.clone();
        };
        for pixel in rgba.chunks_exact_mut(4) {
            let input = [pixel[0], pixel[1], pixel[2]].map(|v| f32::from(v) / 255.0);
            let rgb = color_filters::rgb(input, filters).map(|v| (v * 255.0).round() as u8);
            pixel[..3].copy_from_slice(&rgb);
        }
        let pixels = Pixels::from_rgba(width, height, rgba);
        *cache = Some(Filtered {
            source,
            filters: filters.to_vec(),
            pixels: pixels.clone(),
        });
        pixels
    }
}

impl std::fmt::Debug for LayerImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LayerImage").field(&self.asset).finish()
    }
}

impl PartialEq for LayerImage {
    fn eq(&self, other: &Self) -> bool {
        self.asset == other.asset && self.hash == other.hash
    }
}

// Share decoded pixels across layers and live refreshes, dropping them once
// the asset is no longer displayed. Never resolve URLs or local paths from HTML.
pub(super) fn bind(work: &Value, previous: &[CanvasPage], pages: &mut [CanvasPage]) {
    let mut cache: HashMap<_, _> = previous
        .iter()
        .flat_map(|p| &p.frames)
        .flat_map(|f| f.layers.images.values())
        .filter(|image| !image.hash.is_empty())
        .map(|image| (image.hash.clone(), image.pixels.clone()))
        .collect();
    let Some(assets) = work["assets"].as_array() else {
        return;
    };
    for image in pages
        .iter_mut()
        .flat_map(|p| &mut p.frames)
        .flat_map(|f| f.layers.images.values_mut())
    {
        let Some(hash) = assets
            .iter()
            .find(|a| a["id"] == image.asset)
            .and_then(|a| a["sha256"].as_str())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        image.hash = hash.into();
        image.pixels = cache
            .entry(hash.to_owned())
            .or_insert_with(|| {
                let pixels = Pixels::new();
                commands::send(ShellCommand::CanvasLoadImage {
                    work: work["id"].as_str().unwrap_or_default().into(),
                    asset: image.asset.clone(),
                    hash: Some(hash.into()),
                    pixels: pixels.clone(),
                });
                pixels
            })
            .clone();
    }
}

// Library summaries omit asset metadata. Load only visible covers and keep
// a thumbnail instead of retaining every full resolution image in the library.
pub(crate) fn library_cover(work: &CanvasWorkSummary, cover: El) -> El {
    let Some(frame) = &work.preview else {
        return cover;
    };
    if frame.layers.images.is_empty() {
        return cover;
    }
    let id = work.id.clone();
    let images: Vec<_> = frame.layers.images.values().cloned().collect();
    cover
        .key(format!("dc-cover-{id}-{}", work.updated_at))
        .on_visible(move |_: &mut ShellState, visible, _| {
            if visible {
                for image in &images {
                    if image.pixels.size().0 == 0 {
                        commands::send(ShellCommand::CanvasLoadImage {
                            work: id.clone(),
                            asset: image.asset.clone(),
                            hash: None,
                            pixels: image.pixels.clone(),
                        });
                    }
                }
            }
        })
}

fn decode(bytes: &[u8]) -> Result<(DynamicImage, ImageFormat), String> {
    let format = image::guess_format(bytes).map_err(|e| e.to_string())?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return Err("Use a PNG, JPEG, WebP or GIF image.".into());
    }
    let reader = || ImageReader::with_format(Cursor::new(bytes), format);
    let (w, h) = reader().into_dimensions().map_err(|e| e.to_string())?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 40_000_000 {
        return Err("Image dimensions exceed the canvas limit.".into());
    }
    let img = reader().decode().map_err(|e| e.to_string())?;
    Ok((img, format))
}

fn set_pixels(pixels: &Pixels, image: DynamicImage) {
    let rgba = image.into_rgba8();
    pixels.set(rgba.width(), rgba.height(), rgba.into_raw());
}

pub(crate) fn load(
    client: &Client,
    work: String,
    asset: String,
    hash: Option<String>,
    pixels: Pixels,
) -> Result<(), String> {
    let response = client
        .call_result("canvas.getAsset", json!({"workId":work,"assetId":asset}))?
        .ok_or("Missing image data.")?;
    if hash
        .as_ref()
        .is_some_and(|expected| response["sha256"] != *expected)
    {
        return Err("Image changed while loading.".into());
    }
    let data = STANDARD
        .decode(response["data"].as_str().ok_or("Missing image data.")?)
        .map_err(|e| e.to_string())?;
    let mut image = decode(&data)?.0;
    if hash.is_none() && image.width().max(image.height()) > 512 {
        image = image.thumbnail(512, 512);
    }
    set_pixels(&pixels, image);
    Ok(())
}

pub(crate) struct Placement {
    work: String,
    page: String,
    file: Option<PathBuf>,
    parent: Option<String>,
    title: String,
    x: i64,
    y: i64,
}

impl CanvasEditorState {
    pub(super) fn place_image(&mut self, file: Option<PathBuf>, point: Option<[f64; 2]>) {
        if self.read_only {
            return;
        }
        let Some(page) = self.active_page() else {
            return;
        };
        let [sx, sy] = point.unwrap_or(self.stage_size.map(|v| v / 2.0));
        let camera = &page.viewport;
        let x = (sx - camera.x) / camera.zoom;
        let y = (sy - camera.y) / camera.zoom;
        let parent = point.and_then(|_| {
            page.frames.iter().rev().find(|f| {
                !f.hidden
                    && !f.locked
                    && (f.x..=f.x + f.width).contains(&x)
                    && (f.y..=f.y + f.height).contains(&y)
            })
        });
        if parent.is_none() && page.frames.len() >= 48 {
            self.status_msg = "A canvas page holds at most 48 views.".into();
            return;
        }
        let request = Placement {
            file,
            work: self.active_work_id.clone(),
            page: page.id.clone(),
            title: format!("Frame {}", page.frames.len() + 1),
            x: (x - parent.map_or(0.0, |f| f.x) + 0.5).floor() as i64,
            y: (y - parent.map_or(0.0, |f| f.y) + 0.5).floor() as i64,
            parent: parent.map(|f| f.id.clone()),
        };
        self.flush_viewport();
        commands::send(ShellCommand::CanvasPlaceImage(request));
    }
}

fn fit(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let scale = (limit as f64 / width.max(height) as f64).min(1.0);
    let size = |v: u32| (v as f64 * scale).round().max(1.0) as u32;
    (size(width), size(height))
}

impl Placement {
    pub(crate) fn run(
        self,
        client: &Client,
        handle: &rune::AppHandle<ShellState>,
    ) -> Result<(), String> {
        let file = match &self.file {
            Some(path) => path.clone(),
            None => crate::desktop_identity::configured_home_dir()
                .join("paste-cache")
                .join(crate::composer::paste_clipboard_image().ok_or("Copy an image first.")?),
        };
        let name: String = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Image")
            .trim()
            .chars()
            .scan(0, |count, c| {
                *count += c.len_utf16();
                (*count <= 120).then_some(c)
            })
            .collect();
        let data = std::fs::read(&file);
        if self.file.is_none() {
            let _ = std::fs::remove_file(file);
        }
        let mut data = data.map_err(|e| e.to_string())?;
        let (image, mut format) = decode(&data)?;
        let (mut width, mut height) = (image.width(), image.height());
        let mut limit = width.max(height).min(4096);
        while data.len() > MAX_BYTES {
            if limit == 0 {
                return Err("This image is too large for the canvas.".into());
            }
            (width, height) = fit(image.width(), image.height(), limit);
            let reduced = image.resize_exact(width, height, FilterType::Triangle);
            format = ImageFormat::WebP;
            data.clear();
            reduced
                .write_to(&mut Cursor::new(&mut data), format)
                .map_err(|e| e.to_string())?;
            limit = limit * 3 / 4;
        }
        let (w, h) = fit(width, height, 800);
        let asset = format!("img-{}", uuid::Uuid::new_v4());
        let mut style = format!("width:{w}px;height:{h}px;object-fit:cover;display:block");
        if self.parent.is_some() {
            style = format!(
                "position:absolute;left:{}px;top:{}px;{style}",
                self.x, self.y
            );
        }
        if self.work == "work-local" {
            handle.update(move |s, tx| {
                let cs = &mut s.canvas;
                if cs.read_only
                    || cs.active_work_id != self.work
                    || cs.active_page().is_none_or(|p| p.id != self.page)
                {
                    return;
                }
                let page = cs.active_page_mut().unwrap();
                let frame = if let Some(parent) = &self.parent {
                    let Some(frame) = page
                        .frames
                        .iter_mut()
                        .find(|f| &f.id == parent && !f.locked)
                    else {
                        return;
                    };
                    frame
                } else {
                    let frame = parse_frame(&self.frame(w, h, ""), format!("frame-{asset}"));
                    page.frames.push(frame);
                    page.frames.last_mut().unwrap()
                };
                let layer = LayerImage::new(&asset);
                set_pixels(&layer.pixels, image);
                frame.layers.images.insert(asset.clone(), layer);
                frame.layers.roots.push(asset.clone());
                frame.layers.nodes.push(DesignLayer::Element {
                    id: asset.clone(),
                    tag: "img".into(),
                    style,
                    children: vec![],
                });
                let id = frame.id.clone();
                cs.record_preview();
                cs.select_created(id, self.parent.map(|_| asset), tx);
            });
            return Ok(());
        }
        let alt = name
            .replace('&', "&amp;")
            .replace('"', "")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let html = format!(r#"<img src="synara-asset:{asset}" alt="{alt}" style="{style}">"#);
        client
            .call_result(
                "canvas.importImage",
                json!({
                    "workId": self.work,
                    "assetId": asset,
                    "name": name,
                    "mimeType": format.to_mime_type(),
                    "data": STANDARD.encode(data)
                }),
            )?
            .ok_or("Missing image upload confirmation.")?;
        if let Some(parent) = self.parent {
            commands::canvas_write(
                client,
                handle,
                "canvas.editLayers",
                json!({
                    "workId":self.work,"frameId":parent,"mutationId":uuid::Uuid::new_v4().to_string(),
                    "operations":[{"type":"insert_html","html":html}]
                }),
            );
        } else {
            commands::canvas_write(client, handle, "canvas.putFrame", self.frame(w, h, &html));
        }
        Ok(())
    }

    fn frame(&self, w: u32, h: u32, html: &str) -> Value {
        json!({"workId":self.work,"pageId":self.page,"title":self.title,"style":"background:#ffffff",
            "x":self.x,"y":self.y,"width":w.max(16),"height":h.max(16),"html":html})
    }
}

#[test]
fn filtered_pixels_refresh_when_source_or_effect_changes() {
    let layer = LayerImage::new("photo");
    let invert = parse_inline_style("filter:invert(100%)").filters;
    let gray = parse_inline_style("filter:grayscale(1)").filters;
    assert_eq!(layer.display(&invert).size().0, 0);
    layer.pixels.set(1, 1, vec![255, 0, 0, 255]);
    let cyan = layer.display(&invert);
    assert_eq!(cyan.rgba(), [0, 255, 255, 255]);
    assert_eq!(layer.display(&invert).signature(), cyan.signature());
    assert_eq!(layer.display(&gray).rgba(), [54, 54, 54, 255]);
    assert_eq!(layer.display(&[]).rgba(), [255, 0, 0, 255]);
    layer.pixels.set(1, 1, vec![0, 255, 0, 255]);
    assert_eq!(layer.display(&gray).rgba(), [182, 182, 182, 255]);
}

#[test]
fn canvas_image_formats_and_preview_pixels() {
    assert_eq!(fit(1600, 1200, 800), (800, 600));
    assert_eq!(fit(50, 100, 800), (50, 100));
    let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(32, 32, image::Rgb([255, 0, 0])));
    let mut cs = CanvasEditorState::default();
    let frame = parse_frame(
        &json!({
            "width": 32, "height": 32,
            "layers":{"roots":["logo"],"nodes":[{"type":"element","id":"logo","tag":"img",
            "attributes":{"src":"synara-asset:icon","style":"width:32px;height:32px"}}]}
        }),
        "a".into(),
    );
    for format in [
        ImageFormat::Jpeg,
        ImageFormat::Gif,
        ImageFormat::WebP,
        ImageFormat::Png,
    ] {
        let mut data = Cursor::new(Vec::new());
        img.write_to(&mut data, format).unwrap();
        let (decoded, actual) = decode(data.get_ref()).unwrap();
        assert_eq!(actual, format);
        set_pixels(&frame.layers.images["logo"].pixels, decoded);
    }
    cs.pages[0].frames = vec![frame];
    let mut rt = rune::Runtime::new(
        cs,
        |cs: &CanvasEditorState, _: &mut rune::Cx<_>| {
            preview::tile(cs, &cs.pages[0].frames[0], &crate::theme::of(false))
        },
        (40.0, 40.0),
        rune::Env::new(false, 1.0),
    );
    rt.frame(0.0);
    let pixels = rt
        .capture_subtree_pixels("canvas-selection-preview")
        .unwrap();
    let offset = (20 * pixels.size().0 as usize + 20) * 4;
    assert_eq!(&pixels.rgba()[offset..offset + 3], &[255, 0, 0]);
}
