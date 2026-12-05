# koma

Ultra-lightweight native macOS screenshot, annotation, floating pin & local OCR tool built with [NSH (Native Shell)](https://nsh.dev) and native Apple frameworks (`ScreenCaptureKit`, `AppKit`, `Vision`).

Designed to completely replace WeChat screenshot while keeping idle menu-bar memory under **10–15 MB** — zero WebView, zero Electron, and immediate release of `CGImage` / `IOSurface` buffers after every capture.

## V1 Goals

- **Global Hotkey Capture** — instant low-latency region & window capture via `ScreenCaptureKit`
- **Smart Window Detection & Snapping** — automatic hover boundary detection across displays
- **Essential Annotations** — rectangle, arrow, mosaic/pixelate, and text
- **One-Click Actions**:
  - Copy image to clipboard
  - Pin as an always-on-top floating window
  - Local offline OCR via Apple `Vision.framework`
  - Save to temp file and copy file path (for pasting straight into AI agents)

## Status

Work in progress — architecture & V1 MVP under active development.

## License

MIT
