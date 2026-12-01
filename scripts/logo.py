"""Renders the greenci logo: a green slime that swallowed the red X, with a check for a highlight.

    python scripts/logo.py      (needs Pillow)

Writes docs/assets/logo.png (1024px, on a dark tile), logo-256.png and slime.png (no tile).
"""

import math
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

OUT = Path(__file__).resolve().parent.parent / "docs" / "assets"
K = 3  # draw big, scale down
S = 1024

BG = (13, 17, 23)
EDGE = (33, 38, 45)
RED = (248, 81, 73)


def body_points(cx, base, half, top, bottom, n=240):
    """A dome: a tall superellipse above the base line, a shallow one below."""
    pts = []
    for i in range(n):
        t = 2 * math.pi * i / n
        c, s = math.cos(t), math.sin(t)
        if s >= 0:
            x = half * math.copysign(abs(c) ** 0.92, c)
            y = -top * s ** 0.86
        else:
            x = half * math.copysign(abs(c) ** 0.62, c)
            y = bottom * (-s) ** 0.60
        pts.append(((cx + x) * K, (base + y) * K))
    return pts


def vertical_gradient(size, stops):
    """stops: [(position 0..1, rgb)]"""
    w, h = size
    column = Image.new("RGB", (1, h))
    px = column.load()
    for j in range(h):
        t = j / (h - 1)
        for (p0, c0), (p1, c1) in zip(stops, stops[1:]):
            if p0 <= t <= p1:
                u = (t - p0) / (p1 - p0)
                px[0, j] = tuple(round(a + (b - a) * u) for a, b in zip(c0, c1))
                break
    return column.resize((w, h))


def stroke(d, pts, width, fill):
    pts = [(x * K, y * K) for x, y in pts]
    d.line(pts, fill=fill, width=width * K, joint="curve")
    r = width * K / 2
    for x, y in pts:
        d.ellipse([x - r, y - r, x + r, y + r], fill=fill)


def slime():
    size = (S * K, S * K)
    cx, base = 512, 664
    pts = body_points(cx, base, 392, 428, 132)
    mask = Image.new("L", size, 0)
    ImageDraw.Draw(mask).polygon(pts, fill=255)

    # Body: mint at the top, deep green at the bottom.
    body = vertical_gradient(size, [(0.0, (196, 255, 208)), (0.23, (196, 255, 208)), (0.38, (126, 231, 135)), (0.54, (63, 185, 80)), (0.70, (35, 134, 54)), (0.80, (20, 96, 44)), (1.0, (20, 96, 44))]).convert("RGBA")
    body.putalpha(mask)

    def inside(layer):
        """Keeps only what falls inside the body."""
        layer.putalpha(ImageChops.multiply(layer.getchannel("A"), mask))
        return layer

    # A darker core, as if there were depth.
    core = Image.new("RGBA", size, (0, 0, 0, 0))
    ImageDraw.Draw(core).ellipse([(cx - 270) * K, (base - 250) * K, (cx + 270) * K, (base + 96) * K], fill=(14, 92, 44, 150))
    body = Image.alpha_composite(body, inside(core.filter(ImageFilter.GaussianBlur(46 * K))))

    # The red X it swallowed: solid at the top, dissolving towards the bottom.
    cross = Image.new("RGBA", size, (0, 0, 0, 0))
    cd = ImageDraw.Draw(cross)
    xc, yc, arm = cx + 44, base - 78, 92
    stroke(cd, [(xc - arm, yc - arm), (xc + arm, yc + arm)], 54, RED + (255,))
    stroke(cd, [(xc + arm, yc - arm), (xc - arm, yc + arm)], 54, RED + (255,))
    for bx, by, br in [(xc - 150, yc - 150, 15), (xc + 168, yc - 120, 10), (xc - 20, yc - 196, 12), (xc + 96, yc - 214, 7)]:
        cd.ellipse([(bx - br) * K, (by - br) * K, (bx + br) * K, (by + br) * K], fill=RED + (230,))
    fade = vertical_gradient(size, [(0.0, (255,) * 3), ((yc - 30) / S, (255,) * 3), ((yc + arm + 70) / S, (70,) * 3), (1.0, (70,) * 3)]).convert("L")
    cross = cross.filter(ImageFilter.GaussianBlur(5 * K))
    cross.putalpha(ImageChops.multiply(cross.getchannel("A"), fade))
    body = Image.alpha_composite(body, inside(cross))
    # A veil of green over it: it is inside, not on top.
    veil = Image.new("RGBA", size, (63, 185, 80, 0))
    veil.putalpha(mask.point(lambda v: 46 if v else 0))
    body = Image.alpha_composite(body, veil)

    # A soft sheen over the top of the dome.
    sheen = Image.new("RGBA", size, (0, 0, 0, 0))
    ImageDraw.Draw(sheen).ellipse([(cx - 300) * K, (base - 420) * K, (cx + 150) * K, (base - 210) * K], fill=(255, 255, 255, 70))
    body = Image.alpha_composite(body, inside(sheen.filter(ImageFilter.GaussianBlur(40 * K))))

    # Light along the rim, stronger at the top.
    rim = Image.new("RGBA", size, (0, 0, 0, 0))
    ImageDraw.Draw(rim).line(pts + pts[:2], fill=(225, 255, 232, 235), width=11 * K, joint="curve")
    rim_fade = vertical_gradient(size, [(0.0, (255,) * 3), (0.45, (255,) * 3), (0.80, (90,) * 3), (1.0, (90,) * 3)]).convert("L")
    rim.putalpha(ImageChops.multiply(rim.getchannel("A"), rim_fade))
    body = Image.alpha_composite(body, inside(rim.filter(ImageFilter.GaussianBlur(1.5 * K))))

    # The highlight is a check mark.
    gloss = Image.new("RGBA", size, (0, 0, 0, 0))
    gd = ImageDraw.Draw(gloss)
    stroke(gd, [(cx - 250, base - 268), (cx - 196, base - 214), (cx - 96, base - 340)], 46, (255, 255, 255, 250))
    gd.ellipse([(cx - 280) * K, (base - 178) * K, (cx - 242) * K, (base - 140) * K], fill=(255, 255, 255, 235))
    body = Image.alpha_composite(body, inside(gloss.filter(ImageFilter.GaussianBlur(1.2 * K))))
    return body


def logo():
    size = (S * K, S * K)
    art = slime()
    tile = Image.new("RGBA", size, BG + (255,))
    glow = Image.new("RGBA", size, (0, 0, 0, 0))
    ImageDraw.Draw(glow).ellipse([150 * K, 250 * K, 874 * K, 880 * K], fill=(46, 160, 67, 120))
    tile = Image.alpha_composite(tile, glow.filter(ImageFilter.GaussianBlur(90 * K)))
    shadow = Image.new("RGBA", size, (0, 0, 0, 0))
    ImageDraw.Draw(shadow).ellipse([190 * K, 752 * K, 834 * K, 838 * K], fill=(0, 0, 0, 170))
    tile = Image.alpha_composite(tile, shadow.filter(ImageFilter.GaussianBlur(20 * K)))
    tile = Image.alpha_composite(tile, art)

    mask = Image.new("L", size, 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, S * K - 1, S * K - 1], radius=224 * K, fill=255)
    out = Image.new("RGBA", size, (0, 0, 0, 0))
    out.paste(tile, (0, 0), mask)
    ImageDraw.Draw(out).rounded_rectangle([2 * K, 2 * K, (S - 2) * K, (S - 2) * K], radius=222 * K, outline=EDGE + (255,), width=4 * K)

    OUT.mkdir(parents=True, exist_ok=True)
    out.resize((S, S), Image.LANCZOS).save(OUT / "logo.png")
    out.resize((256, 256), Image.LANCZOS).save(OUT / "logo-256.png")
    art.resize((S, S), Image.LANCZOS).save(OUT / "slime.png")


if __name__ == "__main__":
    logo()
    print("wrote", OUT / "logo.png")
