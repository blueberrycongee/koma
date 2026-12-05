# koma

Ultra-low-memory native macOS screenshot, annotation, floating pin and local
OCR tool, built with [NSH](https://nsh.dev) and Apple's native frameworks
(`ScreenCaptureKit`, `AppKit`, `CoreGraphics`, `Vision`).

The goal is to replace WeChat screenshot while keeping the resident menu-bar
process at **10–15 MB** — no WebView, no Electron, no JavaScript VM in the
resident process, and no `CGImage`/`IOSurface`/texture surviving a task.

## Architecture at a glance

One binary, two process roles:

- **agent** (`koma`, resident): a native `NSStatusItem`, the Carbon global
  hot key and process management. It never creates a window and never starts
  NSH.
- **helpers** (`koma --capture`, `--pins`, `--settings`, M0: `--m0-panel`):
  short-lived processes that use NSH for windows/toolbars and native
  `NSView`/`CALayer` for pixels. They exit when their last window closes.

This split exists because AppKit leaves about 5 MB of WindowServer/Core
Animation state in a process after its first window, even when the window is
closed. Keeping every window in a helper means the agent always returns to its
idle baseline.

See [`docs/architecture.md`](docs/architecture.md) for the full design,
coordinate handling, memory budget, lifecycle rules and milestones.

## V1 features

- **Global hot key** — `⌘⇧A`, Carbon hot key, no Accessibility permission
- **ScreenCaptureKit capture** — one frozen frame per display, Retina/multi-
  display coordinate alignment, on-demand capture of crossed displays
- **Smart window snapping** — hover highlight, click a window, drag edges snap
  to window bounds; `Option` cycles overlapping windows; selection handles,
  Shift for square, Option from center, ⌘A for the whole screen
- **Pixel magnifier** — crosshair, live zoom, coordinates, RGB/HEX; `C` copies
  the color; its small bitmap context is destroyed when the selection ends
- **Annotations** — rectangle, ellipse, arrow, freehand pen, mosaic, text;
  color/width, undo/redo
- **One-click actions** — copy image, save, save to a temp file and copy its
  path (for AI agents), local offline OCR via Apple Vision (Chinese/English)
- **Floating pins** — always on top across Spaces/full screen, drag,
  scroll-wheel zoom, right-click copy/save/OCR/close, `Esc` to close
- **Settings** — configurable hot key, save paths, OCR languages
- **Scrolling capture** — M3, with a chunked-to-disk long-image pipeline so it
  never inflates the normal capture budget

## Measured M0 baseline

macOS 27.0.1, arm64, release build, `scripts/measure-memory.sh`:

| | footprint | RSS |
|---|---:|---:|
| agent idle (menu bar only) | **11.2–11.4 MiB** | 45 MiB |
| helper peak (M0 panel open) | 23.6–23.9 MiB | 96 MiB |
| agent after the helper exits | **11.1–11.3 MiB** | 45 MiB |
| agent start → ready | 56 ms | |
| helper start → panel open | 77 ms | |

For comparison, a packaged NSH/TSX menu-bar app measured 23.24 MiB footprint /
102.8 MiB RSS / 21 MiB binary; a bare ObjC `NSStatusItem` app measured
10.69 MiB / 43.5 MiB.

## Build and run

The project builds against the local NSH checkout (`../nsh`):

```sh
cargo build --release
./target/release/koma                  # resident agent (menu bar)
./scripts/measure-memory.sh            # M0 memory gate
```

M0 notes:

- The menu bar item shows **koma**; its menu opens the M0 panel, prints the
  footprint to the log, and quits.
- `⌘⇧A` opens the M0 panel in a helper process. Closing the panel exits the
  helper.
- `./target/release/koma --m0-panel --selftest` opens and closes the panel by
  itself, then exits — used by the memory script and CI.
- Builds need macOS 14+ at runtime (NSH's AppKit backend), Xcode command line
  tools, and Rust 1.97+.

## Status

Phase 1 complete: NSH research, V1 architecture, M0 skeleton and memory
baseline. Next: M1 (ScreenCaptureKit capture + multi-display overlay +
selection + magnifier).

## License

MIT. NSH is Apache-2.0; distributions that link it must keep its license and
NOTICE.
