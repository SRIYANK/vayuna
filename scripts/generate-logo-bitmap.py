#!/usr/bin/env python3
"""Render the neutral Vayuna mark to premultiplied BGRA for native chrome.

Geometry mirrors vayunaLogo() in src/main.ts (120x120 viewBox, mono
grey->white gradient on a dark squircle). Output is a raw 48x48
premultiplied-BGRA file embedded with include_bytes! so the native
strip needs no image decoder for its own logo. Re-run after any
logo geometry change:

    python3 scripts/generate-logo-bitmap.py
"""
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 48
SS = 8  # supersample factor
W = SIZE * SS
S = W / 120.0


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


C1 = (0x9A, 0xA0, 0xA6)
C2 = (0xE8, 0xEA, 0xED)


def grad(x, y):
    # SVG linearGradient (18,102)->(102,18) in viewBox units.
    vx, vy = x / S, y / S
    t = ((vx - 18) * 84 + (vy - 102) * -84) / (84 * 84 + 84 * 84)
    return lerp(C1, C2, max(0.0, min(1.0, t)))


img = Image.new("RGBA", (W, W), (0, 0, 0, 0))
d = ImageDraw.Draw(img)
# Squircle + hairline rim.
d.rounded_rectangle([4 * S, 4 * S, 116 * S, 116 * S], radius=30 * S, fill=(0x26, 0x28, 0x2C, 255))
d.rounded_rectangle(
    [4 * S, 4 * S, 116 * S, 116 * S], radius=30 * S,
    outline=(255, 255, 255, 36), width=max(1, round(2 * S)),
)
# Wind streaks (gradient approximated per streak by midpoint colour).
for (x0, x1, y, alpha) in [(14, 40, 44, 115), (10, 32, 60, 71)]:
    c = grad((x0 + x1) / 2 * S, y * S)
    d.line([x0 * S, y * S, x1 * S, y * S], fill=c + (alpha,), width=round(6 * S))
    for cx in (x0, x1):
        r = 3 * S
        d.ellipse([cx * S - r, y * S - r, cx * S + r, y * S + r], fill=c + (alpha,))
# V body: polygon from the SVG path (curve at the point approximated).
v_poly = [(28, 26), (48, 26), (62, 62), (74, 26), (94, 26), (68, 94), (62, 97), (56, 94)]
mask = Image.new("L", (W, W), 0)
ImageDraw.Draw(mask).polygon([(x * S, y * S) for x, y in v_poly], fill=255)
grad_img = Image.new("RGBA", (W, W))
gp = grad_img.load()
for y in range(W):
    for x in range(W):
        gp[x, y] = grad(x, y) + (255,)
img.paste(grad_img, (0, 0), mask)
# Highlight facet on the right arm.
facet = [(62, 62), (74, 26), (94, 26), (68, 94), (62, 97)]
fmask = Image.new("L", (W, W), 0)
ImageDraw.Draw(fmask).polygon([(x * S, y * S) for x, y in facet], fill=46)
img.paste(Image.new("RGBA", (W, W), (255, 255, 255, 255)), (0, 0), fmask)
# Terminal dot.
c = grad(97 * S, 84 * S)
r = 4 * S
d = ImageDraw.Draw(img)
d.ellipse([97 * S - r, 84 * S - r, 97 * S + r, 84 * S + r], fill=c + (255,))

img = img.resize((SIZE, SIZE), Image.LANCZOS)
out = bytearray()
for r_, g_, b_, a_ in img.getdata():
    # Premultiplied BGRA, matching FaviconPixels / AlphaBlend.
    out += bytes((b_ * a_ // 255, g_ * a_ // 255, r_ * a_ // 255, a_))
dest = Path(__file__).resolve().parent.parent / "src-tauri" / "resources" / "logo-neutral-48.bgra"
dest.parent.mkdir(parents=True, exist_ok=True)
dest.write_bytes(bytes(out))
print(f"wrote {dest} ({len(out)} bytes)")
