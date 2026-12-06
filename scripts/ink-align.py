#!/usr/bin/env python3
"""2× ink-alignment gate for the toolbar's fifteen glyphs.

The toolbar icons are drawn as vector paths into a 30 pt canvas and nudged by
their measured ink bounding box, so all of them should share one centre line.
This script measures that from real pixels instead of trusting the code:

  1. Run the helper in preview mode with the frame dump switched on:

         KOMA_ICON_FRAMES=1 ./target/release/koma-helper \
             --capture --synthetic --preview > /tmp/koma-icons.log 2>&1

     `src/sf_icon.rs` logs one line per icon with its screen frame in points
     (Cocoa's bottom-left origin) the first time AppKit asks for its tracking
     area.

  2. Screenshot the whole (main) display while the toolbar is up:

         screencapture -x /tmp/koma-qa-overlay.png

  3. Run this script:

         scripts/ink-align.py /tmp/koma-icons.log /tmp/koma-qa-overlay.png

For each icon it crops the logged frame out of the screenshot, finds the ink
(pixels that differ from the frame's own background) and compares the ink
bounding box centre with the frame centre. The gate is |Δ| ≤ 0.5 px at 2×.

Exit status: 0 when every glyph passes, 1 when any is off (or clipped).
"""

import argparse
import re
import sys

import numpy as np
from PIL import Image

# The frame dump's line, e.g. `icon: 矩形 at 515.0,424.0 30.0x30.0`.
LINE = re.compile(r"icon: (\S+) at ([-\d.]+),([-\d.]+) ([\d.]+)x([\d.]+)")


def icons_from_log(path):
    icons = []
    with open(path, encoding="utf-8", errors="replace") as log:
        for line in log:
            match = LINE.search(line)
            if match:
                name = match.group(1)
                x, y, w, h = (float(value) for value in match.groups()[1:])
                icons.append((name, x, y, w, h))
    return icons


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("log", help="helper log with KOMA_ICON_FRAMES=1")
    parser.add_argument("screenshot", help="full-display screenshot (2×)")
    parser.add_argument(
        "--scale",
        type=float,
        default=2.0,
        help="backing scale of the screenshot (default 2)",
    )
    parser.add_argument(
        "--limit",
        type=float,
        default=0.5,
        help="worst allowed |Δ| in screenshot pixels (default 0.5)",
    )
    args = parser.parse_args()

    icons = icons_from_log(args.log)
    if not icons:
        sys.exit(f"no `icon:` lines in {args.log}; was KOMA_ICON_FRAMES=1 set?")

    ink = np.array(Image.open(args.screenshot).convert("L")).astype(float)
    screen_height = ink.shape[0] / args.scale

    print(f"{'icon':<10} {'frame (pt)':>18} {'ink bbox (pt in frame)':>26}"
          f" {'Δx':>6} {'Δy':>6}")
    worst = 0.0
    clipped = False
    for name, x, y, width, height in icons:
        left = int(round(x * args.scale))
        top = int(round((screen_height - y - height) * args.scale))
        frame = ink[top:top + int(round(height * args.scale)),
                    left:left + int(round(width * args.scale))]
        if frame.size == 0:
            print(f"{name:<10} frame outside the screenshot")
            clipped = True
            continue
        # Measure inside the frame's rounded corners, where its background
        # (the capsule or the active tool's wash) is flat.
        inset = 5
        inner = frame[inset:-inset, inset:-inset]
        background = np.median(inner)
        mask = np.abs(inner - background) > 14
        rows, cols = np.where(mask)
        if len(cols) == 0:
            print(f"{name:<10} no ink")
            clipped = True
            continue
        left_pt = (cols.min() + inset) / args.scale
        right_pt = (cols.max() + 1 + inset) / args.scale
        top_pt = (rows.min() + inset) / args.scale
        bottom_pt = (rows.max() + 1 + inset) / args.scale
        dx = (left_pt + right_pt) / 2.0 - width / 2.0
        dy = (top_pt + bottom_pt) / 2.0 - height / 2.0
        worst = max(worst, abs(dx), abs(dy))
        edge = (cols.min() > 0 and rows.min() > 0
                and cols.max() < inner.shape[1] - 1
                and rows.max() < inner.shape[0] - 1)
        clipped |= not edge
        print(f"{name:<10} {width:4.0f}x{height:<3.0f} @{x:6.1f},"
              f"{screen_height - y - height:6.1f} "
              f"{left_pt:5.2f}..{right_pt:5.2f}  {top_pt:5.2f}..{bottom_pt:5.2f}"
              f" {dx:6.2f} {dy:6.2f}{'' if edge else '  CLIPPED'}")

    print(f"\nworst |Δ| = {worst:.2f} px @{args.scale:g}×  "
          f"(gate: ≤ {args.limit:g} px)")
    if clipped:
        print("FAIL: an icon's ink touches the measurement inset")
        return 1
    if worst > args.limit:
        print("FAIL: a glyph is not centred on its button")
        return 1
    print("PASS: every glyph shares the same optical centre")
    return 0


if __name__ == "__main__":
    sys.exit(main())
