<p align="center">
  <img src="assets/banner.png" alt="Koma — one frame. Nothing left behind." width="100%">
</p>

<p align="center">
  <a href="https://github.com/blueberrycongee/koma/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/blueberrycongee/koma/actions/workflows/ci.yml/badge.svg"></a>
  <img alt="macOS 14+" src="https://img.shields.io/badge/macOS-14%2B-111111?logo=apple&logoColor=white">
  <img alt="idle footprint" src="https://img.shields.io/badge/idle%20footprint-10.9%20MiB-1F6FEB">
  <img alt="MIT" src="https://img.shields.io/badge/license-MIT-2EA043">
</p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

> **One frame. Nothing left behind.**
>
> Koma is a native macOS screenshot tool that idles at **10.9 MiB** — with the
> full WeChat-style capture and annotation flow, a 120 Hz hot path,
> scroll-to-zoom floating pins, low-memory scrolling long screenshots,
> offline Vision OCR, a native settings panel and a one-shortcut hand-off
> path for AI coding agents.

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
  - `koma-helper --scroll --x … --y … --w … --h …`: the low-memory scrolling
    long-screenshot helper (click-through border, stitcher, control bar);
  - `koma-helper --settings`: the native settings panel (hot key, save
    directory, format, annotation defaults, launch at login);
  - `--m0-panel` (the M0 diagnostic).
  Every helper deletes its hand-off temp file, and exits when its window
  closes. The launcher forwards `koma --capture/--pin/--ocr/--scroll/--settings`
  to the helper, so the old command line keeps working.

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

## M4: the integrated build, measured

M4 integrated build, same machine (macOS 27.0.1, arm64, 1800×1169 pt @2×),
release build, `scripts/measure-memory.sh` + `scripts/perf-probe.sh`:

| | before (one binary) | now (launcher + helper) |
|---|---:|---:|
| launcher binary (stripped) | 10.95 MiB | **0.37 MiB** (0.53 MiB unstripped) |
| helper binary (stripped) | — | **5.44 MiB** |
| `Koma.app` | ≈ 11 MiB | **6.4 MiB** (icon + templates included) |
| `.dmg` (UDZO, arm64) | — | **4.0 MB** |
| launcher startup | 68.7 ms | **60.1 ms** |
| launcher footprint (bare dir) | 11.19 MiB | **10.91–10.97 MiB** |
| capture helper peak, annotated | 43.20 / 50.61 MiB | **27.3–30.7 MiB** |
| pin steady | 19.9–20.0 MiB | **19.7–19.9 MiB** (ready in 75–95 ms) |
| OCR helper peak | 107–130 MiB | **108–111 MiB** (Vision 318–359 ms warm) |
| scroll helper peak (selftest) | — | **4.8 MiB** |
| settings helper peak | — | **25.1–25.4 MiB** |

The 30 ms startup target is below the measured AppKit `NSStatusItem` floor
(72.7 ms for a bare ObjC app on this machine); the launcher is already faster
than that floor and within 0.13–0.21 MiB of its footprint. Details, `vmmap`
anatomy and the TCC subject proof are in
[`docs/memory-profile.md`](docs/memory-profile.md).

No WebView. No Electron. No JavaScript VM. A resident menu-bar agent written
in Rust with `objc2`, `AppKit`, `CoreGraphics`, `ScreenCaptureKit` and `Vision`;
every window lives in a short-lived helper process and takes its AppKit state
with it when it exits.

## Why Koma

- **10.9 MiB resident, zero residue.** The menu-bar agent never creates a
  window. Capture, pin, OCR, scrolling screenshots and settings run in helpers
  that exit; the agent returns to its idle baseline after every one (measured
  −0.09 to −0.11 MiB after a capture). No `CGImage`, `IOSurface`, WindowServer window or
  hand-off PNG survives a task.
- **A 120 Hz-feeling hot path.** The capture helper pumps its UI every 4 ms;
  `scripts/perf-probe.sh` drives 200 paced events per phase through the real
  overlay. Across the three integration runs, medians are **0.09–0.63 ms**
  (P99 ≤ 2.9 ms); a live pin's drag is **0.09 ms** and zoom **0.13 ms** — all
  far inside the 8.3 ms frame budget.
- **Long screenshots without the memory bill.** `L` in the toolbar hands the
  region to a click-through scrolling helper. It captures only that region
  every 180 ms, keeps a grayscale band plus a disk spool (never the frames)
  and streams a PNG, so even a very long page peaks at a few MiB.
- **The whole WeChat capture flow, native.** Frozen multi-display overlay,
  smart window snapping, an 8× pixel magnifier, six annotation tools with a
  style bar and undo/redo, and pixel-exact Retina output.
- **Pins that behave like windows.** Drag, scroll or pinch to zoom 20 %–400 %
  around the cursor, `⌘0` to reset, copy/save/temp-path/OCR from the context
  menu, or drop opacity to 50 % to trace underneath.
- **OCR that is offline and free.** Apple's `Vision.framework`, no API key, no
  network, no per-call cost. Simplified/traditional Chinese and English.
  Vision's 100+ MiB working set belongs to a process that exits immediately.
- **Built for the agent loop.** `⌘⇧C` writes the annotated PNG to
  `/tmp/koma/…png` and puts the absolute path on the clipboard — paste it
  straight into Claude Code, Codex, Cursor or any other agent without a save
  dialog.
- **A small, auditable surface.** Two Mach-Os: a 0.37 MiB resident launcher and
  a 5.44 MiB on-demand helper, a 6.4 MiB app and a 4.0 MB DMG. No background
  network access, no auto-updater, no telemetry. MIT licensed.
- **Yours to configure.** `~/.config/koma/config.toml` (or `$KOMA_CONFIG`)
  holds the hot key, save directory, filename prefix, PNG/JPEG and quality,
  temp directory, default annotation colour/weight, magnifier visibility and
  launch-at-login. The launcher hot-reloads it every 2 s and the native
  settings panel (`⌘,`) edits it with live previews.

## A 20-second tour

1. Press <kbd>⌃</kbd><kbd>⌘</kbd><kbd>A</kbd>. The screen freezes; drag a
   region or click a window.
2. Draw a rectangle, arrow or text; tune colour and weight in the style bar.
3. <kbd>Enter</kbd> or <kbd>⌘</kbd><kbd>C</kbd> copies the annotated pixels.
   <kbd>P</kbd> pins them on screen. <kbd>O</kbd> reads them with Vision.
4. <kbd>⌘</kbd><kbd>⇧</kbd><kbd>C</kbd> drops a PNG in `/tmp/koma` and copies
   its path.

## Features

### Capture

- **Global hot key** — WeChat's `⌃⌘A` via Carbon, with no Accessibility
  permission. If it is taken, Koma falls back to `⌥⌘A`, `⌃⇧A`, `⌘⇧A` and
  shows the active one in the menu. The menu's **截图** item starts the same
  helper, with the active shortcut as AppKit's key equivalent — the system
  draws `⌃⌘A` right-aligned and no title spells a key.
- **ScreenCaptureKit, Retina-exact** — one frozen frame per display at
  `points × backingScaleFactor`. The first frame is captured on a background
  thread while the overlay starts; displays are captured lazily when crossed.
- **Frozen overlay** — one overlay per display, above all Spaces and
  full-screen apps. A native `CALayer` tree draws the mask, selection border,
  eight handles and live size label; no image is cached in the UI engine.
- **Smart window snapping** — `CGWindowListCopyWindowInfo` filtered to real
  windows; hover lifts the window out of the scrim and a pale `W × H` pill
  names its size in pixels (owner and title would only repeat the window
  list). Click selects it,
  `Option` cycles overlapping windows, and dragging near an edge snaps within
  8 pt.
- **Precise selection** — free drag, eight resize handles, interior drag,
  `Shift` for a square, `Option` from the centre, `⌘A` for the whole display,
  arrow keys to nudge 1 px (`Shift` 10 px), double-click/`Enter`/`⌘C` to copy,
  right-click to clear then quit, `Esc` to clear then quit.
- **Pixel magnifier** — a 15×13 sample at 8× nearest-neighbour in a pale
  floating card (0.5 pt rim, native shadow, no grid), with a static centre
  crosshair, live pixel coordinates, RGB and HEX. `C` copies the colour with a
  short “Copied #HEX” confirmation. It flips at screen edges and hides once
  the selection is made.
- **Actions** — Copy (PNG + TIFF on the pasteboard), Save (`NSSavePanel`),
  Temp (write `/tmp/koma/koma-YYYYMMDD-HHMMSS.png` and copy its absolute
  path), Cancel. The bar itself is a pale 40 pt frosted capsule of 15 glyphs
  drawn as vectors (`src/sf_icon.rs`): one 1.45 pt round-capped stroke, no
  image assets, sharp at every Retina scale. Resting on a button for 150 ms
  raises a small capsule naming the action and its key.

### Annotations

- **Six tools** — rectangle, ellipse, arrow, freehand pen, mosaic (drag a
  rectangle or paint with the brush) and text. `R` / `E` / `A` / `B` / `M` /
  `T`, or the toolbar.
- **Apple palette and weights** — red `#F44336` (default), amber, WeChat
  green `#07C160`, system blue `#007AFF`, white and black `#1C1C1E`; three
  weights that mean stroke width, mosaic block size or text size depending
  on the tool. `Shift` squares rectangles and
  ellipses and draws from the anchor; `Option` draws from the centre.
- **Style bar** — a compact second popup tucked under the toolbar, shown
  while a drawing tool is active. Mosaic gets its own tool-specific bar
  (`框选 / 涂抹 ｜ three block sizes`) with no colour swatches; the other tools
  show the three weights and six colours.
- **Text that survives Chinese input** — a borderless, transparent native
  `NSTextView` opens exactly where you click. Marked text, the IME candidate
  window and multi-character composition are AppKit's, so nothing is
  swallowed. `⌘Enter` or a click outside commits; `Esc` cancels.
- **Undo/redo** — `⌘Z` / `⌘⇧Z` and the toolbar's undo/redo icons, which dim
  when there is nothing to undo/redo. History is shapes, i.e. kilobytes.
- **Pixel-exact output** — copy/save/temp/pin all replay the same vector paths,
  CoreText text bitmaps and mosaic grids into one premultiplied bitmap at the
  display's real scale. The Retina pixels match the preview exactly.

### Floating pins

- **Pin** (`P` / `⌘P`) writes the annotated selection to a temp PNG, starts
  `koma --pin …` at the selection's logical position and exits. The capture
  helper's frozen 3600 px frame and overlay are gone immediately.
- Each pin is its own ~20 MiB process: borderless, native shadow, hairline
  border, rounded corners, above normal windows, on all Spaces and full-screen
  apps.
- **Drag** to move; **scroll or pinch** to zoom 20 %–400 % around the cursor
  with a short-lived `125%` badge; **`⌘0`** resets to 100 %; **`⌘C`** copies;
  **`⌘S`** saves; **`Esc`/`⌘W`** closes. Right-click for copy, save, temp path,
  local OCR, reset, 50 %/100 % opacity, or close.
- Closing a pin exits its process. Nothing is left behind.

### Local OCR

- **OCR** (`O`) crops the annotated selection, hands it to `koma --ocr`, and
  the capture helper exits. The OCR process decodes, recognises and shows its
  panel, so Vision's working set never overlaps the overlay's.
- Apple `Vision.framework` only: `VNRecognizeTextRequest` at `.accurate`,
  `zh-Hans`, `zh-Hant`, `en-US`, language correction on, on a background
  thread inside an `autoreleasepool`. Offline, free, no API key.
- Result panel: selectable/scrolling native `NSTextView`, copy all (`⌘C`) and
  close (`Esc`); “未识别到文字” when there is nothing to show. Also available
  from a pin's context menu.

### Settings

- **Native settings panel** (`⌘,` or the menu's “设置…”): the global hot key
  with a recorder and four presets, save directory, filename prefix,
  PNG/JPEG + quality, temp directory, default annotation colour/weight,
  magnifier visibility and launch-at-login.
- **One small file** — `~/.config/koma/config.toml` (or `$KOMA_CONFIG`),
  parsed by hand with lenient fallbacks and written atomically. Every control
  applies immediately: the launcher polls the tiny reload stamp every 2 s and
  re-registers the hot key without a restart, and future captures pick up the
  new defaults.
- **Launch at login** writes a per-user `LaunchAgent`; removing the setting
  removes the plist. The panel lives in `koma-helper`; the resident launcher
  compiles only the pure-`std` config module.

### Scrolling long screenshots

- **Long shot** (`L` in the toolbar) hands the confirmed selection's global
  rectangle to `koma-helper --scroll --x … --y … --w … --h …` and exits
  immediately: the frozen full-screen frame and overlay are released before
  the first stitched row arrives.
- The scroll helper draws a click-through glowing border and a compact control
  bar (live height, frame count, copy/save/temp/cancel; `Esc` cancels,
  `Enter` copies). It captures **only the selected region** every 180 ms and
  drops each frame as soon as its new rows are confirmed.
- **Low memory by design**: a grayscale overlap band and a disk spool, never
  the frames. The selftest stitches a synthetic long page pixel-for-pixel and
  peaks at **4.83 MiB**.

### Running with an agent

- **Temp path** (`⌘⇧C` inside a capture, or the toolbar's link icon) writes the
  composed image under the configured temp directory (`/tmp/koma` by default)
  and copies the absolute path. There is no save dialog and no file picker in
  the loop; PNG or JPEG follows the configured format.
- Pins expose the same path action in their context menu, so a screenshot can
  go from screen to an agent prompt in one shortcut.
- Images are deleted by the helper that consumed them. Stale hand-off files
  are the only thing `/tmp/koma` accumulates, and they are plain PNGs you can
  remove at any time.

## Measured, not marketed

Environment: macOS 27.0.1, arm64, 1800×1169 pt @2× (3600×2338 px) built-in
display, release build, three consecutive runs of
`scripts/measure-memory.sh`. Physical footprint is `/usr/bin/footprint`'s
`phys_footprint`, not RSS.

| Stage | Footprint | Time | Note |
|---|---:|---:|---|
| Agent idle (menu bar only) | **10.91–10.97 MiB** | 60 ms cold start | RSS 50 MiB; hard gate ≤ 12 MiB |
| Capture helper, annotated peak | **27.3–30.7 MiB** | **181–200 ms** median to a live overlay | frozen frame + composed bitmap; gate ≤ 96 MiB |
| Agent after capture | 10.81–10.88 MiB | — | kept **−0.09 MiB** |
| One pin, 1980×982 px | **19.7–19.9 MiB** steady | **75–95 ms** to ready | gate ≤ 24 MiB; closing exits 0 |
| Agent after pin | 10.81 MiB | — | no residue |
| OCR helper, Vision warm | **108–111 MiB peak** | **318–359 ms** | Vision's own buffers, in a short-lived process |
| Scroll helper, `--selftest` | **4.81–4.86 MiB peak** | **12.6–13.9 ms** to stitch 260×812 px | 8 frames, 6 appends, pixel-exact, spool 790 KiB |
| Settings helper | **25.1–25.4 MiB peak** | opens and closes itself | config round trip PASS; no residue |
| Resident launcher binary | **0.37 MiB stripped** | — | 0.53 MiB unstripped |
| On-demand helper binary | **5.44 MiB stripped** | — | NSH + SCK + Vision + ImageIO |
| `Koma.app` / `.dmg` | **6.4 MiB / 4.0 MB** | — | icon, template images, full plist, dSYM beside the bundle |

The very first Vision call after a fresh build pays a one-time model compile
(13.5–25 s on this machine) that macOS caches for the app's signature; the
270–333 ms above is the warm path users see afterwards. The scrolling helper's
selftest runs without a TCC grant; the live path captures only the selected
region every 180 ms. A 5K/6K display scales
the capture peak with its own frame size (W×H×4 bytes), which is why the gate
is 96 MiB rather than a fixed number. Re-run the script on your machine:

```sh
./scripts/measure-memory.sh
```

### Why the agent can stay this small

| Process model | Idle footprint | Binary | Verdict |
|---|---:|---:|---|
| Bare AppKit `NSStatusItem` (no engine) | 10.69 MiB | 50 KiB | the AppKit floor |
| **Koma agent (this repo)** | **10.91–10.97 MiB** | 0.37 MiB | +0.1–0.3 MiB over the floor; all UI in helpers |
| NSH Rust engine, no host window | 12.6 MiB | — | engine alone |
| NSH Rust + NSH tray | 14.9 MiB | — | over the 15 MiB budget |
| NSH `run_app` + tray | 19.9 MiB | — | hidden host window + app menu |
| Packaged NSH/TSX menu-bar app | 23.24 MiB | 21 MiB | 2× Koma, JS VM resident |

These are M0/M2 measurements from the same machine and methodology; the older
NSH variants are kept because they explain the design. The point is not that
`objc2` is magic — it is that the agent owns no windows and no engine at all.

## Keyboard

| Context | Key | Action |
|---|---|---|
| Anywhere | `⌃⌘A` | start a capture (configurable; `⌥⌘A`, `⌃⇧A`, `⌘⇧A` are fallbacks) |
| Anywhere | `⌘,` | open the settings panel |
| Selection | drag / `Shift` / `Option` | select; square; from the centre |
| Selection | `⌘A` | select the whole display |
| Selection | arrows / `Shift`+arrows | nudge 1 px / 10 px |
| Magnifier | `C` | copy the pixel colour as HEX |
| Annotations | `R` `E` `A` `B` `M` `T` | rectangle, ellipse, arrow, brush, mosaic, text |
| Annotations | `⌘Z` / `⌘⇧Z` | undo / redo |
| Text | `⌘Enter` / click outside | commit the text annotation |
| Text | `Esc` | cancel the text annotation |
| Actions | `Enter` / `⌘C` | copy the annotated selection and exit |
| Actions | `⌘S` | save… |
| Actions | `⌘⇧C` | write the temp image and copy its absolute path |
| Actions | `L` | scrolling long screenshot of the selection |
| Actions | `O` | local Vision OCR, then exit the capture helper |
| Actions | `P` / `⌘P` | pin the annotated selection, then exit |
| Actions | `Esc` | cancel text → leave the tool → clear the selection → quit |
| Actions | right-click | clear the selection, then quit |
| Pin | drag | move |
| Pin | scroll / pinch | zoom 20 %–400 % around the cursor |
| Pin | `⌘0` | reset zoom to 100 % |
| Pin | `⌘C` / `⌘S` | copy / save |
| Pin | `Esc` / `⌘W` | close and exit the pin process |
| OCR panel | `⌘C` / `Esc` | copy all text / close |

## How it stays small

AppKit leaves roughly **5 MiB of WindowServer/Core Animation state** in a
process after its first window, even after that window is closed. A resident
agent that opens the screenshot overlay itself pays that cost forever. Koma
makes the constraint structural:

| Process | Lifetime | Owns |
|---|---|---|
| `koma` launcher | resident | `NSStatusItem` + template icon, Carbon hot key, config hot reload, helper supervision |
| `koma-helper --capture` | one capture | frozen frame, overlay, magnifier, annotations, toolbar |
| `koma-helper --pin <png>` | until closed | one decoded bitmap, one panel, zoom state |
| `koma-helper --ocr <png>` | one OCR | Vision request/observations, result panel |
| `koma-helper --scroll …` | one long capture | click-through border, control bar, stitch spool |
| `koma-helper --settings` | until closed | the settings window and its NSH engine |

The launcher forwards `koma --capture/--pin/--ocr/--scroll/--settings` to its
sibling helper, so the documented command lines keep working.

The agent never starts NSH, never creates a window and never retains a frame.
Helpers are short-lived, delete their hand-off PNG and exit; the kernel returns
their AppKit/Vision working sets. Koma also avoids the NSH engine in the agent
because engine + tray costs 2–8 MiB on its own, and it draws screenshot pixels
with native `CALayer`/CoreGraphics rather than an engine image cache (the
high-frequency canvas path can add ~50 MiB of graphics memory).

The full design — coordinates, TCC identity, lifecycle rules, memory budget
and milestones — is in [`docs/architecture.md`](docs/architecture.md).

## Install

### DMG (Apple silicon)

Download `Koma-<version>-arm64.dmg` from
[Releases](https://github.com/blueberrycongee/koma/releases), open it, and drag
**Koma** into **Applications**. The image contains the app and the usual
`Applications` symlink; the volume is named `Koma`.

On first capture, allow **Screen Recording** when macOS asks. Koma does not
need Accessibility permission for its global hot key.

> Release artefacts built by GitHub Actions are ad-hoc signed unless the
> workflow is given a Developer ID identity. For a Developer ID-signed,
> notarised and stapled build, run [`scripts/notarize.sh`](scripts/notarize.sh)
> locally (see [Versioning & Releases](CONTRIBUTING.md#versioning--releases)).
> If Gatekeeper refuses an ad-hoc build, Control-click the app and choose
> **Open**, or clear the download quarantine:
>
> ```sh
> xattr -dr com.apple.quarantine /Applications/Koma.app
> ```

### Homebrew

A Cask template lives at
[`packaging/homebrew/koma.rb`](packaging/homebrew/koma.rb). It is not submitted
to `homebrew/cask` yet; fill in the release SHA256 and use it from a tap when a
tag is published.

## Build and run

Requirements: macOS 14+, Xcode command line tools, Rust 1.97+ (edition 2024).
The Cargo manifest consumes NSH through sibling path dependencies, so clone it
next to Koma:

```sh
git clone https://github.com/blueberrycongee/koma.git
git clone https://github.com/longbridge/nsh.git
cd koma

cargo build --release
cargo build --release --bins               # koma (launcher) + koma-helper
cargo test                                # unit/integration tests, incl. Vision & stitching
./scripts/version.sh check                 # Cargo.toml = Cargo.lock = cask; CHANGELOG has [Unreleased]
./scripts/perf-probe.sh                   # 120 Hz hot path: 200 paced frames/phase
./scripts/measure-memory.sh               # latency + footprint + capture/pin/ocr/scroll/settings gates
./scripts/bundle-app.sh                   # build/Koma.app (LSUIElement, icon, ad-hoc)
./scripts/build-dmg.sh                    # build/Koma-<version>-arm64.dmg + SHA256
open build/Koma.app                       # resident menu-bar launcher
```

CI pins NSH to the revision this tree was developed against,
`440b2d2c5` (v0.8.0-397). If your local NSH is newer, update the path crates
and `Cargo.lock` together.

### Package and verify

```sh
./scripts/build-dmg.sh
# build/Koma-0.1.0-arm64.dmg
# build/Koma-0.1.0-arm64.dmg.sha256

./scripts/measure-memory.sh                # latency + footprint + pin + OCR gates
./scripts/generate-icons.py --check        # icon/icns/template integrity (needs Pillow)
```

`bundle-app.sh` packages both Mach-Os (`koma` and `koma-helper`), writes the
full `Info.plist` (icon, version, copyright, `LSMinimumSystemVersion = 14.0`,
`LSUIElement = true`, screen-capture usage description), keeps symbols in
`build/Koma.app.dSYM`, strips both shipped binaries, verifies both nested
signatures, signs ad-hoc by default, and accepts a real identity. The full
signed-release path is `scripts/notarize.sh`:

```sh
CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
NOTARY_PROFILE="your-notarytool-profile" \
  ./scripts/notarize.sh
```

It signs the app with the Hardened Runtime and a timestamp, notarises and
staples the app, optionally installs it (`INSTALL_APP=1`), then signs,
notarises, staples and hashes the DMG. Both credentials are environment-only;
none is stored in the repository.

`build-dmg.sh` stages `Koma.app` and an `/Applications` symlink, creates a
compressed UDZO image with `hdiutil`, mounts it read-only, verifies the app,
icon, symlink, version and signature, detaches it, and writes SHA256.

### Regenerate the artwork

The app icon (`assets/icon.png`, `assets/Koma.icns`), the 18 pt menu-bar
template (`assets/menubar-template.png`, `@2x`) and the README banner are
generated from one script:

```sh
python3 -m pip install --user Pillow
./scripts/generate-icons.py
```

The iconset is built with `iconutil` (10 representations, 16 → 1024 px at
@1x/@2x) and verified by `--check`. The generated assets are committed, so
building Koma never needs Python or Pillow.

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the development rules, the memory
gates and the pieces of the process split.

## CI and releases

- **CI** (`.github/workflows/ci.yml`) checks out Koma and
  `longbridge/nsh` side by side, verifies that the version in `Cargo.toml`,
  `Cargo.lock`, the Homebrew cask and `CHANGELOG.md` agree, installs stable
  Rust, runs `cargo fmt -p koma --check`, warms Vision's one-time model cache,
  runs `cargo test --locked` and `cargo build --release`, packages `Koma.app`,
  then validates the plist, icon, LSUIElement and signature.
- **Release** (`.github/workflows/release.yml`) runs on a `v*` tag: it rejects
  a tag that does not exactly match `Cargo.toml` or lacks a `CHANGELOG.md`
  entry, tests, builds `Koma.app`, wraps it in `Koma-<version>-arm64.dmg`,
  writes the SHA256, and attaches both to the GitHub Release. The release job
  is arm64 because it runs on GitHub's `macos-15` Apple-silicon image.

The release workflow is credential-free by default, so its artefacts are
ad-hoc signed. Developer ID signing, notarisation and stapling are performed
locally by `scripts/notarize.sh`, which reads the identity and notarytool
profile from environment variables.

## Status

M0–M4 complete and integrated on `main`: the full WeChat-style annotation set,
style bar and undo/redo, pixel-exact composition, floating pins as their own
low-memory processes, offline Vision OCR, the 120 Hz hot path, the two-binary
split (0.37 MiB launcher + 5.44 MiB helper), the config file with 2 s hot
reload, the native settings panel and launch-at-login, low-memory scrolling
long screenshots, the menu-bar template icon, the icon set, app bundling,
DMG packaging and CI.

The gate suite runs 172 tests (148 library + 24 launcher/config), plus
`perf-probe.sh`, `measure-memory.sh`, `bundle-app.sh` and `build-dmg.sh`.
Next: first-run/TCC onboarding and a signed, notarised release channel.

## License

MIT © blueberrycongee. See [`LICENSE`](LICENSE).

Koma links [NSH](https://github.com/longbridge/nsh) (Apache-2.0).
Distributions that link NSH must keep its license and any NOTICE file.
