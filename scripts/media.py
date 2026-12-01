"""Renders the demo GIF and the share images from a transcript of a real greenci session.

    python scripts/media.py [gif|cards]      (needs Pillow; Windows fonts by default, set GC_FONT_* elsewhere)

Writes docs/assets/demo.gif, card-hero.png (1600x1000, for posts), social.png (1280x640) and banner.png (1920x384).
"""

import os
import re
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter, ImageFont

OUT = Path(__file__).resolve().parent.parent / "docs" / "assets"
MONO = os.environ.get("GC_FONT_MONO", "C:/Windows/Fonts/consola.ttf")
MONO_BOLD = os.environ.get("GC_FONT_MONO_BOLD", "C:/Windows/Fonts/consolab.ttf")
SANS = os.environ.get("GC_FONT_SANS", "C:/Windows/Fonts/segoeuib.ttf")
SANS_REG = os.environ.get("GC_FONT_SANS_REGULAR", "C:/Windows/Fonts/segoeui.ttf")

BG, CHROME, EDGE = (13, 17, 23), (22, 27, 34), (48, 54, 61)
COLORS = {
    "": (201, 209, 217), "g": (63, 185, 80), "r": (248, 81, 73), "d": (125, 133, 144),
    "b": (240, 246, 252), "c": (88, 166, 255),
}
TEXT, MUTED, GREEN, LINK = COLORS["b"], COLORS["d"], COLORS["g"], COLORS["c"]

# A real session on greenci's own repository, shortened. [x]...[/] sets a colour.
RUN = [
    "[b]greenci[/] CI (.github/workflows/ci.yml)  on push  run 891ttg8",
    "",
    "[b]test (windows-latest)[/]  [d](host)[/]",
    "  [g]ok  [/]  Run actions/checkout@v6[d]  1.2s[/]",
    "  [g]ok  [/]  Run dtolnay/rust-toolchain@stable[d]  2.9s[/]",
    "  [g]ok  [/]  Run Swatinem/rust-cache@v2[d]  2.0s[/]",
    "  [g]ok  [/]  Format[d]  1.2s[/]",
    "  [r]FAIL[/]  Lint[d]  13.1s  exit 1[/]",
    "  [d]skip  Test[/]",
    "[r]FAIL[/]  test (windows-latest)[d]  20.3s[/]",
    "",
    "[r]failed:[/] test (windows-latest) > Lint  (ci.yml:27, exit 1)",
    "  [d]|[/] error: this 'if' statement can be collapsed",
    "  [d]|[/]   --> src/backend/host.rs:47:9",
]
RERUN = [
    "[b]greenci[/] CI (.github/workflows/ci.yml)  on push  run 891ttg8  attempt 2",
    "",
    "[b]test (windows-latest)[/]  [d](host)[/]",
    "  [g]ok  [/]  Lint[d]  3.1s[/]",
    "  [g]ok  [/]  Test[d]  16.9s[/]",
    "  [g]ok  [/]  Post Run Swatinem/rust-cache@v2[d]  151ms[/]",
    "[g]PASS[/]  test (windows-latest)[d]  20.9s[/]",
]
TAG = re.compile(r"(\[[a-z]\]|\[/\])")


def spans(markup):
    out, color = [], ""
    for part in TAG.split(markup):
        if part == "[/]":
            color = ""
        elif TAG.fullmatch(part):
            color = part[1:-1]
        elif part:
            out.append((color, part))
    return out


class Terminal:
    def __init__(self, width, height, size=17, scale=1, title="greenci"):
        self.w, self.h, self.k = width * scale, height * scale, scale
        self.font = ImageFont.truetype(MONO, size * scale)
        self.bold = ImageFont.truetype(MONO_BOLD, size * scale)
        self.cell = self.font.getlength("M")
        self.line = round(size * 1.45) * scale
        self.pad, self.bar, self.title = 22 * scale, 34 * scale, title

    def render(self, lines, cursor=False):
        img = Image.new("RGB", (self.w, self.h), BG)
        d = ImageDraw.Draw(img)
        k = self.k
        d.rectangle([0, 0, self.w, self.bar], fill=CHROME)
        for i, c in enumerate([(255, 95, 86), (255, 189, 46), (39, 201, 63)]):
            d.ellipse([(16 + i * 22) * k, 11 * k, (28 + i * 22) * k, 23 * k], fill=c)
        d.text((self.w / 2, self.bar / 2), self.title, font=self.font, fill=COLORS["d"], anchor="mm")
        rows = (self.h - self.bar - self.pad) // self.line
        y = self.bar + self.pad - 4 * k
        x = self.pad
        for line in lines[-rows:]:
            x = self.pad
            for color, text in spans(line):
                d.text((x, y), text, font=self.bold if color == "b" else self.font, fill=COLORS[color])
                x += self.cell * len(text)
            y += self.line
        if cursor:
            d.rectangle([x + 2 * k, y - self.line + 3 * k, x + self.cell, y - 5 * k], fill=COLORS[""])
        return img


def demo_gif():
    term = Terminal(900, 700)
    frames, delays, shown = [], [], []

    def frame(ms, cursor=False):
        frames.append(term.render(shown, cursor).quantize(colors=48, method=Image.Quantize.MEDIANCUT))
        delays.append(ms)

    def type_command(command, comment=""):
        shown.append("[g]$[/] ")
        frame(500, cursor=True)
        for ch in command:
            shown[-1] += ch
            frame(45, cursor=True)
        if comment:
            shown[-1] += f"[d]{comment}[/]"
        frame(450)

    def output(lines, slow=()):
        for line in lines:
            shown.append(line)
            plain = TAG.sub("", line)
            frame(next((ms for key, ms in slow if key in plain), 110))

    type_command("greenci run")
    output(RUN, slow=(("Lint", 900), ("rust-cache", 350), ("rust-toolchain", 350), ("failed:", 500)))
    frame(2600)
    shown.append("")
    type_command("greenci rerun", "   # after fixing the code")
    output(RERUN, slow=(("Lint", 500), ("Test", 900), ("PASS", 300)))
    frame(4200)
    frames[0].save(
        OUT / "demo.gif", save_all=True, append_images=frames[1:], duration=delays, loop=0, optimize=True, disposal=1
    )


def terminal_shot(scale=2):
    term = Terminal(760, 436, size=15, scale=scale)
    lines = ["[g]$[/] greenci run", *RUN[2:10], "", "[g]$[/] greenci rerun[d]   # after fixing the code[/]", *RERUN[2:]]
    return term.render(lines)


def rounded(img, radius):
    mask = Image.new("L", img.size, 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, img.width - 1, img.height - 1], radius=radius, fill=255)
    out = Image.new("RGBA", img.size, (0, 0, 0, 0))
    out.paste(img, (0, 0), mask)
    return out


def card(width, height, name, compact=False):
    k = 2
    img = Image.new("RGBA", (width * k, height * k), BG + (255,))
    glow = Image.new("RGBA", img.size, (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow)
    gd.ellipse([-200 * k, -260 * k, 700 * k, 520 * k], fill=(35, 134, 54, 90))
    gd.ellipse([(width - 520) * k, (height - 380) * k, (width + 200) * k, (height + 260) * k], fill=(31, 111, 235, 55))
    img = Image.alpha_composite(img, glow.filter(ImageFilter.GaussianBlur(110 * k)))
    d = ImageDraw.Draw(img)

    def f(path, size):
        return ImageFont.truetype(path, size * k)

    left = 64 if compact else 84
    top = 64 if compact else 96
    logo_size = 104 if compact else 132
    logo = Image.open(OUT / "logo.png").convert("RGBA").resize((logo_size * k, logo_size * k), Image.LANCZOS)
    img.alpha_composite(logo, (left * k, top * k))
    d.text(((left + logo_size + 30) * k, (top + logo_size / 2) * k), "greenci", font=f(SANS, 68 if compact else 86), fill=TEXT, anchor="lm")

    y = top + logo_size + (40 if compact else 64)
    headline = f(SANS, 34 if compact else 44)
    for text, color in [("Run GitHub Actions on your machine.", TEXT), ("Re-run from the step that broke.", GREEN)]:
        d.text((left * k, y * k), text, font=headline, fill=color)
        y += 48 if compact else 62
    y += 14 if compact else 24
    body = f(SANS_REG, 19 if compact else 25)
    for text in [
        "No more pushing “fix ci” and waiting ten minutes.",
        "Fix the code, greenci rerun: same workspace, incremental build.",
        "JSON output and an MCP server, so coding agents can do it too.",
    ]:
        d.text((left * k, y * k), text, font=body, fill=MUTED)
        y += 34 if compact else 42

    foot = f(SANS_REG, 20 if compact else 24)
    fy = (height - (60 if compact else 86)) * k
    d.text((left * k, fy), "github.com/EL4CTEO/greenci", font=foot, fill=LINK)
    d.text((left * k + d.textlength("github.com/EL4CTEO/greenci", font=foot), fy), "   ·   cargo install greenci   ·   Rust   ·   MIT", font=foot, fill=MUTED)

    shot = terminal_shot(scale=k)
    scale = 0.60 if compact else 0.80
    shot = rounded(shot.resize((round(shot.width * scale), round(shot.height * scale)), Image.LANCZOS), 18 * k)
    sx = width * k - shot.width - (44 if compact else 64) * k
    sy = (height * k - shot.height) // 2 - (0 if compact else 10 * k)
    shadow = Image.new("RGBA", img.size, (0, 0, 0, 0))
    ImageDraw.Draw(shadow).rounded_rectangle([sx, sy + 18 * k, sx + shot.width, sy + shot.height + 18 * k], radius=18 * k, fill=(0, 0, 0, 150))
    img = Image.alpha_composite(img, shadow.filter(ImageFilter.GaussianBlur(26 * k)))
    img.alpha_composite(shot, (sx, sy))
    ImageDraw.Draw(img).rounded_rectangle([sx, sy, sx + shot.width - 1, sy + shot.height - 1], radius=18 * k, outline=EDGE + (255,), width=2 * k)
    img.convert("RGB").resize((width, height), Image.LANCZOS).save(OUT / name)


def banner():
    """1920x384, the shape of a Reddit profile or community banner."""
    k, width, height = 2, 1920, 384
    img = Image.new("RGBA", (width * k, height * k), BG + (255,))
    glow = Image.new("RGBA", img.size, (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow)
    gd.ellipse([-100 * k, -200 * k, 760 * k, 560 * k], fill=(35, 134, 54, 110))
    gd.ellipse([1300 * k, -160 * k, 2100 * k, 520 * k], fill=(31, 111, 235, 60))
    img = Image.alpha_composite(img, glow.filter(ImageFilter.GaussianBlur(120 * k)))
    slime = Image.open(OUT / "slime.png").convert("RGBA")
    for size, x, y in [(330, 70, 62), (120, 1700, 60)]:
        img.alpha_composite(slime.resize((size * k, size * k), Image.LANCZOS), (x * k, y * k))
    d = ImageDraw.Draw(img)
    d.text((width * k / 2, 122 * k), "greenci", font=ImageFont.truetype(SANS, 112 * k), fill=TEXT, anchor="mm")
    d.text((width * k / 2, 222 * k), "Run GitHub Actions on your machine. Re-run from the step that broke.", font=ImageFont.truetype(SANS_REG, 34 * k), fill=MUTED, anchor="mm")
    mono = ImageFont.truetype(MONO, 25 * k)
    chips = ["greenci run", "greenci rerun", "greenci exec", "greenci mcp"]
    widths = [d.textlength(c, font=mono) + 52 * k for c in chips]
    gap = 18 * k
    x = (width * k - sum(widths) - gap * (len(chips) - 1)) / 2
    for chip, w in zip(chips, widths):
        d.rounded_rectangle([x, 276 * k, x + w, 326 * k], radius=25 * k, fill=(22, 27, 34), outline=EDGE, width=2 * k)
        d.text((x + w / 2, 301 * k), chip, font=mono, fill=GREEN, anchor="mm")
        x += w + gap
    img.convert("RGB").resize((width, height), Image.LANCZOS).save(OUT / "banner.png")


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    what = sys.argv[1] if len(sys.argv) > 1 else "all"
    if what in ("gif", "all"):
        demo_gif()
    if what in ("cards", "all"):
        card(1600, 1000, "card-hero.png")
        card(1280, 640, "social.png", compact=True)
        banner()
    print("wrote", what, "in", OUT)
