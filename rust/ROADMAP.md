# Rune port — roadmap

Native Rust replacement for the Electron shell, pixel-perfect 1:1 against the
latest Electron app. Branch `Rune` on github.com/cmdr-chara/Rust-Synara.

## Done

- **All surfaces present and navigable**: rail, sidebar (`Synara` / `Hubs` surface picker + live thread search), home hero + concentric composer, thread transcript (markdown, tool groups, "Worked for Ns" rows), inline visuals (tables, charts, stats, callouts, choices, tabs), inbox, tasks + kanban, codereview (list/PR/diff/comments/merge), automations (list/detail/create/run), hubs, synbot, design, spaces, settings, dialogs, toasts, light + dark themes.
- **Fonts & typography**: Cal Sans embedded for display (`17px` wordmark & panel titles), `.AppleSystemUIFont` for UI, `ui-monospace` for code, hero tracking `-0.45px`, `LineHeightMode::TopAligned`.
- **SVGs, provider icons & dark palette**: Central SVG icons verbatim from upstream, provider icons (Claude `#D97757`, OpenCode reversed dark, Cursor full viewBox, Antigravity gradient), exact `#1d1d1d`/`#151515`/`#111111`/`#171717` luminance parity.
- **Motion & animations**: upstream disclosure/chevron (`220ms`), chat/sidebar enter, composer label blur+opacity, popover/dialog/toast pop, stepped spinner, dock width slide, matched-geometry tab indicator.
- **Rich composer**: `rune::auto_grow` multiline editing (1–6 / 2–8 lines), attachment chips, clipboard image paste (`⌘V` / `+` menu → `~/.synara/paste-cache/`), inline `@` file/project mentions popover, model picker 1:1 with effort slider & fast-mode.
- **Synara Design (Paper-style canvas)**: native infinite pan/zoom canvas (`0.05×–8×`), frame drag + stage pan + wheel/pinch zoom, nested CSS layer renderer, Layers/Pages/Comments panels, Inspector, `canvas.*` WS-RPCs (`list`, `get`, `layout`, live `canvas.subscribe`), and 2× Retina PNG export.
- **Billing & Cloud Quota**: real WS-RPCs (`account.billingStatus`, `account.billingCheckout`, `account.billingPortal` with URL validation) and live `server.listProviderUsage` wiring for the Inbox "Left on Devin" quota card.
- **Browser dock pane**: URL bar with Back/Forward/Reload history, localhost dev presets, live HTTP fetch preview, and native macOS `WKWebView` companion window (`rust/native/webview/SynaraWebView.swift`, with Web Inspector enabled and system browser fallback).
- **Temple hero texture**: full upstream procedural pipeline ported for both dark and light mode (blur, unsharp, Bayer dither, quiet zones, dot mask), cached JPEG→luma (`OnceLock`, ~8ms `--release`).
- **Performance & invariants**: `ansi_segments` O(1) revision cache (`166 ns` warm hit), UTF-8 safe terminal scrollback trimming, bounded CSI expansion, 51 unit/property/layout tests.

## Current pixel diffs vs Electron (`1200×800 @2x`, `diff > 24px`)

| surface | diff (>24px) |
|---|---:|
| tasks-dark | **0.55%** ✓ |
| automations-dark | **0.92%** ✓ |
| codereview-dark | **1.23%** |
| design-dark | **1.34%** |
| inbox-dark | **1.53%** |

## Remaining (external / framework-level)

1. **Font rasterization parity (parley vs Chromium)** — framework-level work in `rune-text` to eliminate the 1–1.5% sub-pixel antialiasing halo floor.
2. **Embedded WebView (`WKWebView` / `wry`)** — true interactive JS/DOM rendering inside the Browser dock rectangle requires an out-of-framework native WebView child window (current dock provides URL navigation, live HTTP preview, and native browser handoff `↗`).
3. **Live cloud & multi-provider ACP verification** — end-to-end verification with real authenticated credentials for Claude, Codex, Devin, Polar billing checkout, and Synara Alto cloud sync.
