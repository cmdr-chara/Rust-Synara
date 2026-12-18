use super::*;
use image::{DynamicImage, ImageFormat, RgbaImage};
use miniz_oxide::deflate::compress_to_vec_zlib;
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, TextStr};
use std::io::{Cursor, Write};
use std::path::Path;

pub(crate) enum Job {
    Selection(Selection),
    Preview(String, Vec<CanvasPage>, WorkFormat),
    Document(String, WorkFormat),
}

pub(crate) enum WorkFormat {
    Png(String),
    Pdf,
    Editable,
}

pub(crate) struct Selection {
    pub(super) targets: Vec<(DesignFrame, Vec<Entry>)>,
    pub(super) combined: bool,
}

impl Job {
    pub(crate) fn save(self) -> Result<String, String> {
        let home = std::env::home_dir().ok_or("Missing home directory")?;
        let desktop = home.join("Desktop");
        std::fs::create_dir_all(&desktop).map_err(|e| e.to_string())?;
        let count = match self {
            Self::Selection(selection) => selection.save_into(&desktop)?,
            Self::Preview(title, pages, format) => {
                save_pages(&desktop, title, pages, format)?;
                1
            }
            Self::Document(id, format) => {
                let client = crate::commands::shared_client().ok_or("Server disconnected.")?;
                let snapshot = client
                    .call_result("canvas.get", json!({"id":id}))?
                    .ok_or("Missing canvas")?;
                let work = &snapshot["work"];
                if matches!(format, WorkFormat::Editable) {
                    let data = serde_json::to_vec_pretty(work).map_err(|e| e.to_string())?;
                    save_file(
                        &desktop,
                        work["title"].as_str().ok_or("Missing title")?,
                        "synara-canvas.json",
                        &data,
                    )?;
                } else {
                    let (title, mut pages) =
                        parse_canvas_work(&snapshot).ok_or("Invalid canvas")?;
                    if let WorkFormat::Png(page) = &format {
                        pages.retain(|p| p.id == *page);
                    }
                    let mut cache = HashMap::new();
                    for image in pages
                        .iter_mut()
                        .flat_map(|p| &mut p.frames)
                        .flat_map(|frame| frame.layers.images.values_mut())
                    {
                        if let Some(pixels) = cache.get(&image.asset) {
                            image.pixels = rune_image::Pixels::clone(pixels);
                            continue;
                        }
                        let hash = work["assets"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|asset| asset["id"] == image.asset)
                            .and_then(|asset| asset["sha256"].as_str())
                            .ok_or("Missing image asset")?;
                        images::load(
                            &client,
                            id.clone(),
                            image.asset.clone(),
                            Some(hash.into()),
                            image.pixels.clone(),
                        )?;
                        cache.insert(image.asset.clone(), image.pixels.clone());
                    }
                    save_pages(&desktop, title, pages, format)?;
                }
                1
            }
        };
        Ok(format!(
            "Exported {count} {} to Desktop",
            if count == 1 { "file" } else { "files" }
        ))
    }
}

pub(in crate::design_canvas) fn page_png(page: CanvasPage) -> Result<Vec<u8>, String> {
    let image = raster_canvas(page.frames, 1., true)?;
    let mut bytes = Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(bytes.into_inner())
}

fn save_pages(
    dir: &Path,
    title: String,
    pages: Vec<CanvasPage>,
    format: WorkFormat,
) -> Result<(), String> {
    match format {
        WorkFormat::Png(id) => {
            let page = pages
                .into_iter()
                .find(|p| p.id == id)
                .ok_or("Missing page")?;
            let name = format!("{title}-{}", page.title);
            save_file(dir, &name, "png", &page_png(page)?)
        }
        WorkFormat::Pdf => save_file(dir, &title, "pdf", &document_pdf(pages, &title)?),
        WorkFormat::Editable => Err("Save the canvas first.".into()),
    }
}

impl Selection {
    fn save_into(self, dir: &Path) -> Result<usize, String> {
        if self.combined {
            let quality = self
                .targets
                .iter()
                .flat_map(|(_, entries)| entries)
                .filter(|entry| entry.format == "pdf")
                .map(|e| e.quality.unwrap_or_default())
                .max()
                .unwrap_or_default();
            let mut frames: Vec<_> = self.targets.into_iter().map(|(target, _)| target).collect();
            sort_pages(&mut frames);
            let data = pdf(&frames, quality, "Combined")?;
            save_file(dir, "Combined", "pdf", &data)?;
            return Ok(1);
        }
        let mut count = 0;
        for (target, entries) in self.targets {
            for entry in entries {
                let data = encode(&target, &entry)?;
                save_file(
                    dir,
                    &format!("{}{}", target.title, entry.suffix),
                    &entry.format,
                    &data,
                )?;
                count += 1;
            }
        }
        Ok(count)
    }
}

fn save_file(dir: &Path, title: &str, format: &str, bytes: &[u8]) -> Result<(), String> {
    let title = title
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>();
    let title = title.trim().trim_start_matches('.').trim();
    let title = if title.is_empty() { "Export" } else { title };
    let end = title.floor_char_boundary(title.len().min(230));
    let title = &title[..end];
    for n in 0..10000 {
        let name = if n == 0 {
            format!("{title}.{format}")
        } else {
            format!("{title} ({n}).{format}")
        };
        let path = dir.join(name);
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes).and_then(|_| file.flush()) {
                    drop(file);
                    let _ = std::fs::remove_file(path);
                    return Err(e.to_string());
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("No unused export name found.".into())
}

fn encode(target: &DesignFrame, entry: &Entry) -> Result<Vec<u8>, String> {
    let format = match entry.format.as_str() {
        "pdf" => {
            return pdf(
                std::slice::from_ref(target),
                entry.quality.unwrap_or_default(),
                &target.title,
            )
        }
        "png" => ImageFormat::Png,
        "webp" => ImageFormat::WebP,
        "avif" => ImageFormat::Avif,
        "jpg" => ImageFormat::Jpeg,
        _ => return Err("Unsupported image format. Select PNG, JPG, WebP, AVIF or PDF.".into()),
    };
    let (n, unit) = scale(&entry.scale).ok_or("Invalid export size")?;
    let factor = match unit {
        'w' => n / target.width.max(1.),
        'h' => n / target.height.max(1.),
        'p' => n / target.width.min(target.height).max(1.),
        _ => n,
    };
    let image = raster_canvas(vec![target.clone()], factor, false)?;
    if format == ImageFormat::Avif {
        let mut bytes = Vec::new();
        let encoder = image::codecs::avif::AvifEncoder::new_with_speed_quality(&mut bytes, 6, 90);
        image
            .write_with_encoder(encoder)
            .map_err(|e| e.to_string())?;
        return Ok(bytes);
    }
    if format == ImageFormat::Jpeg {
        return jpeg(image, 90);
    }
    let mut data = Cursor::new(Vec::new());
    image
        .write_to(&mut data, format)
        .map_err(|e| e.to_string())?;
    Ok(data.into_inner())
}

fn jpeg(mut image: RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    // Match the white background of the web editor's opaque export.
    for pixel in image.pixels_mut() {
        let a = pixel[3] as u16;
        for channel in &mut pixel.0[..3] {
            *channel = ((*channel as u16 * a + 127) / 255 + 255 - a) as u8;
        }
    }
    let rgb = DynamicImage::ImageRgba8(image).into_rgb8();
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
        .encode_image(&rgb)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

fn sort_pages(frames: &mut [DesignFrame]) {
    frames.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
    let mut row = 0;
    for index in 1..frames.len() {
        let head = &frames[row];
        let node = &frames[index];
        let overlap = (head.y + head.height).min(node.y + node.height) - node.y;
        if overlap < 0.15 * head.height.min(node.height) {
            frames[row..index].sort_by(|a, b| a.x.total_cmp(&b.x));
            row = index;
        }
    }
    frames[row..].sort_by(|a, b| a.x.total_cmp(&b.x));
}

fn pdf(frames: &[DesignFrame], quality: Quality, title: &str) -> Result<Vec<u8>, String> {
    let (factor, lossy) = match quality {
        Quality::High => (2., None),
        Quality::Medium => (1.5, Some(80)),
        Quality::Low => (1., Some(60)),
    };
    let targets = frames.iter().map(|frame| {
        let image = raster_canvas(vec![frame.clone()], factor, false)?;
        Ok((image, frame.width, frame.height))
    });
    write_pdf(title, lossy, targets)
}

fn document_pdf(pages: Vec<CanvasPage>, title: &str) -> Result<Vec<u8>, String> {
    let budget = (64_000_000 / pages.len().max(1)) as f64;
    let targets = pages.into_iter().map(|page| {
        let (_, _, width, height) = canvas_bounds(&page.frames, true);
        let scale = (budget / (width * height)).sqrt().min(1.);
        let image = raster_canvas(page.frames, scale, true)?;
        Ok((image, width, height))
    });
    write_pdf(title, None, targets)
}

fn write_pdf(
    title: &str,
    lossy: Option<u8>,
    targets: impl Iterator<Item = Result<(RgbaImage, f64, f64), String>>,
) -> Result<Vec<u8>, String> {
    let mut pdf = Pdf::new();
    let mut next = Ref::new(1);
    let catalog = next.bump();
    let tree = next.bump();
    pdf.catalog(catalog).pages(tree);
    pdf.document_info(next.bump()).title(TextStr(title));
    let mut pages = Vec::new();
    for target in targets {
        let (image, width, height) = target?;
        let (w, h) = image.dimensions();
        let (data, filter, alpha) = if let Some(q) = lossy {
            (jpeg(image, q)?, Filter::DctDecode, None)
        } else {
            let alpha = image.pixels().any(|pixel| pixel[3] != 255).then(|| {
                let bytes: Vec<_> = image.pixels().map(|pixel| pixel[3]).collect();
                compress_to_vec_zlib(&bytes, 6)
            });
            let rgb = DynamicImage::ImageRgba8(image).into_rgb8();
            (
                compress_to_vec_zlib(rgb.as_raw(), 6),
                Filter::FlateDecode,
                alpha,
            )
        };
        let id = next.bump();
        let mask = next.bump();
        let mut object = pdf.image_xobject(id, &data);
        object
            .width(w as i32)
            .height(h as i32)
            .bits_per_component(8);
        object.filter(filter);
        object.color_space().device_rgb();
        if alpha.is_some() {
            object.s_mask(mask);
        }
        object.finish();
        if let Some(alpha) = alpha {
            let mut smask = pdf.image_xobject(mask, &alpha);
            smask.width(w as i32).height(h as i32).bits_per_component(8);
            smask.color_space().device_gray();
            smask.filter(Filter::FlateDecode);
        }
        let page_id = next.bump();
        let content_id = next.bump();
        let name = Name(b"Frame");
        let points = 0.75_f64.min(14400. / width.max(height));
        let width = (width * points) as f32;
        let height = (height * points) as f32;
        let mut page = pdf.page(page_id);
        page.parent(tree)
            .media_box(Rect::new(0., 0., width, height))
            .contents(content_id);
        page.resources().x_objects().pair(name, id);
        page.finish();
        let mut content = Content::new();
        content
            .transform([width, 0., 0., height, 0., 0.])
            .x_object(name);
        pdf.stream(content_id, &content.finish());
        pages.push(page_id);
    }
    pdf.pages(tree).count(pages.len() as i32).kids(pages);
    Ok(pdf.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_sizes_formats_and_safe_filenames() {
        let target = parse_frame(
            &json!({"width":80,"height":40,"style":"background:transparent"}),
            "tile".into(),
        );
        for (format, size, w, h) in [
            ("jpg", "60p", 120, 60),
            ("webp", "30h", 60, 30),
            ("png", "100w", 100, 50),
            ("png", ".75x", 60, 30),
        ] {
            let bytes = encode(&target, &Entry::new(format, size)).unwrap();
            let image = image::load_from_memory(&bytes).unwrap().into_rgba8();
            assert_eq!(image.dimensions(), (w, h));
            if format == "jpg" {
                assert_eq!(image.get_pixel(0, 0).0, [255; 4]);
            }
        }
        let avif = encode(&target, &Entry::new("avif", "2x")).unwrap();
        assert_eq!(&avif[4..12], b"ftypavif");
        let ispe = avif.windows(4).position(|tag| tag == b"ispe").unwrap();
        assert_eq!(&avif[ispe + 8..ispe + 16], &[0, 0, 0, 160, 0, 0, 0, 80]);
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        save_file(&dir, "../Poster", "png", b"first").unwrap();
        save_file(&dir, "../Poster", "png", b"second").unwrap();
        assert_eq!(std::fs::read(dir.join("_Poster.png")).unwrap(), b"first");
        assert_eq!(
            std::fs::read(dir.join("_Poster (1).png")).unwrap(),
            b"second"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn document_keeps_blank_pages_and_uses_canvas_padding() {
        let mut pages = CanvasEditorState::default().pages;
        pages[0].frames = vec![parse_frame(&json!({"width":96,"height":56}), "box".into())];
        let mut blank = pages[0].clone();
        blank.frames.clear();
        pages.push(blank);
        let data = document_pdf(pages, "Design").unwrap();
        let content = String::from_utf8_lossy(&data);
        assert!(content.contains("/MediaBox [0 0 120 90]"));
        assert!(content.contains("/MediaBox [0 0 600 450]"));
    }

    #[test]
    fn combined_pages_use_reading_order_and_css_to_point_units() {
        let mut frames: Vec<_> = [(0, 160), (160, 0), (0, 8)]
            .into_iter()
            .map(|(x, y)| {
                parse_frame(
                    &json!({
                        "x":x,"y":y,"width":80,"height":40,"style":"background:#ff0000"
                    }),
                    format!("{x}-{y}"),
                )
            })
            .collect();
        sort_pages(&mut frames);
        assert_eq!(
            frames.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["0-8", "160-0", "0-160"]
        );
        for quality in [Quality::Low, Quality::Medium, Quality::High] {
            let bytes = pdf(&frames, quality, "Combined").unwrap();
            let content = String::from_utf8_lossy(&bytes);
            assert_eq!(content.matches("/MediaBox [0 0 60 30]").count(), 3);
            assert_eq!(content.contains("/DCTDecode"), quality != Quality::High);
        }
    }
}
