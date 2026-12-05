# koma

Ultra-low-memory native macOS screenshot, annotation, floating pin and local
OCR tool, built with [NSH](https://nsh.dev) and Apple's native frameworks
(`ScreenCaptureKit`, `AppKit`, `CoreGraphics`, `Vision`).

The goal is to replace WeChat screenshot while keeping the resident menu-bar
process at **10–15 MB** — no WebView, no Electron, no JavaScript VM in the
resident process, and no `CGImage`/`IOSurface`/texture surviving a task.

## Architecture at a glance

Two binaries, two process roles:

- **launcher** (`koma`, resident): a native `NSStatusItem`, the Carbon global
  hot key and process management. It links AppKit/Foundation/Carbon only; it
  never creates a window, never starts NSH, and never links ScreenCaptureKit,
  Vision or an image codec.
- **helper** (`koma-helper`, short-lived): every NSH window, ScreenCaptureKit
  frame, annotation, pin and Vision request. It is a sibling Mach-O in
  `Koma.app/Contents/MacOS/`, spawned on demand:
  - `koma-helper --capture`: the overlay, toolbar, style bar and annotation
    canvas (NSH for windows/buttons, native `NSView`/`CALayer`/CoreGraphics for
    pixels);
  - `koma-helper --pin <png> --x … --y … --w … --h …`: one floating screenshot
    (plain AppKit: one panel, one bitmap, no NSH engine);
  - `koma-helper --ocr <png>`: Vision OCR and the result panel;
  - `--settings` (M3), `--m0-panel` (the M0 diagnostic).
  Every helper deletes its hand-off temp file, and exits when its window
  closes. The launcher forwards `koma --capture/--pin/--ocr` to the helper, so
  the old command line keeps working.

This split exists for two reasons. AppKit leaves about 5 MB of
WindowServer/Core Animation state in a process after its first window, even
when the window is closed; keeping every window in a helper means the
launcher always returns to its idle baseline. And a single Mach-O that also
contains the helper links ScreenCaptureKit, Vision, AVFoundation and ImageIO
into the resident process, so dyld loads their whole dependency graph even
when no screenshot is being taken. The measured effect of both splits is in
[`docs/memory-profile.md`](docs/memory-profile.md).

See [`docs/architecture.md`](docs/architecture.md) for the full design,
coordinate handling, memory budget, lifecycle rules and milestones, and
[`docs/memory-profile.md`](docs/memory-profile.md) for the M3 split's
`footprint`/`vmmap` measurements, binary-size experiments and the AppKit floor.

## M3: two binaries, measured

| | before (one binary) | now (launcher + helper) |
|---|---:|---:|
| launcher binary | 10.95 MiB | **0.34 MiB** |
| helper binary | — | 5.33 MiB |
| `Koma.app` | ≈ 11 MiB | **5.7 MiB** |
| launcher startup | 68.7 ms | **60.1 ms** |
| launcher footprint (bare dir) | 11.19 MiB | **10.94–11.02 MiB** |
| launcher footprint (bundle) | 12.34–12.41 MiB | **11.74–11.88 MiB** |
| capture helper peak | 43.20 / 50.61 MiB | 43.16 / 50.64 MiB |
| pin steady | 19.9–20.0 MiB | 19.91 MiB |
| OCR helper peak | 107–130 MiB | 111.55 MiB |

The 30 ms startup target is below the measured AppKit `NSStatusItem` floor
(72.7 ms for a bare ObjC app on this machine); the launcher is already faster
than that floor and within 0.13–0.21 MiB of its footprint. Details and the TCC
subject proof are in [`docs/memory-profile.md`](docs/memory-profile.md).

## Features

### Capture (M1)

- **Global hot key** — WeChat's `⌃⌘A` via Carbon (no Accessibility permission);
  if the system/WeChat holds it, koma falls back to `⌥⌘A`, `⌃⇧A`, `⌘⇧A` and
  shows the active one in the menu. The menu's **截取屏幕 / Capture Screen**
  starts the same helper.
- **ScreenCaptureKit capture** — one frozen frame per display, Retina-exact
  (`points × backingScaleFactor`), the first frame captured on a background
  thread while NSH starts; crossed displays are captured on demand.
- **Frozen overlay** — one NSH `Overlay` window per display, all Spaces /
  full-screen apps, native `CALayer` tree (no NSH `<Image>` cache): dark mask
  with an even-odd hole, blue selection border, eight handles, live size.
- **Smart window snapping** — `CGWindowListCopyWindowInfo` filtered list,
  hover highlight + owner/title/size label, click selects the whole window,
  `Option` cycles overlapping windows, drag edges snap within 8 pt.
- **Selection** — free drag, eight resize handles, interior drag, `Shift`
  square, `Option` from centre, `⌘A` whole display, arrow keys 1 px
  (`Shift` 10 px), double-click/`Enter`/`⌘C` copy, right-click clears then
  quits, `Esc` clears then quits.
- **Pixel magnifier** — 15×15 sample, 8× nearest-neighbour grid, centre
  crosshair, live pixel coordinates/RGB/HEX, `C` copies the colour with a
  short “Copied #HEX” line; it flips at screen edges and hides when the
  selection is made.
- **Actions** — 复制 (PNG + TIFF on the pasteboard) / 保存 (`NSSavePanel`) /
  临时 (writes `/tmp/koma/koma-YYYYMMDD-HHMMSS.png` and copies its absolute
  path for coding agents) / 取消.

### Annotations (M2)

- **Six tools** — rectangle, ellipse, arrow (solid shaft + triangular head
  whose size follows the stroke), freehand pen (quadratic smoothing), mosaic
  brush and text. `R` / `E` / `A` / `B` / `M` / `T` or the toolbar.
- **WeChat palette and weights** — red `#F44336` (default), amber, green,
  blue, white, black; three weights (thin/medium/thick) that mean stroke
  width, mosaic block size or text size depending on the tool. `Shift`
  squares the rectangle/ellipse and draws from the anchor, `Option` from the
  centre.
- **Style bar** — a compact second popup tucked under the toolbar with the
  three weights and six swatches, shown while a drawing tool is active.
- **Text that survives Chinese input** — a borderless, transparent native
  `NSTextView` opens exactly where you click; marked text, the IME candidate
  window and multi-character composition are AppKit's, so nothing is
  swallowed. `⌘Enter` or a click outside commits, `Esc` cancels.
- **Undo/redo** — `⌘Z` / `⌘⇧Z` and the toolbar's ↶ ↷ buttons, which dim when
  there is nothing to undo/redo. History is shapes, i.e. kilobytes.
- **Pixel-exact output** — copy/save/temp/pin all replay the same vector
  paths, CoreText text bitmaps and mosaic block grids into one
  premultiplied bitmap at the display's real scale, so Retina pixels match
  the preview exactly.

### Floating pins (M2)

- **Pin (`P` / `⌘P`)** writes the annotated selection to a temp PNG, starts
  `koma --pin …` at the selection's exact logical position and exits — the
  capture helper's frozen 3600 px frame and overlay are gone immediately.
- Each pin is its own ~20 MiB process: borderless look (hidden title bar for
  key equivalence), native shadow, hairline border, rounded corners,
  above normal windows, all Spaces and full-screen apps.
- **Drag** to move; **scroll/pinch** to zoom 20 %–400 % around the cursor with
  a short-lived `125%` badge; **`⌘0`** back to 100 %; **`⌘C`** copy; **`⌘S`**
  save; **`Esc`** close; right-click for copy / save / temp path / local OCR /
  reset / 50 % or 100 % opacity / close.
- Closing a pin exits its process: nothing is left behind.

### Local OCR (M2)

- **OCR (`O`)** crops the annotated selection, hands it to `koma --ocr` and
  the capture helper exits; the OCR process decodes, recognises and shows its
  panel (character count + milliseconds), so Vision's working set never
  overlaps the overlay's.
- Apple `Vision.framework` only: `VNRecognizeTextRequest` at `.accurate`,
  `zh-Hans`, `zh-Hant`, `en-US`, language correction on, on a background
  thread inside an `autoreleasepool`. Offline, free, no API key.
- Result panel: selectable/scrolling native `NSTextView`, 复制全部 (`⌘C`) and
  关闭 (`Esc`); “未识别到文字” when there is nothing to show. Also available
  from a pin's context menu.

## Measured numbers

macOS 27.0.1, arm64, 1800×1169 pt @2× (3600×2338 px) built-in display,
release build, `scripts/measure-memory.sh` (M2, three consecutive runs):

| | footprint | note |
|---|---:|---|
| agent idle (menu bar only) | **11.3–11.5 MiB** | RSS 45 MiB; gate ≤ 15 MiB |
| capture helper, annotated, peak | **27–43 MiB** | frozen frame + composed bitmap; gate ≤ 96 MiB |
| agent after the helper | 11.2–11.4 MiB | kept −0.05 to −0.09 MiB |
| `--capture` → overlay interactive | **162–184 ms** median (150–203 range) | SCK precapture 122–141 ms, overlapped with NSH start; gate ≤ 200 ms |
| pin (one, 1980×982 px image) | **19.9–20.0 MiB steady** | ready in 78–87 ms; gate ≤ 24 MiB; closing exits 0 |
| agent after the pin | 11.2–11.4 MiB | no residue |
| OCR helper, Vision warm | **330–390 ms** | ready in 331–393 ms |
| OCR helper peak | 107–130 MiB | Vision's own buffers, in a short-lived process |
| agent after OCR | 11.2–11.4 MiB | no residue |
| binary | 11.0 MiB | fat LTO, `opt-level="z"` |

The very first Vision call after a fresh build pays a one-time model compile
(13.5–24 s on this machine) that macOS caches for the app's signature; warm
calls are the 300 ms above. The pin footprint is the AppKit floor (~10.4 MiB)
plus the decoded bitmap and its backing store, i.e. it scales with the pinned
image, not with the screen.

## Measured M1 numbers

macOS 27.0.1, arm64, 1800×1169 pt @2× (3600×2338 px) built-in display,
release build, `scripts/measure-memory.sh`:

| | footprint | note |
|---|---:|---|
| agent idle (menu bar only) | **11.25–11.44 MiB** | RSS 42–45 MiB; `⌃⌘A` registered |
| capture helper peak | **23.4–42.1 MiB** | 23.4 = base + frozen image before CA; 42.1 = fully resident frame/CA |
| helper after action | process exits 0 | no buffer survives |
| agent after the helper | 11.25–11.36 MiB | kept −0.05 to −0.09 MiB |
| `--capture` → overlay interactive | **149–197 ms** (median 164–192) | SCK precapture 106–136 ms, overlapped with NSH start; the gate uses the median of three |
| synthetic frame → overlay | 131 ms | `--headless --synthetic` |
| binary | 13.2 MiB | fat LTO, `opt-level="z"` |

The M0 numbers remain the reference for the resident baseline; the capture
peak is one frozen screen (W×H×4 ≈ 32 MiB here), so a 5K/6K panel scales with
its own frame size.

## Keyboard

| Key | Action |
|---|---|
| `⌃⌘A` (fallback `⌥⌘A`, `⌃⇧A`, `⌘⇧A`) | start a capture from anywhere |
| drag / `Shift` / `Option` | select; square; from the centre |
| `⌘A` | select the whole display |
| arrows / `Shift`+arrows | nudge the selection 1 px / 10 px |
| `R` `E` `A` `B` `M` `T` | rectangle, ellipse, arrow, brush, mosaic, text |
| `⌘Z` / `⌘⇧Z` | undo / redo |
| `⌘Enter` | commit the text annotation |
| `Esc` | cancel text → leave the tool → clear the selection → quit |
| `Enter` / `⌘C` | copy the annotated selection and exit |
| `⌘S` / `⌘⇧C` | save… / write `/tmp/koma/*.png` and copy its path |
| `O` / `P` (`⌘P`) | OCR / pin (both exit the capture helper) |
| pin: drag / scroll / pinch | move / zoom 20 %–400 % |
| pin: `⌘C` `⌘S` `⌘0` `Esc` | copy, save, reset 100 %, close |

## Build and run

The project builds against the local NSH checkout (`../nsh`):

```sh
cargo build --release
cargo test                             # 67 unit/integration tests, incl. Vision
./target/release/koma                  # resident agent (menu bar)
./scripts/measure-memory.sh            # latency + memory + pin + OCR gates
./scripts/perf-probe.sh                # 120 Hz hot path: 200 paced frames/phase
./scripts/bundle-app.sh                # build/Koma.app (LSUIElement, ad-hoc)
```

Notes:

- `./target/release/koma --capture` opens the overlay. `--headless` selects
  a region, annotates (with `--annotate`) and copies it, then exits (for CI);
  `--synthetic` skips ScreenCaptureKit; `--preview` leaves the toolbar and
  style bar on screen for a screenshot; `--perf-probe` drives 200 paced
  moves/drags per phase and prints median/P99 hot-path latency.
- `koma --pin <png> --x … --y … --w … --h … [--autoclose ms]` is a floating
  pin; `koma --ocr <png> [--selftest]` runs Vision and (without `--selftest`)
  shows the result panel.
- `--m0-panel --selftest` is kept as the M0 diagnostic panel.
- `--tcc-probe out.txt` reports the bundle id and Screen Recording preflight;
  use it to see that a LaunchServices-launched bundle is a separate TCC
  subject from the terminal that built it.
- Builds need macOS 14+ at runtime (NSH's AppKit backend), Xcode command line
  tools, and Rust 1.97+.

## Status

M0 (resident baseline), M1 (capture/selection/magnifier/toolbar) and **M2
complete**: the full WeChat-style annotation set with a style bar and
undo/redo, pixel-exact composition, floating pins as their own low-memory
processes, offline Vision OCR in a short-lived helper, and the memory gates
for all of it.

Next (M3): the settings window and hot-key rebinding, first-run/TCC
onboarding, a stable Developer ID build with notarisation, scroll-capture
(stitching), and packaging polish.

## License

MIT. NSH is Apache-2.0; distributions that link it must keep its license and
NOTICE.
