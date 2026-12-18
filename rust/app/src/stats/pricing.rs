//! LiteLLM list prices for Usage Analytics. Only the public price list is
//! downloaded. Model lookup and token accounting stay local.
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const DAY: i64 = 86_400_000;
const RETRY: i64 = 900_000;

fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| *v >= 0.)
}

fn rates(model: &str, entry: &Value, base: &Value) -> Option<Value> {
    let field =
        |name: &str, fallback: &str| finite(&entry[name]).or_else(|| finite(&base[fallback]));
    let input = field("input_cost_per_token", "input")?;
    let output = field("output_cost_per_token", "output")?;
    let write = field("cache_creation_input_token_cost", "cacheWrite").unwrap_or(input);
    let hour = field("cache_creation_input_token_cost_above_1hr", "cacheWrite1h").unwrap_or(
        if model.starts_with("claude") {
            input * 2.
        } else {
            write
        },
    );
    Some(
        json!({"input":input,"output":output,"cacheWrite":write,"cacheWrite1h":hour,
        "cacheRead":field("cache_read_input_token_cost","cacheRead").unwrap_or(input)}),
    )
}

fn model_rate(model: &str, entry: &Value) -> Option<Value> {
    let mut base = rates(model, entry, &Value::Null)?;
    let mut tiers = BTreeMap::<u64, Value>::new();
    for (field, value) in entry.as_object()? {
        let Some((key, threshold)) = field
            .strip_suffix("k_tokens")
            .and_then(|k| k.rsplit_once("_above_"))
        else {
            continue;
        };
        if let Some(count) = threshold
            .parse::<u64>()
            .ok()
            .and_then(|t| t.checked_mul(1000))
            && finite(value).is_some()
        {
            tiers.entry(count).or_default()[key] = value.clone();
        }
    }
    let levels: Vec<_> = tiers
        .into_iter()
        .filter_map(|(count, values)| {
            let rate = rates(model, &values, &base)?;
            Some(json!({"aboveTokens":count,"rates":rate}))
        })
        .collect();
    base["tiers"] = Value::Array(levels);
    base["fastMultiplier"] = json!(
        finite(&entry["provider_specific_entry"]["fast"])
            .filter(|v| *v > 0.)
            .unwrap_or(1.)
    );
    Some(base)
}

fn parse(document: &Value) -> Option<Value> {
    let mut entries = serde_json::Map::new();
    for (key, value) in document.as_object()? {
        let key = key.trim().to_lowercase();
        if !key.is_empty()
            && let Some(price) = model_rate(key.rsplit('/').next()?, value)
        {
            entries.insert(key, price);
        }
    }
    // A short name is safe only if every reseller agrees on the rate.
    let mut aliases = HashMap::<String, Option<Value>>::new();
    for (key, rate) in &entries {
        if let Some((_, alias)) = key.rsplit_once('/')
            && !alias.is_empty()
            && !entries.contains_key(alias)
        {
            let held = aliases
                .entry(alias.to_owned())
                .or_insert_with(|| Some(rate.clone()));
            if held.as_ref() != Some(rate) {
                *held = None;
            }
        }
    }
    entries.extend(aliases.into_iter().filter_map(|(k, v)| Some((k, v?))));
    (entries.len() >= 100).then(|| Value::Object(entries))
}

fn read_document(reader: impl Read) -> Option<Value> {
    let mut bytes = Vec::new();
    reader.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn download() -> Option<Value> {
    if cfg!(test) {
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .ok()?;
    let response = client.get(URL).send().ok()?.error_for_status().ok()?;
    read_document(response)
}

fn load_stored(path: &Path) -> Option<Value> {
    let stored = read_document(std::fs::File::open(path).ok()?)?;
    let fetched = stored["fetchedAt"].as_str()?;
    let rates = parse(&stored["document"])?;
    Some(json!({"status":"cached","table":{"$rates":rates},"fetchedAt":fetched}))
}

#[derive(Default)]
struct Cache {
    current: Option<Value>,
    attempt: Option<i64>,
    refreshing: bool,
}

impl Cache {
    fn needs_refresh(&self, now: i64) -> bool {
        let fetched = self
            .current
            .as_ref()
            .and_then(|v| v["fetchedAt"].as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|date| date.timestamp_millis());
        !self.refreshing
            && self.attempt.is_none_or(|t| now - t >= RETRY)
            && fetched.is_none_or(|t| now - t >= DAY)
    }

    fn refresh(&mut self, path: &Path, now: i64, document: Option<Value>) {
        self.attempt = Some(now);
        self.refreshing = false;
        let Some((doc, table)) = document.and_then(|doc| {
            let table = parse(&doc)?;
            Some((doc, table))
        }) else {
            if let Some(value) = &mut self.current {
                value["status"] = json!("cached");
            }
            return;
        };
        let fetched = crate::todo::iso_from_ms(now);
        self.current = Some(json!({"table":{"$rates":table},"fetchedAt":fetched,"status":"fresh"}));
        if let Some(dir) = path.parent()
            && std::fs::create_dir_all(dir).is_ok()
            && let Ok(bytes) = serde_json::to_vec(&json!({"fetchedAt":fetched,"document":doc}))
        {
            let _ = crate::projects_fileops::atomic_write(path, &bytes);
        }
    }
}

static CACHE: LazyLock<Mutex<HashMap<PathBuf, Cache>>> = LazyLock::new(Default::default);

pub(super) fn load(needed: bool) -> Value {
    let unavailable = || json!({"table":{"$rates":{}},"status":"unavailable","fetchedAt":null});
    if !needed {
        return unavailable();
    }
    let path = PathBuf::from(crate::todo::state_dir()).join("usage-pricing/litellm-prices.json");
    let mut caches = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = caches.entry(path.clone()).or_insert_with(|| Cache {
        current: load_stored(&path),
        ..Cache::default()
    });
    let now = super::now_ms() as i64;
    if cache.needs_refresh(now) {
        if cache.current.is_some() {
            cache.refreshing = true;
            std::thread::spawn(move || {
                let document = download();
                let mut caches = CACHE.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cache) = caches.get_mut(&path) {
                    cache.refresh(&path, now, document);
                }
            });
        } else {
            cache.refresh(&path, now, download());
        }
    }
    cache.current.clone().unwrap_or_else(unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn price_cache_preserves_tiers_and_rejects_conflicting_aliases() {
        let path = std::env::temp_dir().join(format!(
            "test-prices-{}.json",
            crate::orchestration_engine::uuid_v4()
        ));
        let mut doc = json!({});
        for id in 0..100 {
            doc[format!("alpha/claude-{id}")] = json!({"input_cost_per_token":1,"output_cost_per_token":3,"input_cost_per_token_above_200k_tokens":2,"provider_specific_entry":{"fast":5}});
        }
        doc["beta/claude-0"] = json!({"input_cost_per_token":1,"output_cost_per_token":4});
        let now = 1_800_000_000_000;
        let mut cache = Cache::default();
        cache.refresh(&path, now, Some(doc));
        assert!(!cache.needs_refresh(now + DAY - 1));
        assert!(cache.needs_refresh(now + DAY));
        let value = load_stored(&path).unwrap();
        std::fs::remove_file(path.clone()).unwrap();
        assert_eq!(value["status"], "cached");
        let table = &value["table"]["$rates"];
        assert!(table["claude-0"].is_null());
        assert_eq!(table["claude-1"]["cacheWrite1h"], 2.);
        assert_eq!(table["claude-1"]["tiers"][0]["rates"]["input"], 2.);
        assert_eq!(table["claude-1"]["fastMultiplier"], 5.);
        cache.refresh(&path, now + DAY, Some(json!({})));
        assert_eq!(cache.current.as_ref().unwrap(), &value);
        assert!(!cache.needs_refresh(now + DAY + RETRY - 1));
        assert!(cache.needs_refresh(now + DAY + RETRY));
    }
}
