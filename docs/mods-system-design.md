# Synara Mods system design

Status: Phase 1–3 implemented (`rust/app/src/mods.rs`, `rust/app/src/mods_wasm.rs`, `rust/shell/src/mods_ui.rs`).

## Relationship to content packages

`docs/extension-system-design.md` defines zero-execution **content packages** (`skill`, `prompt-template`, `theme`, `connector-preset`).
**Synara Mods** are a strictly separate, capability-gated layer for executable extensions:

- A content package never runs code.
- A mod must declare its required capabilities in `mod.json` and is **disabled by default** until the user explicitly approves its capabilities in *Plugins & Skills → Mods*.
- Repository files, provider output, and imported logs can never activate or grant capabilities to a mod.

## Storage & manifest layout

Mods live in `<synara-home>/mods/<mod-id>/<version>/` (or `<synara-home>/mods/<mod-id>/` during local development):

```text
<synara-home>/mods/<mod-id>/
├── mod.json          # manifest, declared capabilities, UI slots, slash commands, hook rules
└── entry.*           # (Phase 3) WASM component (.wasm) or opt-in local stdio RPC runner
```

### Capabilities

Every mod declares an explicit list of capabilities:

| Capability | Meaning |
|---|---|
| `ui.composer_band` | Render a compact declarative strip above the composer (e.g. `token-weather`) |
| `ui.dock_pane` | Render a declarative pane in the right dock (e.g. `Mods` tab) |
| `ui.status_badge` | Render a compact pill badge in the top/status bar |
| `ui.tool_row` | Customize tool call row rendering |
| `command.slash` | Register instant `/command` actions executed without starting an LLM turn |
| `hook.turn` | Observe or annotate turns (`before_turn`) |
| `hook.tool_call` | Guard tool calls (`Allow`, `Block`, `Rewrite`, `AskUser` — e.g. `blast-radius`) |
| `state.kv` | Mod-scoped persistent key-value state |
| `host.synara_mcp` | Invoke Synara MCP tools (`synara_*`, `browser_*`) |
| `host.fs_read` | Read-only filesystem access within approved roots (Phase 3 WASM WASI) |
| `host.net` | Outbound HTTP allowlisted by host (Phase 3 WASM WASI) |

## Multi-provider hook lifecycle (`rust/app`)

Hooks run in `rust/app` so every provider (Claude, Codex, OpenCode, Pi, ACP) shares the same mod surface:

- `mods.list` — returns installed/built-in mods, declared capabilities, enabled state, and declared slash commands.
- `mods.setEnabled` — enables or disables a mod with explicit capability approval persistence (`<synara-home>/mods/state.json`).
- `mods.evaluateUi` — returns declarative UI trees for `composer.band`, `dock.pane`, and `status.badge` given current thread/usage context.
- `mods.runSlash` — runs an instant `/command` without opening an LLM turn.
- `mods.dispatchAction` — handles button/toggle actions triggered from Rune UI slots.
- `mods.evaluateToolCall` — runs `before_tool_call` guards (`Allow`, `Block`, `AskUser`, `Rewrite`) with a strict latency budget (`<= 50 ms`).

## Declarative UI for Rune (`rust/shell`)

Mods never access `wgpu` or internal layout structs directly. They return a typed declarative node tree rendered natively by `rust/shell/src/mods_ui.rs` using the active Rune `Kit` theme tokens:

- Layout: `Row`, `Col`, `Spacer`
- Content: `Text`, `Badge`, `Progress`, `Sparkline`, `Code`
- Interactive: `Button { label, action_id, tone }`

Built-in reference mods shipped out of the box (opt-in or toggleable in *Plugins & Skills → Mods*):

1. **`token-weather`**: renders a live context-window forecast strip in `composer.band` + breakdown in `dock.pane` and provides `/weather`.
2. **`blast-radius`**: inspects shell/destructive tool calls (`rm -rf`, `git push --force`, `git reset --hard`, `DROP TABLE`, etc.) in `before_tool_call`, surfaces risky calls with `AskUser` / `Block`, and provides `/blast`.

## Phase 3: Fuel-metered WASM sandbox (`wasmi`) & Claude Code bridge

`rust/app/src/mods_wasm.rs` runs disk mods declaring `"wasmEntry": "mod.wasm"` inside a pure-Rust `wasmi` sandbox:

- **Deny-by-default**: zero WASI filesystem, network, env, or process imports; only capability-checked `synara::kv_get`, `synara::kv_set`, and `synara::log`.
- **Resource limits**: hard `4 MiB` linear memory cap (`StoreLimits`) + deterministic CPU fuel budget (`DEFAULT_FUEL_BUDGET = 2_000_000`) that kills runaway/infinite-loop hooks immediately.
- **Guest ABI**: exports `memory`, `synara_alloc(len: i32) -> i32`, and any subset of `synara_before_tool_call`, `synara_evaluate_ui`, `synara_run_slash`, `synara_dispatch_action` returning packed `(ptr << 32) | len` UTF-8 JSON.
- **Claude Code bridge**: plugin directories under `<synara-home>/mods/` containing `.claude-plugin/plugin.json` and/or `hooks/hooks.json` are automatically bridged into capability-gated manifests (disabled by default until approved).
