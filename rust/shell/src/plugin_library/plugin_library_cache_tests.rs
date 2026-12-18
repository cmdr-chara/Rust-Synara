use super::*;

fn cache_entry(last_used_ms: u64) -> state::PluginLibraryCacheEntry {
    state::PluginLibraryCacheEntry {
        fetched_ms: last_used_ms,
        last_used_ms,
        ..Default::default()
    }
}

#[test]
fn discovery_cache_gc_removes_only_unused_expired_entries() {
    let now_ms = 1_000_000;
    let gc_ms = state::PLUGIN_DISCOVERY_GC_TIME_MS;
    let mut cache = std::collections::HashMap::from([
        ("expired".to_string(), cache_entry(now_ms - gc_ms)),
        ("fresh".to_string(), cache_entry(now_ms - gc_ms + 1)),
        ("active".to_string(), cache_entry(now_ms - gc_ms - 60_000)),
    ]);

    let removed = state::collect_plugin_library_cache_garbage(
        &mut cache,
        Some("active"),
        now_ms,
    );

    assert_eq!(removed, 1);
    assert!(!cache.contains_key("expired"));
    assert!(cache.contains_key("fresh"));
    assert!(cache.contains_key("active"));
}

#[test]
fn discovery_cache_gc_uses_last_use_not_fetch_time() {
    let now_ms = 1_000_000;
    let gc_ms = state::PLUGIN_DISCOVERY_GC_TIME_MS;
    let mut reused = cache_entry(now_ms - gc_ms - 60_000);
    reused.last_used_ms = now_ms - 1_000;
    let mut cache = std::collections::HashMap::from([
        ("reused".to_string(), reused),
        ("idle".to_string(), cache_entry(now_ms - gc_ms)),
    ]);

    let removed = state::collect_plugin_library_cache_garbage(&mut cache, None, now_ms);

    assert_eq!(removed, 1);
    assert!(cache.contains_key("reused"));
    assert!(!cache.contains_key("idle"));
}
