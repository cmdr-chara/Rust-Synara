# SynBot mascot artwork

Ported from upstream `apps/web/src/components/synbot/kit/synbot-mascots.svg`
(creature body + eyes + one outfit layer per shape, composited into
`combo-<shape>.svg`). gpui's `svg()` element renders monochrome masks, so the
composites are baked to the `combo-*.png` files the shell draws; only the tile
background carries the bot's own color at runtime, exactly like upstream.

Regenerate PNGs (256px) with resvg, e.g. the throwaway crate used originally:

    for f in combo-*.svg; do svgbake "$f" "${f%.svg}.png" 256; done
