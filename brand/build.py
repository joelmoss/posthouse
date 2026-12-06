#!/usr/bin/env python3
"""Build Posthouse's brand artwork: the Moonrise mark in Poppy.

Everything is drawn here, on a 1024 x 1024 canvas, and written beside this
file:

    AppIcon.icon/        the app icon, as an Icon Composer document (iOS and macOS)
    mark/                the mark on its own, and the flat square icon
    web/                 favicon.svg, favicon.ico, apple-touch-icon.png, icon-192/512.png
    menubar/             the Mac menu bar template image (black and transparent only)
    wordmark/            the word mark, outlined from Instrument Serif, alone and with the mark

Run it from anywhere: `python3 brand/build.py`. It needs rsvg-convert and
ImageMagick for the PNG and ICO files, and HarfBuzz's hb-view to outline the
word mark (`brew install librsvg imagemagick harfbuzz`).
With `--renders DIR` it also asks Icon Composer's ictool for every rendition
of the app icon, so you can see what iOS and macOS will draw.
"""
import argparse
import json
import math
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ICTOOL = Path("/Applications/Xcode.app/Contents/Applications/Icon Composer.app/Contents/Executables/ictool")

# ---------------------------------------------------------------- colours
POPPY_TOP = "#ff5e40"     # the sky at the top of the icon
POPPY_BOTTOM = "#e8392a"  # and at the bottom
CREAM = "#fff1da"         # the moon and its ripples
NIGHT_TOP = "#22110f"     # the dark icon's ground
NIGHT_BOTTOM = "#140908"
INK = "#c42a1f"           # poppy dark enough for text on cream

# ---------------------------------------------------------------- geometry
S = 1024 / 100  # everything below is drawn on a 100-unit grid
MOON_CX, MOON_CY, MOON_R = 50, 47, 19
HORIZON = 57
# (start x, end x, y, opacity): three ripples, each shorter and fainter
RIPPLES = [(20, 80, 63, 0.9), (31, 69, 71.5, 0.6), (41, 59, 80, 0.35)]
RIPPLE_WIDTH = 3.6
RIPPLE_AMP = 0.7


def f(v):
    return f"{v * S:.2f}".rstrip("0").rstrip(".")


def moon_path():
    """The moon above the horizon: one arc closed along the horizon."""
    dy = HORIZON - MOON_CY
    half = math.sqrt(MOON_R ** 2 - dy ** 2)
    x0, x1 = MOON_CX - half, MOON_CX + half
    return f"M{f(x0)},{f(HORIZON)} A{f(MOON_R)},{f(MOON_R)} 0 1 1 {f(x1)},{f(HORIZON)} Z"


def ripple_path(x0, x1, y):
    """One slow sine wave, a single period long."""
    pts = []
    steps = 48
    for i in range(steps + 1):
        x = x0 + (x1 - x0) * i / steps
        yy = y + RIPPLE_AMP * math.sin(2 * math.pi * (x - x0) / (x1 - x0))
        pts.append(f"{f(x)},{f(yy)}")
    return "M" + " L".join(pts)


def ripples_svg(color, opacity=True, width=RIPPLE_WIDTH):
    return "".join(
        f'<path d="{ripple_path(x0, x1, y)}" fill="none" stroke="{color}" '
        f'stroke-width="{f(width)}" stroke-linecap="round"'
        + (f' stroke-opacity="{o}"' if opacity else "") + "/>"
        for x0, x1, y, o in RIPPLES
    )


def svg(body, view="0 0 1024 1024", size=1024, extra=""):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{view}" '
            f'width="{size}" height="{size}"{extra}>{body}</svg>\n')


def gradient(gid, top, bottom):
    return (f'<linearGradient id="{gid}" x1="0" y1="0" x2="0" y2="1">'
            f'<stop offset="0" stop-color="{top}"/><stop offset="1" stop-color="{bottom}"/></linearGradient>')


def flat_icon(top=POPPY_TOP, bottom=POPPY_BOTTOM, radius=0, inset=0, scale=1.0):
    """The whole icon as one flat SVG: ground, moon, ripples."""
    t = f"translate({512 - 512 * scale:.2f} {512 - 512 * scale:.2f}) scale({scale})"
    return svg(
        f"<defs>{gradient('g', top, bottom)}</defs>"
        f'<rect x="{inset}" y="{inset}" width="{1024 - 2 * inset}" height="{1024 - 2 * inset}" rx="{radius}" fill="url(#g)"/>'
        f'<g transform="{t}"><path d="{moon_path()}" fill="{CREAM}"/>{ripples_svg(CREAM)}</g>'
    )


def rgb(hex_):
    h = hex_.lstrip("#")
    r, g, b = (int(h[i:i + 2], 16) / 255 for i in (0, 2, 4))
    return f"srgb:{r:.5f},{g:.5f},{b:.5f},1.00000"


def icon_document(out):
    """AppIcon.icon: an Icon Composer document with the moon and the ripples as layers."""
    if out.exists():
        shutil.rmtree(out)
    (out / "Assets").mkdir(parents=True)
    (out / "Assets" / "moon.svg").write_text(svg(f'<path d="{moon_path()}" fill="{CREAM}"/>'))
    (out / "Assets" / "ripples.svg").write_text(svg(ripples_svg(CREAM)))

    def gradient_fill(top, bottom):
        return {"linear-gradient": [rgb(top), rgb(bottom)],
                "orientation": {"start": {"x": 0.5, "y": 0}, "stop": {"x": 0.5, "y": 1}}}

    layer = lambda name: {"glass": False, "hidden": False, "image-name": f"{name}.svg", "name": name}
    doc = {
        "fill-specializations": [
            {"value": gradient_fill(POPPY_TOP, POPPY_BOTTOM)},
            {"appearance": "dark", "value": gradient_fill(NIGHT_TOP, NIGHT_BOTTOM)},
        ],
        "groups": [{
            # Ripples first: the first layer in a group draws on top.
            "layers": [layer("ripples"), layer("moon")],
            "shadow": {"kind": "none", "opacity": 0},
            "translucency": {"enabled": False, "value": 0},
        }],
        "supported-platforms": {"squares": "shared"},
    }
    (out / "icon.json").write_text(json.dumps(doc, indent=2) + "\n")


def ripple_strokes(color, width, ripples=RIPPLES, fade=True):
    """The ripples in one colour, fading going down as they do on the icon.
    The menu bar's template image keeps them solid: macOS draws it in one
    tone, and two faint lines would vanish at 18pt."""
    return "".join(f'<path d="{ripple_path(x0, x1, y)}" fill="none" stroke="{color}" '
                   f'stroke-width="{f(width)}" stroke-linecap="round"'
                   + (f' stroke-opacity="{o}"' if fade else "") + "/>"
                   for x0, x1, y, o in ripples)


def mark_svg(color="currentColor", width=RIPPLE_WIDTH + 0.6, ripples=RIPPLES, view=(16, 23, 68, 62), fade=True):
    """The mark alone in one colour, cropped to its own bounds."""
    view = " ".join(f(v) for v in view)
    body = f'<path d="{moon_path()}" fill="{color}"/>' + ripple_strokes(color, width, ripples, fade)
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{view}">{body}</svg>\n')


def favicon_svg():
    """The browser tab icon. Tabs draw it at 16 or 32px, where three fading
    ripples blur together, so it keeps two, solid and thicker, and the glyph
    a little larger."""
    two = [(20, 80, 64, 1), (30, 70, 74, 0.75)]
    body = (f'<path d="{moon_path()}" fill="{CREAM}"/>'
            + "".join(f'<path d="M{f(x0)},{f(y)} L{f(x1)},{f(y)}" stroke="{CREAM}" stroke-opacity="{o}" '
                      f'stroke-width="{f(6)}" stroke-linecap="round"/>' for x0, x1, y, o in two))
    t = "translate(-61.44 -61.44) scale(1.12)"
    return svg(f"<defs>{gradient('g', POPPY_TOP, POPPY_BOTTOM)}</defs>"
               f'<rect width="1024" height="1024" rx="225" fill="url(#g)"/><g transform="{t}">{body}</g>')


def favicon_large_svg():
    """The .ico's 32 and 48px frames: big enough for all three ripples."""
    return flat_icon(radius=225, scale=1.12)


# ---------------------------------------------------------------- word mark
FONT = HERE / "fonts" / "InstrumentSerif-Regular.ttf"
WORD = "posthouse"
TRACKING = 25  # font units added after each letter: calmer than the font's own spacing
# The mark's drawn extent on the 100-unit grid: moon top to the last ripple's edge.
MARK_BOX = (16, 26, 84, 83)


def word_outline(text=WORD, tracking=TRACKING):
    """The word as one outlined path in font units (1000 to the em), baseline at y=0.

    HarfBuzz shapes it, so the font's own kerning applies, and gives each glyph's
    outline; the glyphs are moved into place here and joined. Returns the path
    and its bounds (x0, y0, x1, y1).
    """
    out = subprocess.run(["hb-view", "--output-format=svg", "--margin=0", "--font-size=upem", str(FONT), text],
                         capture_output=True, text=True, check=True).stdout
    glyphs = dict(re.findall(r'<g id="(glyph-[\d-]+)">\s*<path d="([^"]*)"', out))
    placed = re.findall(r'<use xlink:href="#(glyph-[\d-]+)" x="([-\d.]+)" y="[-\d.]+"/>', out)
    # A change in hb-view's SVG would otherwise draw the word with letters
    # missing, without a word of warning.
    if not placed:
        raise SystemExit(f"hb-view placed no glyphs for {text!r}: has its SVG output changed?")
    missing = sorted({gid for gid, _ in placed if not glyphs.get(gid)})
    if missing:
        raise SystemExit(f"hb-view gave no outline for {', '.join(missing)} in {text!r}: has its SVG output changed?")
    xs, ys, parts = [], [], []
    for i, (gid, x) in enumerate(placed):
        dx = float(x) + i * tracking

        def move(m):
            nums = [float(n) for n in m.group(0).split()]
            pairs = [(nums[j] + dx, nums[j + 1]) for j in range(0, len(nums), 2)]
            xs.extend(p[0] for p in pairs)
            ys.extend(p[1] for p in pairs)
            return " ".join(f"{num(px)} {num(py)}" for px, py in pairs)

        # hb-view writes only absolute M, L, C and Z, so every number pair is a point.
        parts.append(re.sub(r"-?[\d.]+(?:\s+-?[\d.]+)+", move, glyphs.get(gid, "")))
    return " ".join(parts), (min(xs), min(ys), max(xs), max(ys))


def num(v):
    return f"{v:.1f}".rstrip("0").rstrip(".")


def mark_group(color, scale, tx, ty):
    """The mark, in one colour, scaled from the 100-unit grid and moved to (tx, ty)."""
    body = f'<path d="{moon_path()}" fill="{color}"/>' + ripple_strokes(color, RIPPLE_WIDTH + 0.6)
    return f'<g transform="translate({num(tx)} {num(ty)}) scale({scale / S:.5f})">{body}</g>'


def framed(body, x0, y0, x1, y1):
    w, h = x1 - x0, y1 - y0
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{num(x0)} {num(y0)} {num(w)} {num(h)}" '
            f'width="{num(w / 10)}" height="{num(h / 10)}">{body}</svg>\n')


def wordmark_svg(color="currentColor"):
    d, (x0, y0, x1, y1) = word_outline()
    return framed(f'<path d="{d}" fill="{color}"/>', x0, y0, x1, y1)


def lockup_svg(color="currentColor"):
    """Mark, then word. The mark is as tall as the word from ascender to descender,
    centred on it, so the word sits about level with the water."""
    d, (x0, y0, x1, y1) = word_outline()
    s = (y1 - y0) / (MARK_BOX[3] - MARK_BOX[1])  # font units per grid unit
    top = y0 - MARK_BOX[1] * s
    left = -MARK_BOX[2] * s - 0.22 * (y1 - y0) + x0  # mark's right edge, then a gap, then the word
    body = mark_group(color, s, left, top) + f'<path d="{d}" fill="{color}"/>'
    return framed(body, left + MARK_BOX[0] * s, y0, x1, y1)


def stacked_svg(color="currentColor"):
    """Mark above word, centred, for square spaces."""
    d, (x0, y0, x1, y1) = word_outline()
    s = 1.35 * (y1 - y0) / (MARK_BOX[3] - MARK_BOX[1])
    mark_h = (MARK_BOX[3] - MARK_BOX[1]) * s
    gap = 0.3 * (y1 - y0)
    top = y0 - gap - mark_h
    left = (x0 + x1) / 2 - 50 * s
    body = mark_group(color, s, left, top - MARK_BOX[1] * s) + f'<path d="{d}" fill="{color}"/>'
    return framed(body, min(x0, left + MARK_BOX[0] * s), top, max(x1, left + MARK_BOX[2] * s), y1)


def run(*cmd):
    subprocess.run(cmd, check=True)


def png(svg_path, out, size):
    run("rsvg-convert", "-w", str(size), "-h", str(size), str(svg_path), "-o", str(out))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--renders", type=Path, help="also export every app icon rendition with ictool into this folder")
    args = ap.parse_args()

    icon_document(HERE / "AppIcon.icon")

    mark = HERE / "mark"
    mark.mkdir(exist_ok=True)
    (mark / "moonrise.svg").write_text(mark_svg())
    (mark / "moonrise-poppy.svg").write_text(mark_svg(color=INK))
    (mark / "moonrise-cream.svg").write_text(mark_svg(color=CREAM))
    (mark / "icon-square.svg").write_text(flat_icon())
    (mark / "icon-dark-square.svg").write_text(flat_icon(NIGHT_TOP, NIGHT_BOTTOM))

    web = HERE / "web"
    web.mkdir(exist_ok=True)
    (web / "favicon.svg").write_text(favicon_svg())
    # Scratch files go outside brand/, so a failed build leaves none behind.
    with tempfile.TemporaryDirectory() as scratch:
        tmp = Path(scratch)
        (tmp / "large.svg").write_text(favicon_large_svg())
        png(web / "favicon.svg", tmp / "16.png", 16)
        for size in (32, 48):
            png(tmp / "large.svg", tmp / f"{size}.png", size)
        run("magick", *(str(tmp / f"{s}.png") for s in (16, 32, 48)), str(web / "favicon.ico"))
        # Touch icons are full squares: iOS and Android round the corners themselves.
        (tmp / "square.svg").write_text(flat_icon())
        png(tmp / "square.svg", web / "apple-touch-icon.png", 180)
        png(tmp / "square.svg", web / "icon-192.png", 192)
        png(tmp / "square.svg", web / "icon-512.png", 512)

    bar = HERE / "menubar"
    bar.mkdir(exist_ok=True)
    (bar / "MenuBarIcon.svg").write_text(mark_svg(color="#000000", width=RIPPLE_WIDTH + 1.4, ripples=RIPPLES[:2], view=(18, 24, 64, 54), fade=False))
    png(bar / "MenuBarIcon.svg", bar / "MenuBarIcon.png", 18)
    png(bar / "MenuBarIcon.svg", bar / "MenuBarIcon@2x.png", 36)

    words = HERE / "wordmark"
    words.mkdir(exist_ok=True)
    for name, draw in (("posthouse", wordmark_svg), ("lockup", lockup_svg), ("lockup-stacked", stacked_svg)):
        (words / f"{name}.svg").write_text(draw())
        (words / f"{name}-ink.svg").write_text(draw(INK))
        (words / f"{name}-cream.svg").write_text(draw(CREAM))


    if args.renders:
        args.renders.mkdir(parents=True, exist_ok=True)
        for platform in ("iOS", "macOS"):
            for rendition in ("Default", "Dark", "TintedLight", "TintedDark", "ClearLight", "ClearDark"):
                run(str(ICTOOL), str(HERE / "AppIcon.icon"), "--export-image",
                    "--output-file", str(args.renders / f"{platform}-{rendition}.png"),
                    "--platform", platform, "--rendition", rendition,
                    "--width", "512", "--height", "512", "--scale", "1")


if __name__ == "__main__":
    main()
