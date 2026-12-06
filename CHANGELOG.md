# Changelog

All notable changes to Koma are documented here.

The format is [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this
project adheres to [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html).
`Cargo.toml` is the single source of truth for the version; tags are
`v<version>` and must match it exactly. See
[CONTRIBUTING.md](CONTRIBUTING.md#versioning--releases) for the release process.

## [Unreleased]

## [0.5.2] - 2026-12-07

### Fixed

- Automatic selection is back to pure window hit testing for v0.5.2. The
  experimental in-window visual pane splitter (frozen-frame luma analysis) and
  the background `AXUIElement` harvest are removed completely: no worker
  thread, no accessibility IPC and no image analysis run during a capture.
  Hovering a real window now always highlights that complete window, so a
  single app window can never be chopped into sidebar/content fragments again.
  Under the pointer the candidates are the real windows in `CGWindowList`
  front-to-back order (the topmost complete window first, lower overlapping
  windows behind it for wheel/`Tab`/`Option` piercing), followed by the whole
  display as the final fallback over empty desktop pixels.

## [0.5.1] - 2026-12-07

### Fixed

- Automatic selection no longer picks macOS chrome. Only window levels `0`
  (normal), `3` (floating), `8` (modal) and `101` (pop-up/menu) are
  selectable, so the Dock (20), menu bar (24), status items/notch shells
  (25–29), desktop widgets/wallpaper (< 0) and the screenshot overlay itself
  (102) are discarded. The list is then filtered by the owning process's
  `bundleIdentifier` and `NSApplicationActivationPolicy`, which is
  language-independent: `程序坞`/`控制中心`/`访达` are removed exactly like
  `Dock`/`Control Center`/`Finder`, prohibited background daemons
  (`com.trycua.driver`) and full-screen accessory/Finder/Notification Center
  shells never cover real windows, and genuine floating panels, Spotlight,
  menus and Koma pins are kept.
- The capture overlay is now a real key window. It opens with
  `activate = true` (no `NonactivatingPanel` mask), clears the panel's
  `becomesKeyOnlyIfNeeded`, activates the app and calls
  `makeKeyAndOrderFront`, so `mouseMoved`, `scrollWheel`, `Tab`, `Option`,
  `Esc` and `⌘C` behave the same no matter which app was focused before the
  hotkey. The first five selected windows are logged with id, layer,
  activation policy, owner and bounds for field diagnosis.
- Engine B's visual pane detection now finds the low-contrast sidebar splits
  modern macOS apps use instead of a dark hairline: strong edges relax to
  `first >= 8 || second >= 10` at 55% coverage, and a soft two-tone step of
  at least 6 grey levels between the 3 px local means on each side counts at
  65% coverage. Apple's light `#F5F5F7`/`#FFFFFF` and dark
  `#1E1E1E`/`#262626` (6–9 levels after the 320 px downscale) split cleanly
  without false positives on uniform or gently graded images.

## [0.5.0] - 2026-12-07

### Added

- WeChat/Apple-style smart automatic selection. The overlay now understands
  sub-panes, floating panels, sheets, utilities, popovers and menus, and falls
  back to the whole display over empty desktop pixels; the first frame after
  the hotkey highlights the target under the pointer immediately (no mouse
  movement needed), and `Esc` back to selection mode restores it.
- Window-internal sub-region recognition through two background engines:
  a native `AXUIElement` walk (groups, scroll areas, split/tab groups,
  toolbars, sheets, popovers, web areas, lists, tables, rows, cells, images,
  text areas and large controls) when accessibility is already granted, plus
  a zero-permission frozen-frame visual engine that detects sidebar, top bar
  and main-content separators from an 8-bit downscaled luma buffer. Both run
  once per capture on a worker thread; the 120 Hz pointer path only performs
  pure in-memory rectangle containment.
- Layer-aware target cycling: `Tab` / `Shift+Tab`, trackpad scroll and the
  `Option` key step between sub-pane → window → lower overlapping window →
  full screen, keeping the chosen depth while the pointer jitters and resetting
  it only when the innermost target actually changes.
- Clear visual distinction between the automatic target and a confirmed
  selection: the hover frame is a 2.5 pt `#007AFF` outline with a soft glow,
  while the confirmed selection keeps its 1.5 pt hairline and eight handles.

### Changed

- Window enumeration accepts `layer 0…101` (normal windows, floating panels,
  sheets, utilities and pop-ups/menus), checks `kCGWindowIsOnscreen`, drops
  transparent or sub-16 pt surfaces, clips half-off-screen windows to the
  display they overlap most, removes exact front-to-back duplicates and
  filters the Finder/Notification Center/transparent full-screen ghost shells
  that used to cover every real window. `koma-helper` pin windows stay
  selectable while koma's own overlay is excluded.
- Freehand selection snapping now targets only the six frontmost windows and
  the current display edge, with a tighter 5 pt tolerance; centre-line magnets
  are gone and holding `⌘` disables snapping entirely for pixel-precise drags.
- Fixed click-what-you-see: a press uses the rectangle that is highlighted
  right now (including after `Option` / `Tab` / scroll changed the depth)
  instead of silently re-resolving the frontmost window.

### Performance

- Automatic selection harvest runs off the main thread with a 90 ms total
  budget, a 30 ms per-application AX messaging timeout and an in-memory luma
  buffer capped at 320 px per side (~100 KB). The hot path stays at a
  0.27 ms median / 1.0 ms P99 in the capture perf probe, with no synchronous
  AX IPC or image analysis during pointer movement.

### Security

- Smart selection uses only the read-only `AXIsProcessTrusted()` check: koma
  never calls the prompting `AXIsProcessTrustedWithOptions(..., prompt: true)`.
  Without accessibility permission the frozen-frame visual engine and the
  upgraded window/popover list work out of the box.

## [0.4.0] - 2026-12-07

### Added

- Rectangle mosaic mode (the default) alongside the freehand brush: drag a box
  to hide a whole chat bubble, table row or key in one gesture, with `Shift`
  for a square, `Option` for a centred box, live 120 Hz preview, a restrained
  1 pt reference frame while dragging, and full `⌘Z` / `⌘⇧Z` history.
- `render::mosaic_rect_image()` maps the rectangle exactly onto the frozen
  frame, averages each block through a `CGBitmapContext` box downscale and
  draws it back with nearest-neighbour interpolation, so preview, copy, save,
  temp path, pin and beautifier exports are pixel-identical with no edge
  bleed or uncovered seams.

### Changed

- The mosaic style bar no longer shows six meaningless colour swatches: it is
  a compact tool-specific bar with `框选 / 涂抹` mode pills and the same three
  block-size dots, right-aligned under the toolbar (`196 × 36 pt`); the other
  five tools keep their `[weights] | [colours]` bar (`252 × 36 pt`).

## [0.3.0] - 2026-12-06

### Added

- Live corner-radius adjustment right on the capture selection: a Figma-style
  inner top-left drag handle (plus `[` / `]` keyboard steps) with 120 Hz rounded
  overlay cutout, masked annotations and true transparent rounded-corner PNG
  export across copy, save, temp path, pin and beautifier.
- Continuous native macOS `NSSlider` controls in the beautifier window for
  padding (`0–120 pt`), corner radius (`0–40 pt`) and shadow strength
  (`0–100%`) with zero-latency `CALayer` live preview.
- Ten curated, low-saturation Shottr/Apple-style procedural backgrounds
  (Transparent, Mist Blue, Nordic Pearl, Warm Sand, Sage Veil, Dusk Silk, Abyss
  Slate, Nordic Aurora, Obsidian, Studio White) rendered with multi-stop radial
  mesh glow and 1.2% anti-banding film grain.
- Hardened CI/CD and one-command local notarized release pipeline
  (`scripts/release.sh` + App Store Connect `.p8` support in
  `scripts/notarize.sh`): CI never overwrites existing notarized GitHub
  Releases when signing secrets are absent, and local releases automatically
  gate, notarize, update Homebrew Cask SHA-256, tag and publish.

### Fixed

- Annotation tool cursor feedback on the capture overlay: selecting rect,
  ellipse, arrow, pen or mosaic immediately switches the cursor to a precision
  crosshair (and text to an I-Beam) instead of keeping the hand cursor.

## [0.2.0] - 2026-12-06

### Added

- Shottr-style screenshot beautifier (`--beautify`): an independent, short-lived
  macOS window with zero-latency `CALayer` live preview and Retina 2×
  CoreGraphics export.
- Eight curated backgrounds (transparent with checkerboard preview, Sunset,
  Ocean, Aurora, Peach, Graphite, Mist, Paper), four-level padding (`0/24/48/72 pt`),
  corner radius (`0/8/14/20 pt`), layered soft shadow (`None/Light/Medium/Strong`)
  and aspect framing (`Auto`, `16:9`, `4:3`, `1:1`).
- One-click export actions from the beautifier: copy (`⌘C` / `Enter`), save
  (`⌘S`), temp file path copy (`⇧⌘C`) and pin directly to desktop.
- 16th hairline vector toolbar icon (`F`, 美化背景) with 0.00 px alignment and a
  new "美化背景…" entry in the floating pin context menu.

## [0.1.0] - 2026-12-06

The first public milestone: the complete capture, annotate, pin, scroll and OCR
flow, split into a resident launcher and short-lived helpers.

### Added

- Native, frozen multi-display capture overlay with smart window snapping, an
  8× pixel magnifier, six annotation tools, a style bar, undo/redo and
  pixel-exact Retina output.
- Floating pins that drag, scroll and pinch-zoom (20 %–400 %), with copy, save,
  temp-path, OCR and 50 % opacity actions.
- Low-memory scrolling long screenshots: only a grayscale band and a disk spool
  are kept, never the captured frames.
- Offline Chinese/English OCR through Apple's Vision framework, with a native
  reading-order result panel and a copy-as-code-block action.
- Native settings panel (hot key, save directory, format, annotation defaults,
  launch at login), config hot-reload and a one-shortcut `/tmp/koma/…png`
  hand-off path for coding agents.
- Command-line roles (`--capture`, `--pin`, `--ocr`, `--scroll`, `--settings`,
  `--m0-panel`, `--tcc-probe`) forwarded from the launcher to `koma-helper`.
- `koma --version` / `koma-helper --version` with the release version and
  compile-time commit SHA, plus `scripts/version.sh` and `scripts/notarize.sh`
  to make versioning and signed distribution repeatable.

### Performance

Measured release build on macOS 27.0.1, arm64, 1800×1169 pt @2×; full method in
[docs/memory-profile.md](docs/memory-profile.md):

- Two Mach-Os: the stripped resident launcher is **0.37 MiB**; the on-demand
  helper is **5.44 MiB**; `Koma.app` is **6.4 MiB** and the DMG **4.0 MB**.
- Resident footprint is **10.91–10.97 MiB** and returns to baseline after every
  helper exits (worst observed residue −0.09 MiB).
- Annotated capture peaks at **27.3–30.7 MiB**, a pin rests at
  **19.7–19.9 MiB**, OCR peaks at **108–111 MiB**; the overlay is interactive
  in **181–200 ms** median.
- The 120 Hz hot path stays under 1 ms median: hover 0.286 ms, selection
  0.625 ms, brush 0.322 ms, mosaic 0.327 ms, pin drag 0.090 ms and pin zoom
  0.125 ms.
- 172 tests (148 library + 24 launcher/config) pass; the memory, latency and
  residue gates in `scripts/measure-memory.sh` are green.

### Security & Distribution

- Screen capture and OCR stay on the Mac: ScreenCaptureKit frames and Vision
  requests are processed locally and never uploaded.
- Developer ID releases are signed with the Hardened Runtime and a trusted
  timestamp; a Developer ID signature and Apple notarisation/stapling of both
  the `.app` and the `.dmg` are scripted in `scripts/notarize.sh`.
- Release artefacts and SHA-256 checksums are published from a `v*` tag by CI,
  with a version-consistency gate that rejects a tag which does not match
  `Cargo.toml` and this changelog.
- Licensed under the MIT License; NSH (Apache-2.0) attribution is preserved in
  distributions.
