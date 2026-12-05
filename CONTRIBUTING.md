# Contributing to Koma

Thanks for helping make a screenshot tool that respects the menu bar's memory
budget. The project is small on purpose; the constraints are part of the
design.

## Set up

Requirements: macOS 14+, Xcode command line tools, Rust 1.97+ (edition 2024).
Koma consumes NSH through sibling path dependencies, so keep both checkouts in
the same parent directory:

```sh
git clone https://github.com/blueberrycongee/koma.git
git clone https://github.com/longbridge/nsh.git
cd koma
cargo build --release --bins
./scripts/bundle-app.sh
open build/Koma.app
```

The tree is developed against NSH `440b2d2c5` (v0.8.0-397); CI checks out that
exact revision. If you update the path dependencies, update `Cargo.lock` and the
`ref:` in both workflows together.

## Before opening a pull request

```sh
cargo fmt -p koma --check       # Koma only; NSH's config targets nightly rustfmt
cargo test --locked
cargo build --release --locked --bins
./scripts/perf-probe.sh         # if you touched the pointer/annotation hot path
./scripts/measure-memory.sh     # if you touched capture, pin, OCR, scroll, settings or the agent
./scripts/bundle-app.sh
```

`cargo test` includes an end-to-end Vision test. The very first Vision call
after a fresh build compiles the model (13.5–25 s on the development machine)
while the test asserts a 10 s warm budget. If that one test fails only on its
first run, run it once more; CI warms the cache the same way. Please do not
weaken the test to hide a real regression.

For UI or pixel-path changes, run the memory gates and include the numbers in
the pull request. The hard rules are:

- the resident launcher stays **≤ 12 MiB** physical footprint and its Mach-O
  stays **< 0.6 MiB** stripped;
- it must return to its idle baseline after every helper exits;
- no `CGImage`, `IOSurface`, WindowServer window or hand-off PNG may survive a
  task;
- a capture overlay must be interactive within the latency gate
  (≤ 200 ms median) and the 120 Hz hot path within 1 ms median / 8.3 ms P99;
- `koma-helper --scroll --selftest` and `--settings --selftest` stay green and
  leave no residue.

## What belongs where

| Path | Purpose |
|---|---|
| `src/agent.rs` | resident menu-bar agent, hot key, helper supervision |
| `src/capture_*.rs`, `src/session.rs` | frozen overlay, selection, toolbar |
| `src/annotations.rs`, `src/render.rs` | annotation model and pixel composition |
| `src/pin.rs` | one floating pin per process |
| `src/ocr.rs`, `src/ocr_app.rs` | Vision request and result panel |
| `src/output.rs` | copy/save/temp output |
| `scripts/` | packaging, memory gates, icon generation |
| `assets/` | committed icon, menu-bar template and README banner |
| `.github/workflows/` | CI and tag-driven release |

`docs/architecture.md` is the reference for coordinate handling, lifecycle
rules and the memory budget. Read it before changing the process split.

## Artwork

The app icon, `.icns`, menu-bar template and README banner are generated from
one source:

```sh
python3 -m pip install --user Pillow
./scripts/generate-icons.py
./scripts/generate-icons.py --check
```

Regenerate assets only when the mark changes, and commit the generated PNG and
ICNS files. Building Koma never requires Python or Pillow.

## Commits and releases

- Keep commits focused and write imperative subjects (`fix: ...`,
  `feat: ...`, `docs: ...` are welcome, matching the existing history).
- Do not commit `build/`, `target/`, `Koma.app.dSYM` or temporary screenshots.
- Release artefacts are produced by `.github/workflows/release.yml` from a
  `v*` tag; do not upload hand-built DMGs.
- Preview releases are ad-hoc signed. Developer ID signing and notarisation
  are tracked for a future release, so do not add notarisation secrets to a pull request.

## License

By contributing, you agree that your changes are licensed under the
[MIT License](LICENSE). Koma links NSH (Apache-2.0); distributions must keep
its license and any NOTICE file.
