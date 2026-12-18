use super::*;
use std::io::{Cursor, Write};
use std::os::unix::fs::OpenOptionsExt;

// The helper puts a single PNG in the private paste cache. Only unsent
// captures have a matching draft record. Never follow a path from JSON.
fn record_path(name: &str) -> Option<PathBuf> {
    let id = name.strip_prefix("appsnap-")?.strip_suffix(".png")?;
    uuid::Uuid::parse_str(id).ok()?;
    Some(cache().join(format!("{name}.json")))
}

pub(super) fn save(event: &Value, thread: &Option<String>) -> std::io::Result<()> {
    let Some(path) = event["name"].as_str().and_then(record_path) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let draft = json!({
        "threadId":thread,
        "source":{
            "kind":"appsnap",
            "captureId":event["id"],
            "capturedAt":event["capturedAt"],
            "appName":event["sourceAppName"],
            "bundleIdentifier":event["sourceBundleIdentifier"],
            "windowTitle":event["sourceWindowTitle"]
        }
    });
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(draft.to_string().as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

pub(crate) fn forget(name: &str) {
    if let Some(path) = record_path(name) {
        if std::fs::remove_file(path).is_ok() {
            let _ = std::fs::remove_file(cache().join(name));
        }
    }
}

fn read(path: &Path) -> Option<(Option<String>, Value)> {
    let name = path.file_name()?.to_str()?.strip_suffix(".json")?;
    if record_path(name)? != path {
        return None;
    }
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 65536 {
        return None;
    }
    let draft: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let thread: Option<String> = serde_json::from_value(draft.get("threadId")?.clone()).ok()?;
    let source = &draft["source"];
    let event = json!({
        "name":name, "path":cache().join(name), "id":source["captureId"],
        "capturedAt":source["capturedAt"], "sourceAppName":source["appName"],
        "sourceBundleIdentifier":source["bundleIdentifier"], "sourceWindowTitle":source["windowTitle"]
    });
    listener::valid_capture(&event, &cache()).then_some((thread, event))
}

pub(crate) fn restore(s: &mut ShellState) {
    let Ok(entries) = std::fs::read_dir(cache()) else {
        return;
    };
    let mut drafts: Vec<_> = entries
        .flatten()
        .filter_map(|entry| read(&entry.path()))
        .collect();
    drafts.sort_by(|a, b| a.1["capturedAt"].as_str().cmp(&b.1["capturedAt"].as_str()));
    for (thread, event) in drafts {
        insert(s, thread, event);
    }
}

fn capture_label(value: &str, title: bool) -> String {
    let (limit, fallback) = if title { (80, "window") } else { (40, "app") };
    let compact = value
        .split(|c: char| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '\u{feff}')
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if compact.is_empty() {
        return fallback.to_owned();
    }
    // JS slice counts UTF-16 units. The URL encoder replaces a split surrogate.
    let units = compact.encode_utf16().take(limit).collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

pub(crate) fn upload(
    name: &str,
    bytes: Vec<u8>,
) -> Result<(String, &'static str, Vec<u8>), String> {
    let Some((_, source)) = record_path(name).and_then(|path| read(&path)) else {
        return Ok((name.to_owned(), "image/png", bytes));
    };
    prepare(&source, bytes)
}

fn prepare(source: &Value, bytes: Vec<u8>) -> Result<(String, &'static str, Vec<u8>), String> {
    const EDGE: u32 = 1536;
    let timestamp = source["capturedAt"]
        .as_str()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        .map(|date| {
            date.to_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .unwrap_or_else(|| "unknown time".into());
    let app = capture_label(source["sourceAppName"].as_str().unwrap_or_default(), false);
    let title = capture_label(
        source["sourceWindowTitle"].as_str().unwrap_or_default(),
        true,
    );
    let base = format!("AppSnap - {app} - {title} - {timestamp}");
    let reader = image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png);
    let (w, h) = reader.into_dimensions().map_err(|e| e.to_string())?;
    if w.max(h) <= EDGE {
        return Ok((format!("{base}.png"), "image/png", bytes));
    }
    if w.max(h) > 16384 || u64::from(w) * u64::from(h) > 64_000_000 {
        return Err("This window is too large to attach.".into());
    }
    let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    let mut output = Cursor::new(Vec::new());
    image
        .resize(EDGE, EDGE, image::imageops::FilterType::Triangle)
        .write_to(&mut output, image::ImageFormat::WebP)
        .map_err(|e| e.to_string())?;
    Ok((format!("{base}.webp"), "image/webp", output.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_capture_uses_model_dimensions_and_a_compact_utc_name() {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2048, 256)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let source = json!({"sourceAppName":" Preview / QA ", "sourceWindowTitle":"A\nB", "capturedAt":"2026-10-15T14:02:05+02:00"});
        let (name, mime, data) = prepare(&source, bytes.into_inner()).unwrap();
        assert_eq!(
            name,
            "AppSnap - Preview QA - A B - 2026-10-15T12:02:05.000Z.webp"
        );
        assert_eq!(mime, "image/webp");
        let result = image::load_from_memory(&data).unwrap();
        assert_eq!((result.width(), result.height()), (1536, 192));
    }
}
