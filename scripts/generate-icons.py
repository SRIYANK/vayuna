#!/usr/bin/env python3
"""Regenerate Vayuna's Tauri icons from embedded geometry.

Source of truth for the icon artwork (the wind-swept "V" on a deep-green
squircle, matching src/assets/logo.svg). The generated PNG/ICO files live in
src-tauri/icons/ and are committed because Tauri needs them at build time,
but they can always be reproduced with:

    python3 scripts/generate-icons.py

Requires Pillow (pip install Pillow). No other dependencies: the artwork is
drawn with PIL shapes at 4x supersampling and downscaled with Lanczos, so
edges stay smooth at every size down to 16x16 in the .ico.
"""

import sys
from pathlib import Path

try:
    from PIL import Image, ImageDraw
except ImportError:
    sys.exit(
        "error: Pillow is required to generate icons.\n"
        "Install it with:  pip install Pillow\n"
        "(or: python3 -m pip install Pillow)"
    )

# Geometry is defined in the logo.svg viewBox (120x120) and scaled up.
VIEWBOX = 120
BASE = 1024          # master icon.png size
SS = 4               # supersampling factor
S = BASE * SS        # drawing canvas size
K = S / VIEWBOX      # viewBox unit -> canvas pixel


def pt(x, y):
    return (x * K, y * K)


def hex_rgb(h):
    h = h.lstrip("#")
    return tuple(int(h[i:i + 2], 16) for i in (0, 2, 4))


def gradient(size, stops, diagonal=True):
    """RGB gradient image. stops: [(offset 0..1, '#rrggbb'), ...].

    Diagonal runs top-left -> bottom-right. Built small and upscaled;
    gradients are smooth so bicubic upscaling is lossless in practice.
    """
    small = 256
    img = Image.new("RGB", (small, small))
    px = []
    stops = [(o, hex_rgb(c)) for o, c in stops]
    for y in range(small):
        for x in range(small):
            t = (x + y) / (2 * (small - 1)) if diagonal else y / (small - 1)
            for (o0, c0), (o1, c1) in zip(stops, stops[1:]):
                if t <= o1:
                    f = 0.0 if o1 == o0 else (t - o0) / (o1 - o0)
                    px.append(tuple(round(a + (b - a) * f)
                                    for a, b in zip(c0, c1)))
                    break
            else:
                px.append(stops[-1][1])
    img.putdata(px)
    return img.resize((size, size), Image.BICUBIC)


def mask(draw_fn):
    m = Image.new("L", (S, S), 0)
    draw_fn(ImageDraw.Draw(m))
    return m


def paste(canvas, fill, m, opacity=1.0):
    """Composite `fill` (RGB image or colour) through mask `m`."""
    if opacity < 1.0:
        m = m.point(lambda v: int(v * opacity))
    if isinstance(fill, tuple):
        fill = Image.new("RGB", (S, S), fill)
    canvas.paste(fill, (0, 0), m)


def draw_master():
    canvas = Image.new("RGBA", (S, S), (0, 0, 0, 0))

    tile_grad = gradient(S, [(0, "#0d2016"), (1, "#060d09")])
    # Wind-green gradient: lime at the top fading to deep green at the
    # bottom (vertical, as in the shipped icon; logo.svg's stops, tuned).
    v_grad = gradient(S, [(0, "#a3e635"), (0.45, "#57d95e"), (1, "#1fae62")],
                      diagonal=False)

    # Deep-green squircle tile.
    tile = mask(lambda d: d.rounded_rectangle(
        [pt(4, 4), pt(116, 116)], radius=30 * K, fill=255))
    paste(canvas, tile_grad, tile)

    # Gradient rim around the tile.
    rim = mask(lambda d: d.rounded_rectangle(
        [pt(4, 4), pt(116, 116)], radius=30 * K, outline=255, width=round(2 * K)))
    paste(canvas, hex_rgb("#1a703a"), rim)

    # Wind streaks trailing the V.
    for (x0, x1, y, colour) in [(14, 40, 44, "#1c7b40"),
                                 (10, 32, 60, "#15552e")]:
        streak = mask(lambda d, x0=x0, x1=x1, y=y: d.line(
            [pt(x0, y), pt(x1, y)], fill=255, width=round(6 * K)))
        # Round the line caps.
        caps = mask(lambda d, x0=x0, x1=x1, y=y: [
            d.ellipse([pt(x - 3, y - 3), pt(x + 3, y + 3)], fill=255)
            for x in (x0, x1)])
        streak = Image.composite(
            Image.new("L", (S, S), 255), streak, caps)
        paste(canvas, hex_rgb(colour), streak)

    # The V. Left edge is the logo's gentle curve, approximated with points;
    # flat bottom between x=56 and x=68, inner notch at (62, 62).
    # Left edge: the logo's cubic curve M28 26 c7 22 16 44 28 68, sampled.
    curve = []
    p0, p1, p2, p3 = (28, 26), (35, 48), (44, 70), (56, 94)
    for i in range(17):
        t = i / 16
        curve.append(tuple(
            (1 - t) ** 3 * a + 3 * (1 - t) ** 2 * t * b
            + 3 * (1 - t) * t ** 2 * c + t ** 3 * d
            for a, b, c, d in zip(p0, p1, p2, p3)))
    v_poly = ([(28, 26), (48, 26), (62, 62), (74, 26), (94, 26), (68, 94)]
              + list(reversed(curve)))
    v = mask(lambda d: d.polygon([pt(x, y) for x, y in v_poly], fill=255))
    paste(canvas, v_grad, v)

    # Pale highlight facet on the right leg.
    facet = [(62, 62), (74, 26), (94, 26), (68, 94), (56, 94)]
    facet_m = mask(lambda d: d.polygon([pt(x, y) for x, y in facet], fill=255))
    paste(canvas, (234, 255, 243), facet_m, opacity=0.18)

    # Trailing dot.
    dot = mask(lambda d: d.ellipse([pt(93, 80), pt(101, 88)], fill=255))
    paste(canvas, hex_rgb("#2fe673"), dot)

    return canvas.resize((BASE, BASE), Image.LANCZOS)


def main():
    out_dir = Path(__file__).resolve().parent.parent / "src-tauri" / "icons"
    out_dir.mkdir(parents=True, exist_ok=True)

    master = draw_master()
    outputs = {
        "icon.png": BASE,
        "128x128@2x.png": 256,
        "128x128.png": 128,
        "32x32.png": 32,
    }
    for name, size in outputs.items():
        img = master if size == BASE else master.resize((size, size),
                                                         Image.LANCZOS)
        img.save(out_dir / name, optimize=True)
        print(f"wrote {out_dir / name} ({size}x{size})")

    ico_sizes = [(16, 16), (24, 24), (32, 32), (48, 48),
                 (64, 64), (128, 128), (256, 256)]
    master.save(out_dir / "icon.ico", format="ICO", sizes=ico_sizes)
    print(f"wrote {out_dir / 'icon.ico'} ({', '.join(str(s[0]) for s in ico_sizes)})")


if __name__ == "__main__":
    main()
