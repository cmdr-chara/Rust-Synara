# Rune terminal rendering parity

This document records how the native Rune terminal maps the xterm.js addons used by the Electron terminal. It is a compatibility matrix, not a claim of byte-for-byte renderer equivalence.

| xterm.js feature | Rune status | Behavioral difference |
|---|---|---|
| Unicode11 addon 0.9.x | Partial | `vt100` 0.18.1 uses `unicode-width` 0.2.3. Wide characters, zero-width continuations, combining characters, and emoji presentation variation selectors are handled, but width is still primarily calculated per input character. Fully-qualified ZWJ emoji sequences and other grapheme-cluster width rules are not guaranteed to occupy the same cells as xterm with `unicode.activeVersion = "11"`. Search, link hit-testing, and cursor columns are character-oriented rather than full display-cell oriented. |
| Ligatures addon 0.10.x | Not implemented | Rune's monospace text layout disables `liga`, `clig`, `calt`, and `dlig` so terminal glyphs keep cell ownership. Sequences such as `->` and `=>` remain separate glyphs even in fonts with programming ligatures. Implementing xterm-style ligatures requires shaped clusters that span cells without changing terminal column semantics. |
| Image addon 0.9.x | Not implemented | Upstream supports SIXEL and iTerm inline image protocol output. `vt100` has no image-plane model for either protocol, so these sequences are not rendered. Support requires parsing the protocols, retaining image payloads through resize/reflow/scrollback, and compositing images above the cell grid. |
| WebGL addon 0.19.x | Functional equivalent, not API parity | Rune does not use a DOM canvas or the xterm WebGL addon. Terminal text is rendered by Rune's native GPU text/atlas pipeline together with the rest of the shell. There is no WebGL context-loss fallback lifecycle because there is no WebGL context; exact texture-atlas behavior and performance characteristics differ. |

## Column position caveat

Terminal logical rows store text and columns as they are exposed by `vt100`. That is sufficient for single-width terminal text and common wide glyphs, but it is not a complete Unicode11 display-cell model. Features that map buffer positions to visual positions currently share this limitation:

- search match rectangles;
- URL/path link hit-testing and hover underline;
- mouse reporting coordinates;
- cursor positioning around complex grapheme clusters.

Do not treat search/link/mouse verification with ASCII output as proof of Unicode11 parity.

## Implementation direction

The reversible order for closing the remaining gaps is:

1. Add conformance tests for Unicode11 width cases, especially ZWJ emoji, combining sequences, variation selectors, and ambiguous-width characters.
2. Decide whether to patch or replace `vt100` for grapheme-aware cells before implementing ligatures or images, because both depend on correct cell ownership.
3. Add ligature shaping only if ligature clusters can preserve xterm's terminal-column behavior.
4. Add an image-plane parser/compositor for SIXEL and iTerm IIP after scrollback/reflow ownership is defined.
5. Keep the native GPU renderer; do not add a WebGL implementation unless a platform requires it.
