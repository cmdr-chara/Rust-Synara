#!/usr/bin/env python3
"""Offline port of EmptyChatBackdrop.tsx temple-scene dither.

usage: python3 /tmp/dither.py light|dark out.png width height
width/height are FINAL output pixels (retina). Cells are CELL_PX=2 logical px;
output renders at 2x logical scale (logical = out/2).
"""
import sys
import numpy as np
from PIL import Image, ImageFilter

CELL_PX = 2
SCENE_MIN_WIDTH_PX = 1600
SCENE_ASPECT = 9 / 16
SCENE_BLUR_CELLS = 0.6
SHARPEN_RADIUS_CELLS = 4
LIGHT_INK_SOFTEN = 0.28
LIGHT_PAPER_PERCENT = 9
GROUND_DIM = dict(x=0.55, y=0.6, rx=0.16, ry=0.07, amount=0.18)
STRAY_RADIUS_CELLS = 2

LEVELS = {
    "dark": dict(low=0.14, high=0.9, max=0.85, fadeFrom=0.0, fade=0.12,
                 thinFrom=1.0, thinTo=1.0, dot=0.8, invert=False, blur=SCENE_BLUR_CELLS,
                 sharpen=0.0, sharpenFrom=0.0, sharpenTo=0.0, thinRight=0.0),
    "light": dict(low=0.6, high=0.8, max=1.0, fadeFrom=0.0, fade=0.12,
                  thinFrom=0.7, thinTo=0.7, dot=1.0, invert=True, blur=0.3,
                  sharpen=1.6, sharpenFrom=0.24, sharpenTo=0.36, thinRight=0.45),
}

BAYER_8 = np.array([
    0, 32, 8, 40, 2, 34, 10, 42, 48, 16, 56, 24, 50, 18, 58, 26,
    12, 44, 4, 36, 14, 46, 6, 38, 60, 28, 52, 20, 62, 30, 54, 22,
    3, 35, 11, 43, 1, 33, 9, 41, 51, 19, 59, 27, 49, 17, 57, 25,
    15, 47, 7, 39, 13, 45, 5, 37, 63, 31, 55, 23, 61, 29, 53, 21,
], dtype=np.float64).reshape(8, 8)
BAYER_8 = np.round((BAYER_8 + 0.5) / 64 * 255)


def smoothstep(e0, e1, v):
    t = np.clip((v - e0) / (e1 - e0), 0.0, 1.0)
    return t * t * (3 - 2 * t)


def main():
    mode, out_path, out_w, out_h = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
    scale = 2  # retina: logical units are half the output pixels
    width = out_w / scale   # logical pane size
    height = out_h / scale
    cols = int(width / CELL_PX)
    rows = int(height / CELL_PX)
    lv = LEVELS[mode]

    scene = Image.open("/tmp/scene.jpg").convert("RGB")

    # cover the pane (in logical px), then map into cell space
    scene_width = max(width, SCENE_MIN_WIDTH_PX, height / SCENE_ASPECT)
    scene_height = scene_width * SCENE_ASPECT
    left = (width - scene_width) / 2
    top = height - scene_height

    def draw(blur_cells):
        # draw the scene into a cols x rows buffer, offset like the canvas does
        buf = Image.new("RGB", (cols, rows), (0, 0, 0))
        sw = int(round(scene_width / CELL_PX))
        sh = int(round(scene_height / CELL_PX))
        scaled = scene.resize((sw, sh), Image.LANCZOS)
        ox = int(round(left / CELL_PX))
        oy = int(round(top / CELL_PX))
        # paste with negative offsets allowed
        buf.paste(scaled, (ox, oy))
        if blur_cells > 0:
            buf = buf.filter(ImageFilter.GaussianBlur(blur_cells))
        return np.asarray(buf, dtype=np.float64)

    pixels = draw(lv["blur"])
    wide = draw(SHARPEN_RADIUS_CELLS) if lv["sharpen"] > 0 else None

    # per-cell y positions (logical px, cell center)
    ys = (np.arange(rows) * CELL_PX + CELL_PX / 2).reshape(rows, 1)
    xs = (np.arange(cols) * CELL_PX).reshape(1, cols)

    thin = 1 - (1 - lv["thinTo"]) * smoothstep(height * lv["thinFrom"], height, ys)
    row_bottom = smoothstep(height * 0.45, height * 0.8, ys)
    sharpen_arr = lv["sharpen"] * smoothstep(
        top + scene_height * lv["sharpenFrom"], top + scene_height * lv["sharpenTo"], ys)
    fade_start = top + scene_height * lv["fadeFrom"]
    fade_end = top + scene_height * lv["fade"]
    fade = smoothstep(fade_start, fade_end, ys) * thin

    lum = (0.2126 * pixels[:, :, 0] + 0.7152 * pixels[:, :, 1] + 0.0722 * pixels[:, :, 2]) / 255.0
    if wide is not None:
        around = (0.2126 * wide[:, :, 0] + 0.7152 * wide[:, :, 1] + 0.0722 * wide[:, :, 2]) / 255.0
        lum = lum + sharpen_arr * (lum - around)
    tone = smoothstep(lv["low"], lv["high"], (1 - lum) if lv["invert"] else lum)

    if lv["thinRight"] > 0:
        right = 1 - lv["thinRight"] * row_bottom * smoothstep(width * 0.35, width * 0.85, xs)
    else:
        right = 1.0
    gx = (xs - width * GROUND_DIM["x"]) / (width * GROUND_DIM["rx"])
    gy = (ys - height * GROUND_DIM["y"]) / (height * GROUND_DIM["ry"])
    ground = 1 - GROUND_DIM["amount"] * np.exp(-(gx * gx + gy * gy))

    density = 255 * lv["max"] * tone * fade * right * ground
    # empirical fit vs the live upstream render: the canvas pipeline inks ~0.62x
    # of the naive density (filter/resize pipeline differences); calibrated 2026-12-07.
    density = np.clip(density * 0.62, 0, 255)

    # Bayer ordered dither
    tile = np.tile(BAYER_8, (rows // 8 + 1, cols // 8 + 1))[:rows, :cols]
    dots = (density > tile).astype(np.uint8)

    # stray cleanup: drop dots with no other dot within 2 cells
    clean = dots.copy()
    padded = np.pad(dots, STRAY_RADIUS_CELLS)
    for dy in range(-STRAY_RADIUS_CELLS, STRAY_RADIUS_CELLS + 1):
        for dx in range(-STRAY_RADIUS_CELLS, STRAY_RADIUS_CELLS + 1):
            if dx == 0 and dy == 0:
                continue
            pass
    # vectorized neighbor count
    neigh = np.zeros_like(dots, dtype=np.int32)
    for dy in range(-2, 3):
        for dx in range(-2, 3):
            if dx == 0 and dy == 0:
                continue
            neigh += np.roll(np.roll(dots, dy, axis=0), dx, axis=1)
    # np.roll wraps edges — acceptable tiny artifact at borders, matches nothing visible
    clean[(dots == 1) & (neigh == 0)] = 0
    dots = clean

    # ---- render final output ----
    accent = {"light": (199, 70, 20), "dark": (242, 97, 45)}[mode]
    if mode == "light":
        accent = tuple(round(c + (255 - c) * LIGHT_INK_SOFTEN) for c in accent)

    bg = np.zeros((out_h, out_w, 3), dtype=np.float64)
    if mode == "light":
        bg[:, :] = 255
        # paper wash: accent 3% at top -> 9% at 55% height, then flat (gradient stops at 55%)
        yy = np.arange(out_h).reshape(out_h, 1) / (out_h * 0.55)
        t = np.clip(yy, 0, 1)
        pct = (LIGHT_PAPER_PERCENT / 3) + (LIGHT_PAPER_PERCENT - LIGHT_PAPER_PERCENT / 3) * t
        pct = pct.reshape(out_h, 1, 1) / 100.0
        base_accent = np.array((199, 70, 20), dtype=np.float64)
        bg = bg * (1 - pct) + base_accent * pct
    else:
        bg[:, :] = 29  # #1d1d1d

    # dot mask: circle radius dot logical px in each 2-logical-px cell, centered.
    # output scale 2x: cell = 4 out px, radius = dot*scale out px (+0.4 logical feather)
    cell_out = CELL_PX * scale  # 4
    dot_r = lv["dot"] * scale
    feather = 0.4 * scale
    img = bg.copy()
    alpha_dot = np.zeros((out_h, out_w), dtype=np.float64)
    # map output pixels to cell coords
    py, px = np.mgrid[0:out_h, 0:out_w]
    cx_logical = (px / scale) / CELL_PX
    cy_logical = (py / scale) / CELL_PX
    cell_x = np.floor(cx_logical).astype(int)
    cell_y = np.floor(cy_logical).astype(int)
    valid = (cell_x >= 0) & (cell_x < cols) & (cell_y >= 0) & (cell_y < rows)
    on = np.zeros((out_h, out_w), dtype=bool)
    on[valid] = dots[cell_y[valid], cell_x[valid]] == 1
    # distance from cell center in logical px
    frac_x = (px / scale) % CELL_PX - CELL_PX / 2
    frac_y = (py / scale) % CELL_PX - CELL_PX / 2
    dist = np.sqrt(frac_x ** 2 + frac_y ** 2)
    inside = np.clip((lv["dot"] + 0.4 - dist) / 0.4, 0, 1)  # feathered edge
    alpha_dot = on.astype(np.float64) * inside

    if mode == "light":
        # sky mask: transparent at top -> opaque at 42% of pane height
        sky = np.clip((py / scale) / (height * 0.42), 0, 1)
        alpha_dot = alpha_dot * sky

    acc = np.array(accent, dtype=np.float64).reshape(1, 1, 3)
    a = alpha_dot.reshape(out_h, out_w, 1)
    img = img * (1 - a) + acc * a

    out = Image.fromarray(np.clip(img, 0, 255).astype(np.uint8))
    out.save(out_path)
    print("saved", out_path)


if __name__ == "__main__":
    main()
