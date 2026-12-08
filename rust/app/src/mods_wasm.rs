//! Fuel-metered, capability-gated WebAssembly sandbox for Synara Mods (`wasmi`),
//! plus a manifest bridge for Claude Code `hooks/hooks.json` plugins.
//!
//! Security model:
//! - Pure sandbox: zero filesystem, network, env, or process imports.
//! - Deterministic CPU cap via `wasmi` fuel (`DEFAULT_FUEL_BUDGET`).
//! - Hard memory cap (`MAX_MOD_MEMORY_BYTES = 4 MiB`) via `StoreLimits`.
//! - Host imports (`synara::kv_get`, `synara::kv_set`) check approved capabilities
//!   before touching mod-scoped KV storage.
//!
//! Guest ABI (`wasm32-unknown-unknown` / WAT / TinyGo / AssemblyScript):
//! - Required exports: `memory`, `synara_alloc(len: i32) -> i32`
//! - Optional hook exports taking `(in_ptr: i32, in_len: i32) -> i64`:
//!     - `synara_before_tool_call`
//!     - `synara_evaluate_ui`
//!     - `synara_run_slash`
//!     - `synara_dispatch_action`
//! - Packed return `i64`: high 32 bits = output UTF-8 JSON pointer, low 32 bits = byte length.
//!   Returning `0` means no-op / pass-through.

use crate::mods::{ModCapability, ModManifest, ToolGuardRule};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use wasmi::{Caller, Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};

pub const DEFAULT_FUEL_BUDGET: u64 = 2_000_000;
const MAX_MOD_MEMORY_BYTES: usize = 4 * 1024 * 1024;
const MAX_IO_PAYLOAD_BYTES: usize = 256 * 1024;

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    path: PathBuf,
    len: u64,
    mtime_nanos: u128,
}

struct CachedRuntime {
    engine: Engine,
    modules: HashMap<CacheKey, Module>,
}

static WASM_CACHE: OnceLock<Mutex<CachedRuntime>> = OnceLock::new();

fn runtime() -> std::sync::MutexGuard<'static, CachedRuntime> {
    WASM_CACHE
        .get_or_init(|| {
            let mut cfg = Config::default();
            cfg.consume_fuel(true);
            Mutex::new(CachedRuntime {
                engine: Engine::new(&cfg),
                modules: HashMap::new(),
            })
        })
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

struct HostState {
    limits: StoreLimits,
    allow_kv: bool,
    kv: BTreeMap<String, Value>,
    kv_dirty: bool,
}

fn load_or_compile_module(wasm_path: &Path) -> Result<(Engine, Module), String> {
    let meta = std::fs::metadata(wasm_path)
        .map_err(|e| format!("stat wasm `{}`: {e}", wasm_path.display()))?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = CacheKey {
        path: wasm_path.to_path_buf(),
        len: meta.len(),
        mtime_nanos,
    };

    let mut guard = runtime();
    if let Some(module) = guard.modules.get(&key) {
        return Ok((guard.engine.clone(), module.clone()));
    }
    let bytes = std::fs::read(wasm_path)
        .map_err(|e| format!("read wasm `{}`: {e}", wasm_path.display()))?;
    let engine = guard.engine.clone();
    let module = Module::new(&engine, &bytes)
        .map_err(|e| format!("compile wasm `{}`: {e}", wasm_path.display()))?;
    guard.modules.insert(key, module.clone());
    Ok((engine, module))
}

pub struct WasmCallOutput {
    pub value: Option<Value>,
    pub updated_kv: Option<BTreeMap<String, Value>>,
}

/// Invoke an exported hook function on a sandboxed WASM mod.
pub fn call_wasm_hook(
    wasm_path: &Path,
    export_name: &str,
    input: &Value,
    allow_kv: bool,
    initial_kv: BTreeMap<String, Value>,
    fuel_budget: u64,
) -> Result<WasmCallOutput, String> {
    let (engine, module) = load_or_compile_module(wasm_path)?;
    let limits = StoreLimitsBuilder::new()
        .memory_size(MAX_MOD_MEMORY_BYTES)
        .tables(4)
        .instances(2)
        .build();

    let mut store = Store::new(
        &engine,
        HostState {
            limits,
            allow_kv,
            kv: initial_kv,
            kv_dirty: false,
        },
    );
    store.limiter(|s| &mut s.limits);
    store
        .set_fuel(fuel_budget)
        .map_err(|e| format!("set wasm fuel: {e}"))?;

    let mut linker = Linker::<HostState>::new(&engine);
    register_host_imports(&mut linker)?;

    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| format!("instantiate wasm: {e}"))?
        .start(&mut store)
        .map_err(|e| format!("start wasm: {e}"))?;

    let Ok(func) = instance.get_typed_func::<(i32, i32), i64>(&store, export_name) else {
        // Export is optional: if a mod does not implement this hook, pass through.
        return Ok(WasmCallOutput {
            value: None,
            updated_kv: None,
        });
    };

    let memory = instance
        .get_memory(&store, "memory")
        .ok_or_else(|| "wasm mod must export `memory`".to_string())?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&store, "synara_alloc")
        .map_err(|_| "wasm mod must export `synara_alloc(i32) -> i32`".to_string())?;

    let in_bytes = serde_json::to_vec(input).map_err(|e| format!("encode wasm input: {e}"))?;
    if in_bytes.len() > MAX_IO_PAYLOAD_BYTES {
        return Err("wasm input exceeds 256 KiB limit".to_string());
    }
    let in_len = in_bytes.len() as i32;
    let in_ptr = alloc
        .call(&mut store, in_len)
        .map_err(|e| format!("wasm synara_alloc failed: {e}"))?;
    if in_ptr < 0 {
        return Err("wasm synara_alloc returned negative pointer".to_string());
    }
    memory
        .write(&mut store, in_ptr as usize, &in_bytes)
        .map_err(|e| format!("write wasm input memory: {e}"))?;

    let packed = func
        .call(&mut store, (in_ptr, in_len))
        .map_err(|e| format!("wasm `{export_name}` trap/fuel exceeded: {e}"))?;

    let updated_kv = if store.data().kv_dirty {
        Some(store.data().kv.clone())
    } else {
        None
    };

    if packed == 0 {
        return Ok(WasmCallOutput {
            value: None,
            updated_kv,
        });
    }

    let out_ptr = ((packed as u64) >> 32) as usize;
    let out_len = ((packed as u64) & 0xFFFF_FFFF) as usize;
    if out_len == 0 || out_len > MAX_IO_PAYLOAD_BYTES {
        return Err(format!("wasm output length out of bounds: {out_len}"));
    }
    let mut out_bytes = vec![0u8; out_len];
    memory
        .read(&store, out_ptr, &mut out_bytes)
        .map_err(|e| format!("read wasm output memory: {e}"))?;
    let parsed: Value = serde_json::from_slice(&out_bytes)
        .map_err(|e| format!("parse wasm JSON output: {e}"))?;

    Ok(WasmCallOutput {
        value: Some(parsed),
        updated_kv,
    })
}

fn register_host_imports(linker: &mut Linker<HostState>) -> Result<(), String> {
    linker
        .func_wrap(
            "synara",
            "kv_get",
            |mut caller: Caller<'_, HostState>,
             key_ptr: i32,
             key_len: i32,
             out_ptr: i32,
             out_cap: i32|
             -> i32 {
                if !caller.data().allow_kv || key_ptr < 0 || key_len < 0 || out_ptr < 0 || out_cap < 0 {
                    return -1;
                }
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return -1;
                };
                let mut key_buf = vec![0u8; (key_len as usize).min(4096)];
                if mem.read(&caller, key_ptr as usize, &mut key_buf).is_err() {
                    return -1;
                }
                let Ok(key) = std::str::from_utf8(&key_buf) else {
                    return -1;
                };
                let Some(val) = caller.data().kv.get(key) else {
                    return 0;
                };
                let Ok(encoded) = serde_json::to_vec(val) else {
                    return -1;
                };
                if encoded.len() > out_cap as usize {
                    return -2;
                }
                if mem.write(&mut caller, out_ptr as usize, &encoded).is_err() {
                    return -1;
                }
                encoded.len() as i32
            },
        )
        .map_err(|e| format!("link synara::kv_get: {e}"))?;

    linker
        .func_wrap(
            "synara",
            "kv_set",
            |mut caller: Caller<'_, HostState>,
             key_ptr: i32,
             key_len: i32,
             val_ptr: i32,
             val_len: i32|
             -> i32 {
                if !caller.data().allow_kv || key_ptr < 0 || key_len < 0 || val_ptr < 0 || val_len < 0 {
                    return -1;
                }
                let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
                    return -1;
                };
                let mut key_buf = vec![0u8; (key_len as usize).min(4096)];
                let mut val_buf = vec![0u8; (val_len as usize).min(65536)];
                if mem.read(&caller, key_ptr as usize, &mut key_buf).is_err()
                    || mem.read(&caller, val_ptr as usize, &mut val_buf).is_err()
                {
                    return -1;
                }
                let Ok(key) = std::str::from_utf8(&key_buf) else {
                    return -1;
                };
                let Ok(val) = serde_json::from_slice::<Value>(&val_buf) else {
                    return -1;
                };
                let data = caller.data_mut();
                data.kv.insert(key.to_string(), val);
                data.kv_dirty = true;
                0
            },
        )
        .map_err(|e| format!("link synara::kv_set: {e}"))?;

    linker
        .func_wrap(
            "synara",
            "log",
            |_caller: Caller<'_, HostState>, _ptr: i32, _len: i32| {
                // Intentionally a silent no-op in sandboxed hooks so mods cannot spam stdout.
            },
        )
        .map_err(|e| format!("link synara::log: {e}"))?;

    Ok(())
}

/// Bridge a Claude Code plugin directory (`.claude-plugin/plugin.json` + `hooks/hooks.json`)
/// into a capability-gated `ModManifest`.
///
/// Safety rule: imported Claude Code plugins ALWAYS start disabled until the user explicitly
/// approves their declared capabilities in Synara.
pub fn bridge_claude_plugin_dir(plugin_dir: &Path) -> Option<ModManifest> {
    let plugin_json_path = plugin_dir.join(".claude-plugin").join("plugin.json");
    let hooks_json_path = plugin_dir.join("hooks").join("hooks.json");
    if !plugin_json_path.is_file() && !hooks_json_path.is_file() {
        return None;
    }

    let plugin_meta: Value = std::fs::read(&plugin_json_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let dir_name = plugin_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("claude-plugin");
    let raw_id = plugin_meta
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(dir_name);
    let id = format!("claude-{}", raw_id.to_ascii_lowercase().replace(' ', "-"));
    let name = plugin_meta
        .get("displayName")
        .or_else(|| plugin_meta.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(dir_name)
        .to_string();
    let version = plugin_meta
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("0.1.0")
        .to_string();
    let description = plugin_meta
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("Imported Claude Code plugin (hooks bridge).")
        .to_string();
    let author = plugin_meta
        .get("author")
        .and_then(|v| v.as_str().or_else(|| v.get("name").and_then(|n| n.as_str())))
        .unwrap_or("Claude Plugin")
        .to_string();

    let mut capabilities = Vec::new();
    let mut tool_rules = Vec::new();
    let mut claude_modules = Vec::new();

    if let Ok(bytes) = std::fs::read(&hooks_json_path) {
        if let Ok(hooks_doc) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(mods_arr) = hooks_doc.get("modules").and_then(|v| v.as_array()) {
                for m in mods_arr {
                    if let Some(s) = m.as_str() {
                        claude_modules.push(s.to_string());
                    }
                }
            }
            let pre_tool = hooks_doc
                .get("hooks")
                .and_then(|h| h.get("PreToolUse"))
                .or_else(|| hooks_doc.get("PreToolUse"))
                .and_then(|v| v.as_array());
            if let Some(entries) = pre_tool {
                for (idx, entry) in entries.iter().enumerate() {
                    if let Some(matcher) = entry.get("matcher").and_then(|v| v.as_str()) {
                        let reason = entry
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                format!("Claude PreToolUse guard matched `{matcher}`")
                            });
                        tool_rules.push(ToolGuardRule {
                            id: format!("claude-pretool-{idx}"),
                            pattern: matcher.to_string(),
                            action: "ask_user".to_string(),
                            reason,
                            risk: "high".to_string(),
                        });
                    }
                }
            }
        }
    }

    if !tool_rules.is_empty() || !claude_modules.is_empty() {
        capabilities.push(ModCapability::HookToolCall);
    }

    let wasm_candidate = plugin_dir.join("mod.wasm");
    let wasm_entry = if wasm_candidate.is_file() {
        Some("mod.wasm".to_string())
    } else {
        None
    };

    Some(ModManifest {
        id,
        name,
        version,
        description,
        author,
        builtin: false,
        capabilities,
        commands: vec![],
        tool_rules,
        composer_band_text: None,
        dock_pane_title: None,
        dock_pane_body: None,
        wasm_entry,
        claude_hook_modules: claude_modules,
    })
}
