# Rune port — roadmap

Native Rust replacement for the Electron shell, pixel-perfect 1:1 against the
latest Electron app. Branch `Rune` on github.com/cmdr-chara/Rust-Synara.

## Done

- All surfaces present and navigable: rail, sidebar, home hero + composer, thread
  transcript (markdown, tool groups, "Worked for Ns" rows), inline visuals
  (tables, charts, stats, callouts, choices, tabs), inbox, tasks + kanban,
  codereview (list/PR/diff/comments/merge), automations (list/detail/create/run),
  hubs, synbot, design, spaces, settings, dialogs, toasts, light + dark themes.
- Fonts: Cal Sans embedded for display, `.AppleSystemUIFont` for UI — ink-width exact.
- Alto gates (synbot/design) spec-exact; signed-out wiring via `account.status`.
- Temple hero texture: full upstream pipeline ported (blur, unsharp, Bayer dither,
  quiet zones, dot mask), density calibrated to the live render (26.2% vs 26.9%).
- Real provider turns end-to-end (deepseek/commandcode) with streaming.
- `LineHeightMode::TopAligned` — CSS-like ink placement, title ink pixel-exact.
- ACP discovery no longer triggers OAuth browser spam.

## Current red-overlay diffs (same backend, same data)

| surface | diff |
|---|---|
| tasks | 0.9% ✓ |
| hubs | 0.9% ✓ |
| automations | 1.6% |
| inbox | 1.8% |
| codereview | 1.9% |
| design | 1.9% |
| synbot | 2.5% |

## Remaining, in priority order

1. **Font rasterization parity (parley vs Chromium)** — the 1–2% floor on every
   surface: per-glyph antialiasing/sub-pixel differences produce halo in the diff
   even when geometry is exact. Needs framework-level work in rune-text line
   metrics (vendor rune, align line-box placement to CSS half-leading). Unlocks <1%.
2. **Rich composer** — true multiline editing, image paste, mentions, inline chips.
   rune's text input is single-line-grade today; this is framework work.
3. **Browser pane in the dock** — impossible inside rune (no webview); needs a
   native webview embedded outside the framework.
4. **ACP provider verification** beyond deepseek (claude/codex/devin with real
   credentials, end-to-end turns).
5. **Cloud account/quota** — "Left on Devin" card and Alto subscription state need
   the real Synara cloud.
6. Per-surface micro-offsets (1–8px vertical, padding) — mostly fall out of item 1.
7. Home/spaces texture: per-pixel match is unreachable by construction on a
   stochastic dot lattice; visual fidelity is already close. Grid alignment can
   still improve.

## Measurement caveats

- refs11 reference captures are 713px-content-height geometry; vertically-centered
  gates can't pixel-match against an 800px shell — use DOM box measurements instead.
- The red-overlay metric counts font antialiasing halo as diff; upstream-vs-upstream
  self-diff is 0%, but cross-rasterizer text can never hit 0.
