# Changelog

All notable changes to Koma are documented here.

The format is [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this
project adheres to [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html).
`Cargo.toml` is the single source of truth for the version; tags are
`v<version>` and must match it exactly. See
[CONTRIBUTING.md](CONTRIBUTING.md#versioning--releases) for the release process.

## [Unreleased]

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
