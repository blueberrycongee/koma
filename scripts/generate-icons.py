#!/usr/bin/env python3
"""Generate Koma's app icon, menu-bar template and README banner.

The mark is a precise optical viewfinder: four luminous corner brackets around
one captured frame, with a small warm focus point.  The app icon is a macOS
Big Sur / Sequoia squircle with a deep graphite-midnight gradient; the menu-bar
icon is the same mark reduced to an 18 pt monochrome template; the banner pairs
it with the measured headline.

Usage:
    python3 scripts/generate-icons.py            # write assets/*
    python3 scripts/generate-icons.py --check    # verify checked-in assets
    python3 scripts/generate-icons.py --preview  # also write build/icon-preview.png

Requires Pillow (``python3 -m pip install --user Pillow``) and macOS's
``iconutil`` for the .icns container.  The generated assets are committed, so
building Koma never needs Python or Pillow.
"""

from __future__ import annotations

import argparse
import math
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

try:
    from PIL import Image, ImageDraw, ImageFilter, ImageFont
except ImportError:  # pragma: no cover - gives a useful message on a clean Mac
    sys.exit(
        "generate-icons.py needs Pillow: python3 -m pip install --user Pillow"
    )

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
BUILD = ROOT / "build"

# ---------------------------------------------------------------------------
# Palette: midnight graphite, ice white, one warm focus point.
# ---------------------------------------------------------------------------
TOP = (34, 50, 78)  # #22324E midnight blue
MID = (14, 22, 37)  # #0E1625 deep graphite blue
BOTTOM = (5, 8, 14)  # #05080E near black
ICE = (244, 248, 253)
COOL = (137, 178, 232)
AMBER = (255, 190, 105)
GLOW = (86, 140, 214)


def lerp(a: tuple[int, int, int], b: tuple[int, int, int], t: float) -> tuple[int, int, int]:
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def gradient_stops(t: float) -> tuple[int, int, int]:
    if t < 0.5:
        return lerp(TOP, MID, t * 2)
    return lerp(MID, BOTTOM, (t - 0.5) * 2)


def diagonal_gradient(size: int) -> Image.Image:
    """A top-left -> bottom-right gradient, drawn as anti-diagonal lines."""
    image = Image.new("RGBA", (size, size), BOTTOM + (255,))
    draw = ImageDraw.Draw(image)
    span = size * 2
    for step in range(span):
        t = step / (span - 1)
        draw.line([(step, 0), (0, step)], fill=gradient_stops(t) + (255,), width=1)
    return image


def radial(size: int | tuple[int, int], center: tuple[float, float], radius: float,
           color: tuple[int, int, int], peak: int, power: float = 1.9,
           invert: bool = False) -> Image.Image:
    """An additive-looking radial wash, clipped to the canvas."""
    width, height = (size, size) if isinstance(size, int) else size
    diameter = max(2, round(radius * 2))
    gradient = Image.radial_gradient("L").resize((diameter, diameter), Image.Resampling.LANCZOS)
    if invert:
        gradient = gradient.point(lambda value: 255 - value)

    def alpha(value: int) -> int:
        return max(0, min(255, round((value / 255.0) ** power * peak)))

    solid = Image.new("RGBA", (diameter, diameter), color + (0,))
    solid.putalpha(gradient.point(alpha))
    layer = Image.new("RGBA", (width, height), (0, 0, 0, 0))
    layer.paste(solid, (round(center[0] - radius), round(center[1] - radius)), solid)
    return layer


def superellipse_points(cx: float, cy: float, half: float, exponent: float,
                        steps: int = 4096) -> list[tuple[float, float]]:
    """A macOS-style squircle: |x|^n + |y|^n = 1."""
    points = []
    for index in range(steps):
        angle = 2.0 * math.pi * index / steps
        cosine, sine = math.cos(angle), math.sin(angle)
        x = math.copysign(abs(cosine) ** (2.0 / exponent), cosine)
        y = math.copysign(abs(sine) ** (2.0 / exponent), sine)
        points.append((cx + x * half, cy + y * half))
    return points


def squircle_mask(size: int, box: tuple[float, float, float, float],
                  exponent: float = 4.6, box_scale: int = 2) -> Image.Image:
    """Draw the squircle at a higher resolution, then downsample for smooth edges."""
    large = Image.new("L", (size * box_scale, size * box_scale), 0)
    draw = ImageDraw.Draw(large)
    left, top, right, bottom = (value * box_scale for value in box)
    draw.polygon(
        superellipse_points(
            (left + right) / 2,
            (top + bottom) / 2,
            (right - left) / 2,
            exponent,
        ),
        fill=255,
    )
    return large.resize((size, size), Image.Resampling.LANCZOS)


def rounded_capsule(draw: ImageDraw.ImageDraw, start: tuple[float, float],
                    end: tuple[float, float], width: float, fill) -> None:
    """A line with round caps (Pillow joins and caps are square by default)."""
    draw.line([start, end], fill=fill, width=round(width))
    radius = width / 2
    for x, y in (start, end):
        draw.ellipse((x - radius, y - radius, x + radius, y + radius), fill=fill)


def draw_bracket(draw: ImageDraw.ImageDraw, corner: tuple[float, float],
                 horizontal: int, vertical: int, arm: float, width: float, fill) -> None:
    x, y = corner
    rounded_capsule(draw, (x, y), (x + horizontal * arm, y), width, fill)
    rounded_capsule(draw, (x, y), (x, y + vertical * arm), width, fill)


def draw_app_icon(master: int = 1024) -> Image.Image:
    """Render the 1024 pt app icon at 2x, then downsample."""
    scale = 2
    size = master * scale
    k = size / 1024.0

    def s(value: float) -> float:
        return value * k

    canvas = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    body = (s(100), s(100), s(924), s(924))
    mask = squircle_mask(size, body, exponent=5.0, box_scale=2)

    # --- soft drop shadow under the squircle -------------------------------
    shadow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    shadow.paste((0, 0, 0, 92), (0, round(s(12))), mask)
    shadow = shadow.filter(ImageFilter.GaussianBlur(s(20)))
    canvas = Image.alpha_composite(canvas, shadow)

    # --- body: gradient, light, vignette, inner rim -----------------------
    face = diagonal_gradient(size)
    face = Image.alpha_composite(face, radial(
        size, (s(330), s(275)), s(620), GLOW, 118, power=2.0))
    face = Image.alpha_composite(face, radial(
        size, (s(790), s(820)), s(520), (44, 96, 124), 58, power=2.2))
    face = Image.alpha_composite(face, radial(
        size, (s(512), s(512)), s(700), (0, 0, 0), 150, power=1.5, invert=True))

    # A restrained diagonal sheen across the upper-left shoulder.
    sheen = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(sheen).polygon(
        [(0, 0), (s(700), 0), (0, s(700))], fill=(255, 255, 255, 12))
    sheen = sheen.filter(ImageFilter.GaussianBlur(s(90)))
    face = Image.alpha_composite(face, sheen)

    body_layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    body_layer.paste(face, (0, 0), mask)

    # Inner hairline: a cool rim that catches the light at the top-left.
    rim = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    rim_draw = ImageDraw.Draw(rim)
    inset = s(3)
    rim_draw.polygon(
        superellipse_points(
            (body[0] + body[2]) / 2,
            (body[1] + body[3]) / 2,
            (body[2] - body[0]) / 2 - inset,
            5.0,
        ),
        outline=(214, 230, 250, 42),
        width=round(s(2.2)),
    )
    body_layer = Image.alpha_composite(body_layer, rim)
    canvas = Image.alpha_composite(canvas, body_layer)

    # --- the mark, clipped to the squircle --------------------------------
    mark = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(mark)
    cx = cy = s(512)

    # One softly lit captured frame behind the brackets.
    frame = (s(315), s(389), s(709), s(635))
    frame_layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    frame_draw = ImageDraw.Draw(frame_layer)
    frame_draw.rounded_rectangle(frame, radius=s(22), fill=(205, 225, 250, 16))
    frame_draw.rounded_rectangle(
        frame, radius=s(22), outline=(202, 222, 248, 62), width=round(s(2.4)))
    # Top edge catches more light than the bottom: the icon has one light source.
    frame_draw.line(
        [(frame[0] + s(28), frame[1] + s(1.2)),
         (frame[2] - s(28), frame[1] + s(1.2))],
        fill=(236, 245, 255, 82), width=round(s(2.4)))
    mark = Image.alpha_composite(mark, frame_layer)

    # Four viewfinder brackets.
    bracket_inset = s(294)
    arm = s(104)
    stroke = s(19)
    corners = [
        (bracket_inset, bracket_inset, 1, 1),
        (size - bracket_inset, bracket_inset, -1, 1),
        (bracket_inset, size - bracket_inset, 1, -1),
        (size - bracket_inset, size - bracket_inset, -1, -1),
    ]

    # A blurred cool glow under the brackets, then a dark contact shadow.
    glow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    glow_draw = ImageDraw.Draw(glow)
    for x, y, hx, vy in corners:
        draw_bracket(glow_draw, (x, y), hx, vy, arm, stroke * 1.35,
                     (127, 184, 255, 115))
    glow = glow.filter(ImageFilter.GaussianBlur(s(16)))
    mark = Image.alpha_composite(mark, glow)

    contact = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    contact_draw = ImageDraw.Draw(contact)
    for x, y, hx, vy in corners:
        draw_bracket(contact_draw, (x, y + s(5)), hx, vy, arm, stroke,
                     (0, 0, 0, 150))
    contact = contact.filter(ImageFilter.GaussianBlur(s(5)))
    mark = Image.alpha_composite(mark, contact)

    crisp = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    crisp_draw = ImageDraw.Draw(crisp)
    for x, y, hx, vy in corners:
        draw_bracket(crisp_draw, (x, y), hx, vy, arm, stroke, ICE + (255,))
    mark = Image.alpha_composite(mark, crisp)

    # Warm focus point: the single "one frame" accent.
    focus = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    focus_draw = ImageDraw.Draw(focus)
    focus_draw.ellipse(
        (cx - s(9), cy - s(9), cx + s(9), cy + s(9)),
        fill=AMBER + (255,))
    focus = focus.filter(ImageFilter.GaussianBlur(s(1.2)))
    halo = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(halo).ellipse(
        (cx - s(42), cy - s(42), cx + s(42), cy + s(42)),
        fill=AMBER + (90,))
    halo = halo.filter(ImageFilter.GaussianBlur(s(22)))
    mark = Image.alpha_composite(mark, halo)
    mark = Image.alpha_composite(mark, focus)

    # A hairline ring around the focus point keeps it precise at large sizes.
    ring = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(ring).ellipse(
        (cx - s(21), cy - s(21), cx + s(21), cy + s(21)),
        outline=(255, 214, 160, 105), width=round(s(2.2)))
    mark = Image.alpha_composite(mark, ring)

    # Clip the entire mark to the icon body, then add the body to the canvas.
    clipped = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    clipped.paste(mark, (0, 0), mask)
    canvas = Image.alpha_composite(canvas, clipped)

    return canvas.resize((master, master), Image.Resampling.LANCZOS)


def draw_banner(icon: Image.Image, width: int = 1280, height: int = 500) -> Image.Image:
    """A GitHub hero image: the mark, the wordmark and the measured headline."""
    banner = diagonal_gradient(max(width, height)).resize((width, height), Image.Resampling.BICUBIC)
    banner = Image.alpha_composite(banner, radial(
        (width, height), (245, 55), 620, GLOW, 105, power=2.0))
    banner = Image.alpha_composite(banner, radial(
        (width, height), (880, 340), 330, AMBER, 18, power=2.2))
    banner = Image.alpha_composite(banner, radial(
        (width, height), (width / 2, height / 2), 760, (0, 0, 0), 135,
        power=1.4, invert=True))

    def font(path: str, size: int, variation: str | None = None):
        try:
            loaded = ImageFont.truetype(path, size)
            if variation:
                loaded.set_variation_by_name(variation.encode())
            return loaded
        except Exception:
            return ImageFont.truetype("/System/Library/Fonts/HelveticaNeue.ttc", size)

    bold = font("/System/Library/Fonts/SFNS.ttf", 150, "Bold")
    medium = font("/System/Library/Fonts/SFNS.ttf", 20, "Medium")
    regular = font("/System/Library/Fonts/SFNS.ttf", 20, "Regular")
    value = font("/System/Library/Fonts/SFNS.ttf", 42, "Semibold")
    label = font("/System/Library/Fonts/SFNS.ttf", 16, "Medium")

    draw = ImageDraw.Draw(banner)
    app = icon.resize((320, 320), Image.Resampling.LANCZOS)
    banner.alpha_composite(app, (78, 80))

    x = 466
    draw.text((x, 92), "koma", font=bold, fill=(244, 248, 253, 255))

    tracked = "ONE FRAME. NOTHING LEFT BEHIND."
    cursor = x + 2
    for character in tracked:
        draw.text((cursor, 272), character, font=medium, fill=(143, 165, 196, 255))
        cursor += draw.textlength(character, font=medium) + 4.2

    draw.line([(x, 330), (width - 84, 330)], fill=(214, 230, 250, 36), width=1)

    stats = [
        ("11.3 MiB", "IDLE FOOTPRINT"),
        ("≈170 ms", "TO A LIVE OVERLAY"),
        ("0 B", "RESIDUE AFTER HELPERS"),
    ]
    for index, (headline, caption) in enumerate(stats):
        stat_x = x + index * 250
        draw.text((stat_x, 356), headline, font=value, fill=(244, 248, 253, 255))
        draw.text((stat_x + 1, 412), caption, font=label, fill=(124, 146, 177, 255))

    draw.text((x + 2, height - 38), "NATIVE macOS  ·  RUST + APPKIT  ·  NO WEBVIEW",
              font=regular, fill=(104, 124, 153, 255))
    return banner


def draw_small_icon(points: int) -> Image.Image:
    """A simplified mark for 16/32 px: bigger brackets, no inner frame.

    Downscaling the 1024 px artwork leaves a 0.3 px bracket at 16 px. At these
    sizes the optical viewfinder is redrawn with proportions that survive the
    raster: a larger frame, a 1.2 px stroke and one warm focus point.
    """
    supersample = 16
    size = points * supersample
    k = size / 16.0
    canvas = Image.new("RGBA", (size, size), (0, 0, 0, 0))

    body = (1.55 * k, 1.55 * k, 14.45 * k, 14.45 * k)
    mask = squircle_mask(size, body, exponent=5.0, box_scale=2)

    face = diagonal_gradient(size)
    face = Image.alpha_composite(face, radial(
        size, (4.8 * k, 4.0 * k), 10.5 * k, GLOW, 105, power=2.0))
    face = Image.alpha_composite(face, radial(
        size, (size / 2, size / 2), 11.5 * k, (0, 0, 0), 110,
        power=1.4, invert=True))
    body_layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    body_layer.paste(face, (0, 0), mask)
    rim = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(rim).polygon(
        superellipse_points(
            (body[0] + body[2]) / 2,
            (body[1] + body[3]) / 2,
            (body[2] - body[0]) / 2 - 0.16 * k,
            5.0,
        ),
        outline=(214, 230, 250, 46),
        width=max(1, round(0.22 * k)),
    )
    body_layer = Image.alpha_composite(body_layer, rim)
    canvas = Image.alpha_composite(canvas, body_layer)

    mark = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(mark)
    arm = 2.55 * k
    stroke = 1.2 * k
    for x, y, hx, vy in (
        (3.75 * k, 3.75 * k, 1, 1),
        (12.25 * k, 3.75 * k, -1, 1),
        (3.75 * k, 12.25 * k, 1, -1),
        (12.25 * k, 12.25 * k, -1, -1),
    ):
        draw_bracket(draw, (x, y), hx, vy, arm, stroke, ICE + (255,))

    center = size / 2
    draw.ellipse(
        (center - 0.55 * k, center - 0.55 * k,
         center + 0.55 * k, center + 0.55 * k),
        fill=AMBER + (255,),
    )

    clipped = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    clipped.paste(mark, (0, 0), mask)
    canvas = Image.alpha_composite(canvas, clipped)
    return canvas.resize((points, points), Image.Resampling.LANCZOS)


def draw_menubar_icon(points: int) -> Image.Image:
    """The same viewfinder at 18 pt, drawn supersampled for crisp edges."""
    supersample = 32
    size = points * supersample
    k = size / 18.0
    image = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)

    inset = 2.7 * k
    arm = 4.15 * k
    stroke = 1.35 * k
    corners = [
        (inset, inset, 1, 1),
        (size - inset, inset, -1, 1),
        (inset, size - inset, 1, -1),
        (size - inset, size - inset, -1, -1),
    ]
    for x, y, hx, vy in corners:
        draw_bracket(draw, (x, y), hx, vy, arm, stroke, (0, 0, 0, 255))

    center = size / 2
    draw.ellipse(
        (center - 1.0 * k, center - 1.0 * k, center + 1.0 * k, center + 1.0 * k),
        fill=(0, 0, 0, 255))

    return image.resize((points, points), Image.Resampling.LANCZOS)


def icns_name(size: int, scale: int) -> str:
    return f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png"


def write_png(image: Image.Image, path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    image.save(path, "PNG", optimize=True)


def build_icns(icon: Image.Image, destination: Path) -> None:
    iconutil = shutil.which("iconutil")
    if not iconutil:
        sys.exit("iconutil not found: run this on macOS with Xcode command line tools")

    iconset = BUILD / "Koma.iconset"
    if iconset.exists():
        shutil.rmtree(iconset)
    iconset.mkdir(parents=True)

    for base in (16, 32, 128, 256, 512):
        for scale in (1, 2):
            pixels = base * scale
            if pixels <= 32:
                resized = draw_small_icon(pixels)
            else:
                resized = icon.resize((pixels, pixels), Image.Resampling.LANCZOS)
            write_png(resized, iconset / icns_name(base, scale))

    destination.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run([iconutil, "-c", "icns", str(iconset), "-o", str(destination)],
                   check=True)
    print(f"  wrote {destination.relative_to(ROOT)} "
          f"({destination.stat().st_size / 1024:.0f} KiB)")


def verify(skip_icns: bool = False) -> None:
    from PIL import Image as PILImage

    expected = {
        ASSETS / "icon.png": (1024, 1024),
        ASSETS / "banner.png": (1280, 500),
        ASSETS / "menubar-template.png": (18, 18),
        ASSETS / "menubar-template@2x.png": (36, 36),
    }
    for path, dimensions in expected.items():
        if not path.exists():
            sys.exit(f"missing {path.relative_to(ROOT)}")
        with PILImage.open(path) as image:
            if image.size != dimensions:
                sys.exit(f"{path.name}: {image.size}, expected {dimensions}")
            if path.name != "banner.png" and image.mode != "RGBA":
                sys.exit(f"{path.name}: expected RGBA, got {image.mode}")

    # Big Sur icons keep their corners transparent; the squircle is the mark.
    with PILImage.open(ASSETS / "icon.png") as icon:
        if icon.getpixel((0, 0))[3] != 0 or icon.getpixel((1023, 1023))[3] != 0:
            sys.exit("icon.png: the canvas corners must be transparent")
        if icon.getpixel((512, 512))[3] != 255:
            sys.exit("icon.png: the icon body must be opaque at its centre")
        if any(icon.getpixel((x, 0))[3] for x in range(0, 1024, 16)):
            sys.exit("icon.png: the body touches the canvas edge")

    # Menu-bar templates must be pure black with alpha; macOS tints them.
    for name in ("menubar-template.png", "menubar-template@2x.png"):
        with PILImage.open(ASSETS / name) as image:
            if image.getpixel((0, 0))[3] != 0:
                sys.exit(f"{name}: the corner must be transparent")
            for red, green, blue, alpha in image.getdata():
                if alpha and (red, green, blue) != (0, 0, 0):
                    sys.exit(f"{name}: template pixels must be pure black")
            if not any(alpha for *_, alpha in image.getdata()):
                sys.exit(f"{name}: template is empty")

    if skip_icns:
        return
    icns = ASSETS / "Koma.icns"
    if not icns.exists():
        sys.exit("missing assets/Koma.icns")

    iconutil = shutil.which("iconutil")
    if not iconutil:
        return
    expected_reps = {
        "icon_16x16.png": 16,
        "icon_16x16@2x.png": 32,
        "icon_32x32.png": 32,
        "icon_32x32@2x.png": 64,
        "icon_128x128.png": 128,
        "icon_128x128@2x.png": 256,
        "icon_256x256.png": 256,
        "icon_256x256@2x.png": 512,
        "icon_512x512.png": 512,
        "icon_512x512@2x.png": 1024,
    }
    with tempfile.TemporaryDirectory(prefix="koma-icns-") as tmp:
        extracted = Path(tmp) / "Koma.iconset"
        subprocess.run([iconutil, "-c", "iconset", str(icns), "-o", str(extracted)],
                       check=True)
        files = sorted(extracted.glob("*.png"))
        if {path.name for path in files} != set(expected_reps):
            sys.exit("Koma.icns does not contain the expected 10 representations")
        for path in files:
            with PILImage.open(path) as image:
                if image.size != (expected_reps[path.name],) * 2:
                    sys.exit(f"{path.name}: {image.size}, expected "
                             f"{expected_reps[path.name]} px")
                if image.getpixel((0, 0))[3] != 0:
                    sys.exit(f"{path.name}: the canvas corner is not transparent")
    print("  verified icon.png, banner, menu-bar templates and Koma.icns "
          "(10 representations, transparent corners)")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="verify existing assets only")
    parser.add_argument("--preview", action="store_true", help="write build/icon-preview.png")
    args = parser.parse_args()

    if args.check:
        verify()
        return

    if not shutil.which("iconutil"):
        sys.exit("iconutil not found: run this on macOS with Xcode command line tools")

    print("==> drawing Koma app icon (1024 px master, 2x supersampled)")
    icon = draw_app_icon(1024)
    write_png(icon, ASSETS / "icon.png")
    print(f"  wrote assets/icon.png ({ASSETS.joinpath('icon.png').stat().st_size / 1024:.0f} KiB)")

    print("==> building assets/Koma.icns (16 -> 1024 px, @1x/@2x)")
    build_icns(icon, ASSETS / "Koma.icns")

    print("==> drawing menu-bar template (18 pt, @1x/@2x)")
    for scale, suffix in ((1, ""), (2, "@2x")):
        menubar = draw_menubar_icon(18 * scale)
        destination = ASSETS / f"menubar-template{suffix}.png"
        write_png(menubar, destination)
        print(f"  wrote {destination.relative_to(ROOT)} "
              f"({destination.stat().st_size / 1024:.1f} KiB)")

    print("==> drawing README banner (1280x500)")
    banner = draw_banner(icon)
    write_png(banner, ASSETS / "banner.png")
    print(f"  wrote assets/banner.png ({ASSETS.joinpath('banner.png').stat().st_size / 1024:.0f} KiB)")

    if args.preview:
        # A contact sheet helps eyeball the icon at Finder/menu-bar sizes.
        contact = Image.new("RGBA", (1024, 700), (22, 22, 25, 255))
        light = Image.new("RGBA", (1024, 120), (245, 245, 247, 255))
        contact.alpha_composite(light, (0, 580))
        positions = {
            512: (36, 34),
            256: (600, 34),
            128: (884, 34),
            64: (600, 330),
            32: (704, 330),
            16: (780, 330),
        }
        for pixels, position in positions.items():
            sample = (draw_small_icon(pixels) if pixels <= 32
                      else icon.resize((pixels, pixels), Image.Resampling.LANCZOS))
            contact.alpha_composite(sample, position)
        for scale, x, y in ((2, 600, 470), (1, 700, 470), (2, 600, 620), (1, 700, 620)):
            menubar = draw_menubar_icon(18 * scale)
            if scale == 1:
                menubar = menubar.resize((72, 72), Image.Resampling.NEAREST)
            contact.alpha_composite(menubar, (x, y))
        write_png(contact, BUILD / "icon-preview.png")
        print("  wrote build/icon-preview.png")

    verify()
    print("done.")


if __name__ == "__main__":
    main()
