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

## M1 features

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
- **Toolbar** — compact NSH popup with HUD material: 复制 / 保存 / 临时 + 路径 /
  取消. Copy is PNG + TIFF on the pasteboard; save opens the native
  `NSSavePanel`; the temp action writes `/tmp/koma/koma-YYYYMMDD-HHMMSS.png`
  and copies its absolute path for coding agents. The M2 annotation group
  (rect/ellipse/arrow/pen/mosaic/text/undo/pin/OCR) is visible but greyed.
- **Lifecycle** — one capture helper at a time, 60 s walk-away deadline,
  helper exits after an action/cancel; no window survives it.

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

## Build and run

The project builds against the local NSH checkout (`../nsh`):

```sh
cargo build --release
./target/release/koma                  # resident agent (menu bar)
./scripts/measure-memory.sh            # M1 latency + memory gates
./scripts/bundle-app.sh                # build/Koma.app (LSUIElement, ad-hoc)
```

M1 notes:

- `./target/release/koma --capture` opens the overlay. `--headless` selects
  a region, copies it and exits (for CI); `--synthetic` skips ScreenCaptureKit;
  `--selftest` does the same but keeps the overlay visible for a moment.
- `--m0-panel --selftest` is kept as the M0 diagnostic panel.
- `--tcc-probe out.txt` reports the bundle id and Screen Recording preflight;
  use it to see that a LaunchServices-launched bundle is a separate TCC
  subject from the terminal that built it.
- Builds need macOS 14+ at runtime (NSH's AppKit backend), Xcode command line
  tools, and Rust 1.97+.

## Status

M0 complete (resident baseline). **M1 complete**: ScreenCaptureKit capture,
permission guide, multi-display overlay, window snapping, magnifier, toolbar
and copy/save/temp actions, hot-key fallback and measurement gates. Next:
M2 (annotation set, floating pins, Vision OCR).

## License

MIT. NSH is Apache-2.0; distributions that link it must keep its license and
NOTICE.
