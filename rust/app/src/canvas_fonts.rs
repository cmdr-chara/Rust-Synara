//! Google Fonts catalog and download-once WOFF2 store for design canvas works.
//!
//! Port of upstream `canvasFonts.ts`: the catalog is fetched from
//! fonts.google.com, cached under `design-canvases/fonts/catalog.json` for a
//! week (with a 60-second retry backoff after failures), and degraded to stale
//! cache or `available: false` offline. `download` turns the family's Latin
//! WOFF2 files into work asset uploads, reusing the on-disk CSS and file cache.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::acp_runner::err;
use crate::todo::WsErr;

const METADATA_ORIGIN: &str = "https://fonts.google.com";
const CSS_ORIGIN: &str = "https://fonts.googleapis.com";
const FILE_ORIGIN: &str = "https://fonts.gstatic.com";
const CHROME_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";
const CATALOG_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const CATALOG_RETRY_MS: i64 = 60 * 1000;
const MAX_CATALOG_FAMILIES: usize = 2_000;
const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_FAMILY_BYTES: usize = 3 * 1024 * 1024;

struct HttpPolicy {
    origin: &'static str,
    timeout_ms: u64,
    max_response_bytes: usize,
}

const METADATA_POLICY: HttpPolicy = HttpPolicy {
    origin: METADATA_ORIGIN,
    timeout_ms: 20_000,
    max_response_bytes: 16 * 1024 * 1024,
};
const CSS_POLICY: HttpPolicy = HttpPolicy {
    origin: CSS_ORIGIN,
    timeout_ms: 15_000,
    max_response_bytes: 512 * 1024,
};
const FILE_POLICY: HttpPolicy = HttpPolicy {
    origin: FILE_ORIGIN,
    timeout_ms: 30_000,
    max_response_bytes: MAX_FILE_BYTES,
};

#[derive(Debug, Clone)]
pub(crate) struct FontHttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub timeout_ms: u64,
    pub max_response_bytes: usize,
    pub allowed_origin: String,
}

#[derive(Debug, Clone)]
pub(crate) struct FontHttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) enum FontHttpError {
    ResponseTooLarge,
    Failed,
}

pub(crate) trait FontHttp: Send + Sync {
    fn request(&self, request: &FontHttpRequest) -> Result<FontHttpResponse, FontHttpError>;
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn family_name_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^[\p{L}\p{N}](?:[\p{L}\p{N} ._'&-]{0,118}[\p{L}\p{N}._'&-])?$").unwrap()
    })
}

fn weight_key_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^([0-9]{1,4})(i?)$").unwrap())
}

fn face_weight_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[0-9]{3}(?: [0-9]{3})?$").unwrap())
}

fn range_token_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^[Uu]\+([0-9A-Fa-f?]{1,6})(?:-([0-9A-Fa-f]{1,6}))?$").unwrap()
    })
}

fn clamp_weight(weight: i64) -> i64 {
    weight.clamp(100, 900)
}

fn listed_weights(fonts: &Value, italic: bool) -> Vec<i64> {
    let Some(map) = fonts.as_object() else {
        return Vec::new();
    };
    let mut weights: HashSet<i64> = HashSet::new();
    for key in map.keys() {
        let Some(caps) = weight_key_re().captures(key) else {
            continue;
        };
        if (caps.get(2).map(|m| m.as_str()) == Some("i")) != italic {
            continue;
        }
        let Ok(weight) = caps[1].parse::<i64>() else {
            continue;
        };
        if (100..=900).contains(&weight) {
            weights.insert(weight);
        }
    }
    let mut out: Vec<i64> = weights.into_iter().collect();
    out.sort_unstable();
    out
}

fn catalog_entry(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let family = obj.get("family")?.as_str()?;
    if !family_name_re().is_match(family) {
        return None;
    }
    let fonts = obj.get("fonts")?;
    if !fonts.is_object() {
        return None;
    }
    let subsets = obj.get("subsets")?.as_array()?;
    if !subsets.iter().any(|s| s.as_str() == Some("latin")) {
        return None;
    }
    let category = obj.get("category").and_then(Value::as_str).unwrap_or("Other");
    let upright = listed_weights(fonts, false);
    let italic = listed_weights(fonts, true);
    let wght = obj
        .get("axes")
        .and_then(Value::as_array)
        .and_then(|axes| {
            axes.iter()
                .find(|axis| {
                    axis.as_object()
                        .and_then(|o| o.get("tag"))
                        .and_then(Value::as_str)
                        == Some("wght")
                })
                .cloned()
        });
    if let Some(axis) = wght {
        let min = axis.get("min").and_then(Value::as_f64);
        let max = axis.get("max").and_then(Value::as_f64);
        if let (Some(min), Some(max)) = (min, max) {
            if min.is_finite() && max.is_finite() {
                let min = clamp_weight(min.ceil() as i64);
                let max = clamp_weight(max.floor() as i64);
                if min < max {
                    let mut weights = vec![min];
                    for w in [200, 300, 400, 500, 600, 700, 800] {
                        if w > min && w < max {
                            weights.push(w);
                        }
                    }
                    weights.push(max);
                    let upright_out = if !upright.is_empty() || italic.is_empty() {
                        weights.clone()
                    } else {
                        Vec::new()
                    };
                    let italic_out = if !italic.is_empty() {
                        weights
                    } else {
                        Vec::new()
                    };
                    return Some(json!({
                        "family": family,
                        "category": category,
                        "axis": {"min": min, "max": max},
                        "upright": upright_out,
                        "italic": italic_out,
                    }));
                }
            }
        }
    }
    if upright.is_empty() && italic.is_empty() {
        return None;
    }
    Some(json!({
        "family": family,
        "category": category,
        "axis": Value::Null,
        "upright": upright,
        "italic": italic,
    }))
}

fn strip_xssi(text: &str) -> &str {
    let Some(rest) = text.strip_prefix(")]}'") else {
        return text;
    };
    match rest.find('\n') {
        Some(pos) => &rest[pos + 1..],
        None => text,
    }
}

fn parse_metadata(text: &str) -> Result<Vec<Value>, WsErr> {
    let stripped = strip_xssi(text);
    let json: Value = serde_json::from_str(stripped)
        .map_err(|e| err(format!("Google Fonts metadata parse: {e}")))?;
    let list = json
        .as_object()
        .and_then(|o| o.get("familyMetadataList"))
        .and_then(Value::as_array)
        .ok_or_else(|| err("Google Fonts metadata has no family list."))?;
    let mut ranked: Vec<(f64, Value)> = Vec::new();
    for raw in list {
        if !raw.is_object() {
            continue;
        }
        let rank = raw
            .get("popularity")
            .and_then(Value::as_f64)
            .unwrap_or(f64::INFINITY);
        if let Some(entry) = catalog_entry(raw) {
            ranked.push((rank, entry));
        }
    }
    ranked.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let fa = a.1.get("family").and_then(Value::as_str).unwrap_or("");
                let fb = b.1.get("family").and_then(Value::as_str).unwrap_or("");
                fa.cmp(fb)
            })
    });
    let mut seen = HashSet::new();
    let entries: Vec<Value> = ranked
        .into_iter()
        .map(|(_, entry)| entry)
        .filter(|entry| {
            let key = entry
                .get("family")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            seen.insert(key)
        })
        .take(MAX_CATALOG_FAMILIES)
        .collect();
    if entries.is_empty() {
        return Err(err("Google Fonts metadata listed no usable families."));
    }
    Ok(entries)
}

fn to_family(entry: &Value) -> Value {
    let upright = entry
        .get("upright")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let italic = entry
        .get("italic")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let weights = if !upright.is_empty() {
        upright
    } else {
        italic.clone()
    };
    json!({
        "family": entry.get("family").cloned().unwrap_or(Value::Null),
        "category": entry.get("category").cloned().unwrap_or(Value::Null),
        "weights": weights,
        "italic": !italic.is_empty(),
        "variable": entry.get("axis").is_some_and(|axis| !axis.is_null()),
    })
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric()
            || matches!(ch, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

fn css_url(entry: &Value) -> String {
    let family = entry.get("family").and_then(Value::as_str).unwrap_or("");
    let range = entry
        .get("axis")
        .filter(|axis| !axis.is_null())
        .map(|axis| {
            format!(
                "{}..{}",
                axis.get("min").and_then(Value::as_i64).unwrap_or(100),
                axis.get("max").and_then(Value::as_i64).unwrap_or(900)
            )
        });
    let style_weights = |weights: Option<&Value>| -> Vec<String> {
        let list = weights.and_then(Value::as_array).cloned().unwrap_or_default();
        if list.is_empty() {
            return Vec::new();
        }
        match &range {
            Some(range) => vec![range.clone()],
            None => list
                .iter()
                .filter_map(|w| w.as_i64().map(|v| v.to_string()))
                .collect(),
        }
    };
    let upright = style_weights(entry.get("upright"));
    let italic = style_weights(entry.get("italic"));
    let axes = if italic.is_empty() {
        format!("wght@{}", upright.join(";"))
    } else {
        let mut parts: Vec<String> = upright.iter().map(|w| format!("0,{w}")).collect();
        parts.extend(italic.iter().map(|w| format!("1,{w}")));
        format!("ital,wght@{}", parts.join(";"))
    };
    let name = encode_uri_component(family).replace("%20", "+");
    format!("{CSS_ORIGIN}/css2?family={name}:{axes}&display=swap")
}

fn range_includes(unicode_range: &str, code_point: u32) -> bool {
    unicode_range.split(',').any(|token| {
        let Some(caps) = range_token_re().captures(token.trim()) else {
            return false;
        };
        let start_raw = caps[1].replace('?', "0");
        let end_src = caps.get(2).map(|m| m.as_str()).unwrap_or(&caps[1]);
        let end_raw = end_src.replace('?', "F");
        let Ok(start) = u32::from_str_radix(&start_raw, 16) else {
            return false;
        };
        let Ok(end) = u32::from_str_radix(&end_raw, 16) else {
            return false;
        };
        code_point >= start && code_point <= end
    })
}

fn font_slug(family: &str) -> String {
    let lower = family.to_lowercase();
    let mut raw_slug = String::new();
    let mut pending_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if pending_dash && !raw_slug.is_empty() {
                raw_slug.push('-');
            }
            pending_dash = false;
            raw_slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    let slug: String = raw_slug.chars().take(48).collect();
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() {
        sha256_hex(family.as_bytes())[..12].to_string()
    } else {
        slug
    }
}

fn url_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let end = rest
        .find(|c| matches!(c, '/' | '\\' | '?' | '#'))
        .unwrap_or(rest.len());
    let mut authority = &rest[..end];
    if authority.is_empty() {
        return None;
    }
    if authority.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if let Some(at) = authority.rfind('@') {
        authority = &authority[at + 1..];
    }
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(bracket_rest) = authority.strip_prefix('[') {
        let close = bracket_rest.find(']')?;
        let host = &authority[..close + 2];
        let after = &bracket_rest[close + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p.to_string())
        } else {
            return None;
        };
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => {
                if host.contains(':') {
                    return None;
                }
                (host.to_string(), Some(port.to_string()))
            }
            None => (authority.to_string(), None),
        }
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let port = match port {
        None => None,
        Some(p) if p.is_empty() => None,
        Some(p) if p.chars().all(|c| c.is_ascii_digit()) => {
            let n: u32 = p.parse().ok()?;
            if n > 65_535 {
                return None;
            }
            Some(n)
        }
        Some(_) => return None,
    };
    let port = match (scheme.as_str(), port) {
        ("https", Some(443)) | ("http", Some(80)) => None,
        (_, other) => other,
    };
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

fn skip_ws_at(source: &str, mut index: usize) -> usize {
    while index < source.len() {
        let Some(ch) = source[index..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    index
}

fn extract_woff2_url(src: &str) -> Option<String> {
    let lower = src.to_ascii_lowercase();
    let bytes = src.as_bytes();
    let mut search = 0usize;
    while search < src.len() {
        let Some(rel) = lower[search..].find("url(") else {
            break;
        };
        let start = search + rel;
        let mut index = skip_ws_at(src, start + 4);
        let quote = match bytes.get(index).copied() {
            Some(q @ (b'\'' | b'"')) => {
                index += 1;
                Some(q)
            }
            _ => None,
        };
        let url_start = index;
        while index < src.len() {
            let Some(ch) = src[index..].chars().next() else {
                break;
            };
            if matches!(ch, '\'' | '"' | ')') || ch.is_whitespace() {
                break;
            }
            index += ch.len_utf8();
        }
        let url_end = index;
        if url_end > url_start {
            let url = &src[url_start..url_end];
            let scheme_ok = url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://");
            if scheme_ok {
                if let Some(q) = quote {
                    if bytes.get(index).copied() != Some(q) {
                        search = start + 4;
                        continue;
                    }
                    index += 1;
                }
                index = skip_ws_at(src, index);
                if bytes.get(index).copied() == Some(b')') {
                    index += 1;
                    index = skip_ws_at(src, index);
                    if lower[index..].starts_with("format(") {
                        index += "format(".len();
                        index = skip_ws_at(src, index);
                        if matches!(bytes.get(index).copied(), Some(b'\'') | Some(b'"')) {
                            index += 1;
                        }
                        if lower[index..].starts_with("woff2") {
                            index += "woff2".len();
                            if matches!(bytes.get(index).copied(), Some(b'\'') | Some(b'"')) {
                                index += 1;
                            }
                            index = skip_ws_at(src, index);
                            if bytes.get(index).copied() == Some(b')') {
                                return Some(url.to_string());
                            }
                        }
                    }
                }
            }
        }
        search = start + 4;
    }
    None
}

struct FontFace {
    id: String,
    weight: String,
    style: String,
    unicode_range: Option<String>,
    url: String,
}

fn strip_matching_quotes(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'\'' || bytes[0] == b'"')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn parse_declarations(body: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    let mut segment = String::new();
    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut previous = '\0';
            for next in chars.by_ref() {
                if previous == '*' && next == '/' {
                    break;
                }
                previous = next;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            segment.push(ch);
            while let Some(inner) = chars.next() {
                segment.push(inner);
                if inner == '\\' {
                    if let Some(escaped) = chars.next() {
                        segment.push(escaped);
                    }
                } else if inner == quote {
                    break;
                }
            }
            continue;
        }
        if ch == ';' {
            push_declaration(&mut values, &segment);
            segment.clear();
            continue;
        }
        segment.push(ch);
    }
    push_declaration(&mut values, &segment);
    values
}

fn push_declaration(values: &mut HashMap<String, String>, segment: &str) {
    let segment = segment.trim();
    if segment.is_empty() {
        return;
    }
    let Some((prop, value)) = segment.split_once(':') else {
        return;
    };
    let prop = prop.trim().to_lowercase();
    if prop.is_empty() {
        return;
    }
    values.insert(prop, value.trim().to_string());
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn font_face(body: &str, label: &str, family: &str) -> Option<FontFace> {
    let values = parse_declarations(body);
    let unicode_range = values.get("unicode-range").cloned();
    let subset = if !label.is_empty() {
        label.to_string()
    } else if unicode_range.is_none() {
        "latin".to_string()
    } else if range_includes(unicode_range.as_deref().unwrap_or(""), 0x41) {
        "latin".to_string()
    } else if range_includes(unicode_range.as_deref().unwrap_or(""), 0x100) {
        "latin-ext".to_string()
    } else {
        String::new()
    };
    if subset != "latin" && subset != "latin-ext" {
        return None;
    }
    let family_value = values
        .get("font-family")
        .map(|value| strip_matching_quotes(value).to_string());
    if family_value.as_deref() != Some(family) {
        return None;
    }
    let weight = collapse_whitespace(values.get("font-weight").map(String::as_str).unwrap_or("400"));
    let style = values
        .get("font-style")
        .map(String::as_str)
        .unwrap_or("normal")
        .to_string();
    let src = values.get("src").map(String::as_str).unwrap_or("");
    let url = extract_woff2_url(src)?;
    if url_origin(&url).as_deref() != Some(FILE_ORIGIN) {
        return None;
    }
    if !face_weight_re().is_match(&weight) || (style != "normal" && style != "italic") {
        return None;
    }
    if let Some(range) = &unicode_range {
        if range.encode_utf16().count() > 2000 {
            return None;
        }
    }
    let id = format!(
        "font_{}_{}_{}_{}",
        font_slug(family),
        weight.replace(' ', "-"),
        style,
        subset
    );
    Some(FontFace {
        id,
        weight,
        style,
        unicode_range,
        url,
    })
}

enum RuleTerminator {
    Semi(usize),
    Brace(usize),
}

fn find_rule_terminator(source: &str, start: usize) -> Result<RuleTerminator, ()> {
    let mut index = start;
    while index < source.len() {
        let Some(ch) = source[index..].chars().next() else {
            return Err(());
        };
        if ch == '/' && source[index..].starts_with("/*") {
            let end = source[index + 2..].find("*/").ok_or(())?;
            index += 2 + end + 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            index += ch.len_utf8();
            let mut closed = false;
            while index < source.len() {
                let Some(inner) = source[index..].chars().next() else {
                    return Err(());
                };
                index += inner.len_utf8();
                if inner == '\\' {
                    if index < source.len() {
                        if let Some(escaped) = source[index..].chars().next() {
                            index += escaped.len_utf8();
                        }
                    }
                } else if inner == quote {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err(());
            }
            continue;
        }
        if ch == '{' {
            return Ok(RuleTerminator::Brace(index));
        }
        if ch == ';' {
            return Ok(RuleTerminator::Semi(index));
        }
        if ch == '}' {
            return Err(());
        }
        index += ch.len_utf8();
    }
    Err(())
}

fn find_matching_brace(source: &str, open: usize) -> Result<usize, ()> {
    let mut index = open + 1;
    let mut depth = 1usize;
    while index < source.len() {
        let Some(ch) = source[index..].chars().next() else {
            return Err(());
        };
        if ch == '/' && source[index..].starts_with("/*") {
            let end = source[index + 2..].find("*/").ok_or(())?;
            index += 2 + end + 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            index += ch.len_utf8();
            let mut closed = false;
            while index < source.len() {
                let Some(inner) = source[index..].chars().next() else {
                    return Err(());
                };
                index += inner.len_utf8();
                if inner == '\\' {
                    if index < source.len() {
                        if let Some(escaped) = source[index..].chars().next() {
                            index += escaped.len_utf8();
                        }
                    }
                } else if inner == quote {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err(());
            }
            continue;
        }
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth == 0 {
                return Ok(index);
            }
        }
        index += ch.len_utf8();
    }
    Err(())
}

fn parse_font_faces(css: &str, family: &str) -> Result<Vec<FontFace>, WsErr> {
    let unreadable = || err(format!("Google Fonts sent an unreadable stylesheet for {family}."));
    let mut faces = Vec::new();
    let mut ids = HashSet::new();
    let mut label = String::new();
    let mut index = 0usize;
    while index < css.len() {
        let Some(ch) = css[index..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            index += ch.len_utf8();
            continue;
        }
        if css[index..].starts_with("/*") {
            let end = css[index + 2..].find("*/").ok_or_else(unreadable)?;
            label = css[index + 2..index + 2 + end].trim().to_lowercase();
            index += 2 + end + 2;
            continue;
        }
        if ch == '@' {
            let name_start = index + 1;
            let mut name_end = name_start;
            while name_end < css.len() {
                let Some(c) = css[name_end..].chars().next() else {
                    break;
                };
                if c.is_whitespace() || matches!(c, '(' | '{' | ';' | '/' | '"' | '\'') {
                    break;
                }
                name_end += c.len_utf8();
            }
            let name = css[name_start..name_end].to_lowercase();
            match find_rule_terminator(css, name_end).map_err(|_| unreadable())? {
                RuleTerminator::Semi(end) => {
                    index = end + 1;
                    label.clear();
                }
                RuleTerminator::Brace(open) => {
                    let close = find_matching_brace(css, open).map_err(|_| unreadable())?;
                    let body = &css[open + 1..close];
                    if name == "font-face" {
                        if let Some(face) = font_face(body, &label, family) {
                            if ids.insert(face.id.clone()) {
                                faces.push(face);
                            }
                        }
                    }
                    index = close + 1;
                    label.clear();
                }
            }
            continue;
        }
        if ch == '}' {
            return Err(unreadable());
        }
        match find_rule_terminator(css, index).map_err(|_| unreadable())? {
            RuleTerminator::Brace(open) => {
                let close = find_matching_brace(css, open).map_err(|_| unreadable())?;
                index = close + 1;
                label.clear();
            }
            RuleTerminator::Semi(_) => return Err(unreadable()),
        }
    }
    Ok(faces)
}

fn is_woff2(bytes: &[u8]) -> bool {
    if bytes.len() < 48 || bytes.len() > MAX_FILE_BYTES {
        return false;
    }
    if &bytes[0..4] != b"wOF2" {
        return false;
    }
    let declared = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if declared != bytes.len() {
        return false;
    }
    let decoded = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    decoded <= 20_971_520
}

struct CachedCatalog {
    fetched_at: f64,
    entries: Vec<Value>,
}

fn value_as_int(value: &Value) -> Option<i64> {
    if let Some(int) = value.as_i64() {
        return Some(int);
    }
    let float = value.as_f64()?;
    if float.is_finite()
        && float.fract() == 0.0
        && float >= i64::MIN as f64
        && float <= i64::MAX as f64
    {
        Some(float as i64)
    } else {
        None
    }
}

fn decode_catalog_file(text: &str) -> Option<CachedCatalog> {
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    if value_as_int(obj.get("version")?) != Some(1) {
        return None;
    }
    let fetched_at = obj.get("fetchedAt")?.as_f64()?;
    if !fetched_at.is_finite() {
        return None;
    }
    let families = obj.get("families")?.as_array()?;
    let mut entries = Vec::with_capacity(families.len());
    for family in families {
        let entry = family.as_object()?;
        let name = entry.get("family")?.as_str()?;
        let category = entry.get("category")?.as_str()?;
        let axis = match entry.get("axis")? {
            Value::Null => Value::Null,
            Value::Object(axis) => {
                let min = value_as_int(axis.get("min")?)?;
                let max = value_as_int(axis.get("max")?)?;
                json!({"min": min, "max": max})
            }
            _ => return None,
        };
        let parse_ints = |key: &str| -> Option<Vec<i64>> {
            let list = entry.get(key)?.as_array()?;
            list.iter().map(value_as_int).collect()
        };
        let upright = parse_ints("upright")?;
        let italic = parse_ints("italic")?;
        entries.push(json!({
            "family": name,
            "category": category,
            "axis": axis,
            "upright": upright,
            "italic": italic,
        }));
    }
    Some(CachedCatalog {
        fetched_at,
        entries,
    })
}

struct CacheState {
    memory: Option<Option<CachedCatalog>>,
    retry_at: i64,
}

pub(crate) struct CanvasFontService {
    directory: PathBuf,
    http: Arc<dyn FontHttp>,
    state: Mutex<CacheState>,
}

impl CanvasFontService {
    pub(crate) fn new(state_dir: impl AsRef<Path>, http: Arc<dyn FontHttp>) -> Self {
        Self {
            directory: state_dir
                .as_ref()
                .join("design-canvases")
                .join("fonts"),
            http,
            state: Mutex::new(CacheState {
                memory: None,
                retry_at: 0,
            }),
        }
    }

    fn catalog_path(&self) -> PathBuf {
        self.directory.join("catalog.json")
    }

    fn read_catalog_file(&self) -> Option<CachedCatalog> {
        let text = std::fs::read_to_string(self.catalog_path()).ok()?;
        decode_catalog_file(&text)
    }

    fn save_quietly(&self, path: &Path, contents: &[u8]) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let tmp = parent.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::write(&tmp, contents).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn request(
        &self,
        policy: &HttpPolicy,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<FontHttpResponse, FontHttpError> {
        self.http.request(&FontHttpRequest {
            url: url.to_string(),
            headers,
            timeout_ms: policy.timeout_ms,
            max_response_bytes: policy.max_response_bytes,
            allowed_origin: policy.origin.to_string(),
        })
    }

    fn get(
        &self,
        policy: &HttpPolicy,
        url: &str,
        family: &str,
        headers: Vec<(String, String)>,
    ) -> Result<FontHttpResponse, WsErr> {
        let response = match self.request(policy, url, headers) {
            Ok(response) => response,
            Err(FontHttpError::ResponseTooLarge) => {
                return Err(err(format!(
                    "A {family} font file is larger than 2 MiB, so it can't be added."
                )));
            }
            Err(FontHttpError::Failed) => {
                return Err(err(format!(
                    "Couldn't download {family} from Google Fonts. Check your connection and try again."
                )));
            }
        };
        if response.status != 200 {
            return Err(err(format!(
                "Google Fonts couldn't provide {family} (HTTP {}).",
                response.status
            )));
        }
        Ok(response)
    }

    fn load_catalog(&self) -> Option<Vec<Value>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.memory.is_none() {
            state.memory = Some(self.read_catalog_file());
        }
        if let Some(Some(cached)) = &state.memory {
            let age = now_ms() as f64 - cached.fetched_at;
            if age >= 0.0 && age < CATALOG_TTL_MS as f64 {
                return Some(cached.entries.clone());
            }
        }
        if now_ms() < state.retry_at {
            return match &state.memory {
                Some(memory) => memory.as_ref().map(|cached| cached.entries.clone()),
                None => None,
            };
        }
        let metadata_url = format!("{METADATA_ORIGIN}/metadata/fonts");
        let fetched = self
            .request(
                &METADATA_POLICY,
                &metadata_url,
                vec![("accept".to_string(), "application/json".to_string())],
            )
            .ok()
            .filter(|response| response.status == 200)
            .and_then(|response| {
                let text = String::from_utf8_lossy(&response.body).to_string();
                parse_metadata(&text).ok()
            });
        match fetched {
            Some(entries) => {
                let fetched_at = now_ms();
                state.memory = Some(Some(CachedCatalog {
                    fetched_at: fetched_at as f64,
                    entries: entries.clone(),
                }));
                let file = json!({
                    "version": 1,
                    "fetchedAt": fetched_at,
                    "families": entries,
                });
                self.save_quietly(&self.catalog_path(), file.to_string().as_bytes());
                Some(entries)
            }
            None => {
                state.retry_at = now_ms() + CATALOG_RETRY_MS;
                match &state.memory {
                    Some(memory) => memory.as_ref().map(|cached| cached.entries.clone()),
                    None => None,
                }
            }
        }
    }

    pub(crate) fn catalog(&self) -> Value {
        match self.load_catalog() {
            Some(entries) => {
                let families: Vec<Value> = entries.iter().map(to_family).collect();
                json!({"families": families, "available": true})
            }
            None => json!({"families": [], "available": false}),
        }
    }

    fn stylesheet(&self, entry: &Value) -> Result<String, WsErr> {
        let url = css_url(entry);
        let family = entry.get("family").and_then(Value::as_str).unwrap_or("");
        let cache = self
            .directory
            .join("css")
            .join(format!("{}.css", sha256_hex(url.as_bytes())));
        let headers = vec![
            ("accept".to_string(), "text/css,*/*;q=0.1".to_string()),
            ("user-agent".to_string(), CHROME_USER_AGENT.to_string()),
        ];
        match self.get(&CSS_POLICY, &url, family, headers) {
            Ok(response) => {
                let css = String::from_utf8_lossy(&response.body).to_string();
                self.save_quietly(&cache, css.as_bytes());
                Ok(css)
            }
            Err(error) => match std::fs::read_to_string(&cache) {
                Ok(cached) => Ok(cached),
                Err(_) => Err(error),
            },
        }
    }

    fn font_file(&self, url: &str, family: &str) -> Result<Vec<u8>, WsErr> {
        let cache = self
            .directory
            .join("files")
            .join(format!("{}.woff2", sha256_hex(url.as_bytes())));
        if let Ok(cached) = std::fs::read(&cache) {
            if is_woff2(&cached) {
                return Ok(cached);
            }
        }
        let response = self.get(
            &FILE_POLICY,
            url,
            family,
            vec![("accept".to_string(), "font/woff2".to_string())],
        )?;
        let bytes = response.body;
        if !is_woff2(&bytes) {
            return Err(err(format!(
                "Google Fonts sent a {family} file that is not a valid WOFF2 font."
            )));
        }
        self.save_quietly(&cache, &bytes);
        Ok(bytes)
    }

    pub(crate) fn download(&self, family: &str) -> Result<Vec<Value>, WsErr> {
        let entries = self.load_catalog().ok_or_else(|| {
            err("The Google Fonts catalog isn't available offline. Connect to the internet and try again.")
        })?;
        let wanted = family.trim().to_lowercase();
        let entry = entries
            .iter()
            .find(|candidate| {
                candidate
                    .get("family")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.to_lowercase() == wanted)
            })
            .cloned()
            .ok_or_else(|| {
                err(format!(
                    "\"{}\" isn't a Google Fonts family. Pick one from the catalog.",
                    family.trim()
                ))
            })?;
        let family_name = entry
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let css = self.stylesheet(&entry)?;
        let faces = parse_font_faces(&css, &family_name)?;
        if faces.is_empty() {
            return Err(err(format!(
                "Google Fonts has no Latin files for {family_name}."
            )));
        }
        use base64::Engine;
        let mut uploads = Vec::new();
        let mut total_bytes = 0usize;
        for face in &faces {
            let bytes = self.font_file(&face.url, &family_name)?;
            total_bytes += bytes.len();
            if total_bytes > MAX_FAMILY_BYTES {
                return Err(err(format!(
                    "{family_name} needs more than 3 MiB of font files, which is too large to add to a work."
                )));
            }
            let mut font = json!({
                "family": family_name,
                "weight": face.weight,
                "style": face.style,
            });
            if let Some(range) = &face.unicode_range {
                font["unicodeRange"] = json!(range);
            }
            uploads.push(json!({
                "id": face.id,
                "name": family_name,
                "mimeType": "font/woff2",
                "sizeBytes": bytes.len(),
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
                "font": font,
            }));
        }
        Ok(uploads)
    }
}

fn default_http_inner(request: &FontHttpRequest) -> Result<FontHttpResponse, FontHttpError> {
    use std::io::Read;
    let allowed_origin = request.allowed_origin.clone();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 2 {
            return attempt.error("too many redirects");
        }
        match url_origin(attempt.url().as_str()) {
            Some(origin) if origin.eq_ignore_ascii_case(&allowed_origin) => attempt.follow(),
            _ => attempt.error("outbound redirect left allowed origin"),
        }
    });
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(request.timeout_ms))
        .redirect(policy)
        .build()
        .map_err(|_| FontHttpError::Failed)?;
    let mut builder = client
        .get(&request.url)
        .header("accept-encoding", "identity");
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let response = builder.send().map_err(|_| FontHttpError::Failed)?;
    if let Some(length) = response.content_length() {
        if length > request.max_response_bytes as u64 {
            return Err(FontHttpError::ResponseTooLarge);
        }
    }
    let status = response.status().as_u16();
    let mut body = Vec::new();
    response
        .take(request.max_response_bytes as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| FontHttpError::Failed)?;
    if body.len() > request.max_response_bytes {
        return Err(FontHttpError::ResponseTooLarge);
    }
    Ok(FontHttpResponse { status, body })
}

struct DefaultFontHttp;

impl FontHttp for DefaultFontHttp {
    fn request(&self, request: &FontHttpRequest) -> Result<FontHttpResponse, FontHttpError> {
        let request = request.clone();
        std::thread::scope(|scope| {
            scope
                .spawn(move || default_http_inner(&request))
                .join()
                .unwrap_or(Err(FontHttpError::Failed))
        })
    }
}

fn global_service() -> Arc<CanvasFontService> {
    static SERVICES: OnceLock<Mutex<HashMap<PathBuf, Arc<CanvasFontService>>>> = OnceLock::new();
    let state_dir = PathBuf::from(crate::todo::state_dir());
    let key = state_dir.join("design-canvases").join("fonts");
    let services = SERVICES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut services = services.lock().unwrap_or_else(|e| e.into_inner());
    services
        .entry(key)
        .or_insert_with(|| Arc::new(CanvasFontService::new(state_dir, Arc::new(DefaultFontHttp))))
        .clone()
}

/// Families designs can install; `available: false` only when nothing could be loaded.
pub fn catalog() -> Value {
    global_service().catalog()
}

/// The family's Latin WOFF2 files as work asset uploads.
pub fn download(family: &str) -> Result<Vec<Value>, WsErr> {
    global_service().download(family)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex as StdMutex;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "synara-fonts-{}-{}-{}",
                std::process::id(),
                now_ms(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const HUNDREDS: [i64; 9] = [100, 200, 300, 400, 500, 600, 700, 800, 900];
    const RANGE_LATIN: &str = "U+0000-00FF, U+0131, U+0152-0153, U+2000-206F, U+FEFF, U+FFFD";
    const RANGE_LATIN_EXT: &str = "U+0100-02BA, U+02BD-02C5, U+1E00-1E9F, U+A720-A7FF";
    const RANGE_CYRILLIC: &str = "U+0301, U+0400-045F, U+0490-0491, U+04B0-04B1, U+2116";
    const RANGE_JAPANESE: &str = "U+3000-303F, U+4E00-4E3F";

    fn range_for(subset: &str) -> &'static str {
        match subset {
            "cyrillic" => RANGE_CYRILLIC,
            "latin-ext" => RANGE_LATIN_EXT,
            "latin" => RANGE_LATIN,
            "japanese" => RANGE_JAPANESE,
            _ => "",
        }
    }

    struct Block {
        subset: &'static str,
        style: &'static str,
        weight: &'static str,
        label: Option<&'static str>,
    }

    fn stylesheet(family: &str, blocks: &[Block]) -> String {
        let mut out = String::new();
        for block in blocks {
            if let Some(label) = block.label {
                out.push_str(&format!("/* {label} */\n"));
            }
            let family_path = family.replace(' ', "").to_lowercase();
            let weight_id = block.weight.replace(' ', "-");
            out.push_str("@font-face {\n");
            out.push_str(&format!("  font-family: '{family}';\n"));
            out.push_str(&format!("  font-style: {};\n", block.style));
            out.push_str(&format!("  font-weight: {};\n", block.weight));
            out.push_str("  font-display: swap;\n");
            out.push_str(&format!(
                "  src: url({FILE_ORIGIN}/s/{family_path}/v1/{}-{}-{weight_id}.woff2) format('woff2');\n",
                block.subset, block.style
            ));
            out.push_str(&format!("  unicode-range: {};\n", range_for(block.subset)));
            out.push_str("}\n");
        }
        out
    }

    fn subsets(
        style: &'static str,
        weight: &'static str,
        names: &[&'static str],
        unlabeled: bool,
    ) -> Vec<Block> {
        names
            .iter()
            .map(|subset| Block {
                subset,
                style,
                weight,
                label: if unlabeled { None } else { Some(subset) },
            })
            .collect()
    }

    fn stylesheets() -> HashMap<&'static str, String> {
        let mut map = HashMap::new();
        let mut inter = Vec::new();
        inter.extend(subsets(
            "italic",
            "100 900",
            &["cyrillic", "latin-ext", "latin"],
            false,
        ));
        inter.extend(subsets(
            "normal",
            "100 900",
            &["cyrillic", "latin-ext", "latin"],
            false,
        ));
        inter.push(Block {
            subset: "japanese",
            style: "normal",
            weight: "100 900",
            label: Some("[0]"),
        });
        map.insert("Inter", stylesheet("Inter", &inter));

        let sofia = subsets("normal", "100 900", &["latin-ext", "latin"], false);
        map.insert(
            "Sofia Sans Extra Condensed",
            stylesheet("Sofia Sans Extra Condensed", &sofia),
        );

        let mut cardo = Vec::new();
        cardo.extend(subsets(
            "normal",
            "400",
            &["cyrillic", "latin-ext", "latin"],
            true,
        ));
        cardo.extend(subsets("normal", "700", &["latin"], true));
        cardo.extend(subsets("italic", "400", &["latin"], true));
        map.insert("Cardo", stylesheet("Cardo", &cardo));

        let mut playfair = Vec::new();
        playfair.extend(subsets("normal", "400", &["latin"], false));
        playfair.extend(subsets("normal", "700", &["latin"], false));
        map.insert("Playfair Display", stylesheet("Playfair Display", &playfair));
        map
    }

    fn with_italics(weights: &[i64]) -> Vec<String> {
        weights
            .iter()
            .flat_map(|w| vec![w.to_string(), format!("{w}i")])
            .collect()
    }

    fn metadata_family(
        family: &str,
        fonts: Vec<String>,
        popularity: i64,
        category: &str,
        wght: Option<(i64, i64)>,
        subsets: &[&str],
    ) -> Value {
        let mut font_map = serde_json::Map::new();
        for key in fonts {
            font_map.insert(key, json!({"thickness": 5}));
        }
        let axes = match wght {
            Some((min, max)) => vec![json!({"tag": "wght", "min": min, "max": max})],
            None => Vec::new(),
        };
        json!({
            "family": family,
            "category": category,
            "popularity": popularity,
            "fonts": font_map,
            "axes": axes,
            "subsets": subsets,
        })
    }

    fn metadata() -> Value {
        let hundreds: Vec<i64> = HUNDREDS.to_vec();
        let default_subsets = ["menu", "latin", "latin-ext"];
        let mut sofia_fonts = vec!["1".to_string()];
        sofia_fonts.extend(HUNDREDS.iter().map(|w| w.to_string()));
        sofia_fonts.push("1000".to_string());
        let family_list = vec![
            metadata_family(
                "Lato",
                with_italics(&[100, 300, 400, 700, 900]),
                9,
                "Sans Serif",
                None,
                &default_subsets,
            ),
            metadata_family(
                "Inter",
                with_italics(&hundreds),
                5,
                "Sans Serif",
                Some((100, 900)),
                &default_subsets,
            ),
            metadata_family(
                "Cardo",
                vec!["400".into(), "400i".into(), "700".into()],
                300,
                "Serif",
                None,
                &default_subsets,
            ),
            metadata_family(
                "Sofia Sans Extra Condensed",
                sofia_fonts,
                50,
                "Sans Serif",
                Some((1, 1000)),
                &default_subsets,
            ),
            metadata_family(
                "Noto Sans Arabic",
                vec!["400".into()],
                1,
                "Sans Serif",
                None,
                &["menu", "arabic"],
            ),
            metadata_family(
                "Playfair Display",
                vec!["400".into(), "700".into()],
                23,
                "Serif",
                None,
                &default_subsets,
            ),
        ];
        json!({
            "axisRegistry": [],
            "familyMetadataList": family_list,
        })
    }

    fn woff2(size: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; size];
        bytes[0..4].copy_from_slice(b"wOF2");
        bytes[8..12].copy_from_slice(&(size as u32).to_be_bytes());
        bytes[16..20].copy_from_slice(&((size * 2) as u32).to_be_bytes());
        bytes
    }

    #[derive(Clone)]
    enum Reply {
        Body { status: u16, body: Vec<u8> },
        Fail(FontHttpError),
    }

    impl Reply {
        fn ok(body: Vec<u8>) -> Self {
            Reply::Body { status: 200, body }
        }
    }

    #[derive(Clone)]
    enum FakeMode {
        Google {
            metadata: Reply,
            css: Option<Reply>,
            file: Option<Reply>,
        },
        Offline,
    }

    struct FakeHttp {
        requests: StdMutex<Vec<FontHttpRequest>>,
        mode: FakeMode,
    }

    impl FakeHttp {
        fn request_list(&self) -> Vec<FontHttpRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn urls(&self, origin: &str) -> Vec<String> {
            self.request_list()
                .into_iter()
                .map(|request| request.url)
                .filter(|url| url.starts_with(origin))
                .collect()
        }

        fn header(request: &FontHttpRequest, name: &str) -> Option<String> {
            request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        }
    }

    impl FontHttp for FakeHttp {
        fn request(&self, request: &FontHttpRequest) -> Result<FontHttpResponse, FontHttpError> {
            self.requests.lock().unwrap().push(request.clone());
            let origin = url_origin(&request.url).unwrap_or_default();
            assert_eq!(request.allowed_origin, origin);
            let reply = match &self.mode {
                FakeMode::Offline => Reply::Fail(FontHttpError::Failed),
                FakeMode::Google {
                    metadata,
                    css,
                    file,
                } => {
                    if origin == METADATA_ORIGIN {
                        metadata.clone()
                    } else if origin == CSS_ORIGIN {
                        match css {
                            Some(reply) => reply.clone(),
                            None => {
                                let family = family_from_css_url(&request.url);
                                let css_text = stylesheets()
                                    .get(family.as_str())
                                    .cloned()
                                    .unwrap_or_default();
                                Reply::ok(css_text.into_bytes())
                            }
                        }
                    } else if origin == FILE_ORIGIN {
                        match file {
                            Some(reply) => reply.clone(),
                            None => Reply::ok(woff2(64)),
                        }
                    } else {
                        Reply::Fail(FontHttpError::Failed)
                    }
                }
            };
            match reply {
                Reply::Body { status, body } => Ok(FontHttpResponse { status, body }),
                Reply::Fail(error) => Err(error),
            }
        }
    }

    fn family_from_css_url(url: &str) -> String {
        let Some(after) = url.split("family=").nth(1) else {
            return String::new();
        };
        let encoded = after.split(':').next().unwrap_or("");
        let decoded = encoded.replace('+', " ");
        let mut out = String::new();
        let mut chars = decoded.chars();
        while let Some(ch) = chars.next() {
            if ch == '%' {
                let hex: String = chars.by_ref().take(2).collect();
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    out.push(byte as char);
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn google_service(dir: &Path, mode: FakeMode) -> (Arc<FakeHttp>, CanvasFontService) {
        let http = Arc::new(FakeHttp {
            requests: StdMutex::new(Vec::new()),
            mode,
        });
        let service = CanvasFontService::new(dir, http.clone());
        (http, service)
    }

    fn google_mode(metadata_override: Option<String>, file: Option<Reply>) -> FakeMode {
        FakeMode::Google {
            metadata: match metadata_override {
                Some(text) => Reply::ok(text.into_bytes()),
                None => Reply::ok(serde_json::to_vec(&metadata()).unwrap()),
            },
            css: None,
            file,
        }
    }

    #[test]
    fn parse_font_faces_reads_latin_blocks() {
        let css = "/* latin */\n@font-face {\n  font-family: 'Inter';\n  font-style: normal;\n  font-weight: 400;\n  src: url(https://fonts.gstatic.com/s/inter/v1/a.woff2) format('woff2');\n  unicode-range: U+0000-00FF;\n}\n/* greek */\n@font-face {\n  font-family: 'Inter';\n  font-style: normal;\n  font-weight: 400;\n  src: url(https://fonts.gstatic.com/s/inter/v1/b.woff2) format('woff2');\n}\n";
        let faces = parse_font_faces(css, "Inter").unwrap();
        assert_eq!(faces.len(), 1);
        assert_eq!(faces[0].weight, "400");
        assert_eq!(faces[0].id, "font_inter_400_normal_latin");
        assert!(faces[0].url.starts_with("https://fonts.gstatic.com/"));
    }

    #[test]
    fn unreadable_stylesheets_report_upstream_error() {
        let error = parse_font_faces("@font-face { font-family: 'Inter'; ", "Inter")
            .err()
            .unwrap();
        assert!(error.0.contains("unreadable stylesheet"));
        let error = parse_font_faces("/* dangling", "Inter").err().unwrap();
        assert!(error.0.contains("unreadable stylesheet"));
    }

    #[test]
    fn metadata_skips_xssi_ranks_and_validates_families() {
        let text = ")]}'\n{\"familyMetadataList\": [{\"family\": \"Beta\", \"category\": \"sans\", \"popularity\": 5, \"subsets\": [\"latin\"], \"fonts\": {\"400\": {}}}, {\"family\": \"Alpha\", \"category\": \"sans\", \"popularity\": 2, \"subsets\": [\"latin\"], \"fonts\": {\"400\": {}, \"700\": {}}}, {\"family\": \" Bad\", \"subsets\": [\"latin\"], \"fonts\": {\"400\": {}}}]}";
        let entries = parse_metadata(text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].get("family").and_then(Value::as_str), Some("Alpha"));
        assert_eq!(entries[1].get("family").and_then(Value::as_str), Some("Beta"));
    }

    #[test]
    fn css_url_shapes_axes_and_encodes_family() {
        let entry = json!({
            "family": "Inter",
            "axis": {"min": 100, "max": 900},
            "upright": [100, 400, 900],
            "italic": [400],
        });
        let url = css_url(&entry);
        assert!(url.contains("family=Inter:ital,wght@"));
        assert!(url.contains("0,100..900"));
        assert!(url.contains("1,100..900"));
        let other = json!({"family": "Foo & Bar's", "axis": null, "upright": [400], "italic": []});
        assert!(css_url(&other).contains("family=Foo+%26+Bar's:wght@400&display=swap"));
    }

    #[test]
    fn ranges_and_woff2_headers() {
        assert!(range_includes("U+0000-00FF, U+0131", 0x41));
        assert!(range_includes("U+4??", 0x4ff));
        assert!(!range_includes("U+4??", 0x500));
        let good = woff2(64);
        assert!(is_woff2(&good));
        let mut wrong_length = good.clone();
        wrong_length[8..12].copy_from_slice(&63u32.to_be_bytes());
        assert!(!is_woff2(&wrong_length));
        let small = woff2(47);
        assert!(!is_woff2(&small));
    }

    #[test]
    fn catalog_maps_metadata_by_popularity_and_caches_for_a_week() {
        let dir = TempDir::new();
        let xssi = format!(")]}}'\n{}", metadata());
        let (_, service) = google_service(dir.path(), google_mode(Some(xssi), None));
        let catalog = service.catalog();
        assert_eq!(catalog["available"], json!(true));
        let names: Vec<&str> = catalog["families"]
            .as_array()
            .unwrap()
            .iter()
            .map(|family| family["family"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "Inter",
                "Lato",
                "Playfair Display",
                "Sofia Sans Extra Condensed",
                "Cardo"
            ]
        );
        let list = catalog["families"].as_array().unwrap();
        assert!(list.contains(&json!({
            "family": "Inter",
            "category": "Sans Serif",
            "weights": HUNDREDS,
            "italic": true,
            "variable": true,
        })));
        assert!(list.contains(&json!({
            "family": "Sofia Sans Extra Condensed",
            "category": "Sans Serif",
            "weights": HUNDREDS,
            "italic": false,
            "variable": true,
        })));
        assert!(list.contains(&json!({
            "family": "Cardo",
            "category": "Serif",
            "weights": [400, 700],
            "italic": true,
            "variable": false,
        })));

        let (disconnected, cached_service) = google_service(dir.path(), FakeMode::Offline);
        assert_eq!(cached_service.catalog(), catalog);
        assert_eq!(disconnected.request_list().len(), 0);
    }

    #[test]
    fn stale_catalog_offline_refreshes_online_and_reports_none_without_cache() {
        let dir = TempDir::new();
        let (_, service) = google_service(dir.path(), google_mode(None, None));
        service.catalog();
        let catalog_path = dir
            .path()
            .join("design-canvases")
            .join("fonts")
            .join("catalog.json");
        let mut file: Value =
            serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
        file["fetchedAt"] = json!(now_ms() - 8 * 24 * 60 * 60 * 1000);
        std::fs::write(&catalog_path, file.to_string()).unwrap();

        let (disconnected, stale_service) = google_service(dir.path(), FakeMode::Offline);
        let stale = stale_service.catalog();
        assert_eq!(stale["available"], json!(true));
        assert_eq!(stale["families"].as_array().unwrap().len(), 5);
        stale_service.catalog();
        assert_eq!(disconnected.request_list().len(), 1);

        let only_lato = json!({
            "familyMetadataList": [metadata()["familyMetadataList"][0].clone()],
        });
        let (_, online_service) =
            google_service(dir.path(), google_mode(Some(only_lato.to_string()), None));
        let online = online_service.catalog();
        let names: Vec<&str> = online["families"]
            .as_array()
            .unwrap()
            .iter()
            .map(|family| family["family"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Lato"]);

        let empty_dir = TempDir::new();
        let (_, empty_service) = google_service(empty_dir.path(), FakeMode::Offline);
        assert_eq!(
            empty_service.catalog(),
            json!({"families": [], "available": false})
        );
        let error = empty_service.download("Inter").unwrap_err();
        assert!(error.0.contains("isn't available offline"));
    }

    #[test]
    fn downloads_variable_family_latin_faces_as_work_assets() {
        let dir = TempDir::new();
        let (google, service) = google_service(dir.path(), google_mode(None, None));
        let assets = service.download("inter").unwrap();
        let css_requests = google.urls(CSS_ORIGIN);
        assert_eq!(
            css_requests[0],
            format!("{CSS_ORIGIN}/css2?family=Inter:ital,wght@0,100..900;1,100..900&display=swap")
        );
        let css_request = google
            .request_list()
            .into_iter()
            .find(|request| request.url.starts_with(CSS_ORIGIN))
            .unwrap();
        let ua = FakeHttp::header(&css_request, "user-agent").unwrap();
        assert!(ua.contains("Chrome/"));
        let ids: Vec<&str> = assets
            .iter()
            .map(|asset| asset["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "font_inter_100-900_italic_latin-ext",
                "font_inter_100-900_italic_latin",
                "font_inter_100-900_normal_latin-ext",
                "font_inter_100-900_normal_latin"
            ]
        );
        assert_eq!(google.urls(FILE_ORIGIN).len(), 4);
        let last = &assets[3];
        assert_eq!(last["name"], json!("Inter"));
        assert_eq!(last["mimeType"], json!("font/woff2"));
        assert_eq!(last["sizeBytes"], json!(64));
        assert_eq!(
            last["font"],
            json!({
                "family": "Inter",
                "weight": "100 900",
                "style": "normal",
                "unicodeRange": RANGE_LATIN,
            })
        );
        use base64::Engine;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(last["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, woff2(64));

        let sofia = service.download("Sofia Sans Extra Condensed").unwrap();
        assert_eq!(
            google.urls(CSS_ORIGIN)[1],
            format!(
                "{CSS_ORIGIN}/css2?family=Sofia+Sans+Extra+Condensed:wght@100..900&display=swap"
            )
        );
        let sofia_ids: Vec<&str> = sofia
            .iter()
            .map(|asset| asset["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            sofia_ids,
            vec![
                "font_sofia-sans-extra-condensed_100-900_normal_latin-ext",
                "font_sofia-sans-extra-condensed_100-900_normal_latin"
            ]
        );
    }

    #[test]
    fn requests_each_listed_weight_of_a_static_family() {
        let dir = TempDir::new();
        let (google, service) = google_service(dir.path(), google_mode(None, None));
        let cardo = service.download("  Cardo ").unwrap();
        assert_eq!(
            google.urls(CSS_ORIGIN)[0],
            format!("{CSS_ORIGIN}/css2?family=Cardo:ital,wght@0,400;0,700;1,400&display=swap")
        );
        let summary: Vec<(String, String, String)> = cardo
            .iter()
            .map(|asset| {
                (
                    asset["id"].as_str().unwrap().to_string(),
                    asset["font"]["weight"].as_str().unwrap().to_string(),
                    asset["font"]["style"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "font_cardo_400_normal_latin-ext".to_string(),
                    "400".to_string(),
                    "normal".to_string()
                ),
                (
                    "font_cardo_400_normal_latin".to_string(),
                    "400".to_string(),
                    "normal".to_string()
                ),
                (
                    "font_cardo_700_normal_latin".to_string(),
                    "700".to_string(),
                    "normal".to_string()
                ),
                (
                    "font_cardo_400_italic_latin".to_string(),
                    "400".to_string(),
                    "italic".to_string()
                )
            ]
        );
        service.download("Playfair Display").unwrap();
        assert_eq!(
            google.urls(CSS_ORIGIN)[1],
            format!("{CSS_ORIGIN}/css2?family=Playfair+Display:wght@400;700&display=swap")
        );
    }

    #[test]
    fn reuses_downloaded_files_for_later_adds_even_offline() {
        let dir = TempDir::new();
        let (_, first) = google_service(dir.path(), google_mode(None, None));
        let assets = first.download("Inter").unwrap();

        let (again_google, again) = google_service(dir.path(), google_mode(None, None));
        assert_eq!(again.download("Inter").unwrap(), assets);
        assert_eq!(again_google.urls(FILE_ORIGIN).len(), 0);

        let (_, disconnected) = google_service(dir.path(), FakeMode::Offline);
        assert_eq!(disconnected.download("Inter").unwrap(), assets);
    }

    #[test]
    fn rejects_files_that_are_not_woff2_and_does_not_cache_them() {
        let dir = TempDir::new();
        let html = format!("<!doctype html><title>Not a font</title>{}", " ".repeat(64));
        let (_, service) = google_service(
            dir.path(),
            google_mode(None, Some(Reply::ok(html.into_bytes()))),
        );
        let error = service.download("Inter").unwrap_err();
        assert!(error.0.contains("not a valid WOFF2 font"));

        let (retry_google, retry) = google_service(dir.path(), google_mode(None, None));
        retry.download("Inter").unwrap();
        assert_eq!(retry_google.urls(FILE_ORIGIN).len(), 4);
    }

    #[test]
    fn explains_unknown_families_oversized_families_and_network_failures() {
        let dir = TempDir::new();
        let (_, service) = google_service(dir.path(), google_mode(None, None));
        let error = service.download("Comic Sans").unwrap_err();
        assert!(error.0.contains("\"Comic Sans\" isn't a Google Fonts family."));

        let oversized_dir = TempDir::new();
        let (_, oversized) = google_service(
            oversized_dir.path(),
            google_mode(None, Some(Reply::ok(woff2(1_100_000)))),
        );
        let error = oversized.download("Inter").unwrap_err();
        assert!(error.0.contains("more than 3 MiB"));

        let unreachable_dir = TempDir::new();
        let (_, unreachable) = google_service(
            unreachable_dir.path(),
            FakeMode::Google {
                metadata: Reply::ok(serde_json::to_vec(&metadata()).unwrap()),
                css: Some(Reply::Fail(FontHttpError::Failed)),
                file: None,
            },
        );
        let error = unreachable.download("Inter").unwrap_err();
        assert_eq!(
            error.0,
            "Couldn't download Inter from Google Fonts. Check your connection and try again."
        );
    }

    #[test]
    fn reports_http_status_failures_and_too_large_font_files() {
        let dir = TempDir::new();
        let (_, service) = google_service(
            dir.path(),
            google_mode(
                None,
                Some(Reply::Body {
                    status: 503,
                    body: Vec::new(),
                }),
            ),
        );
        let error = service.download("Inter").unwrap_err();
        assert_eq!(error.0, "Google Fonts couldn't provide Inter (HTTP 503).");

        let dir = TempDir::new();
        let (_, service) = google_service(
            dir.path(),
            google_mode(None, Some(Reply::Fail(FontHttpError::ResponseTooLarge))),
        );
        let error = service.download("Inter").unwrap_err();
        assert_eq!(
            error.0,
            "A Inter font file is larger than 2 MiB, so it can't be added."
        );
    }

    #[test]
    fn corrupt_catalog_cache_is_ignored_and_refetched() {
        let dir = TempDir::new();
        let catalog_dir = dir.path().join("design-canvases").join("fonts");
        std::fs::create_dir_all(&catalog_dir).unwrap();
        std::fs::write(
            catalog_dir.join("catalog.json"),
            "{\"version\":1,\"fetchedAt\":\"bad\",\"families\":[]}",
        )
        .unwrap();
        let (offline_http, offline) = google_service(dir.path(), FakeMode::Offline);
        assert_eq!(
            offline.catalog(),
            json!({"families": [], "available": false})
        );
        assert_eq!(offline_http.request_list().len(), 1);

        let (_, online) = google_service(dir.path(), google_mode(None, None));
        let catalog = online.catalog();
        assert_eq!(catalog["families"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn empty_latin_stylesheet_reports_upstream_error() {
        let dir = TempDir::new();
        let (_, service) = google_service(
            dir.path(),
            FakeMode::Google {
                metadata: Reply::ok(serde_json::to_vec(&metadata()).unwrap()),
                css: Some(Reply::ok(Vec::new())),
                file: None,
            },
        );
        let error = service.download("Inter").unwrap_err();
        assert_eq!(error.0, "Google Fonts has no Latin files for Inter.");
    }
}
