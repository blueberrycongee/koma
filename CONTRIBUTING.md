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
./scripts/version.sh check      # Cargo.toml = Cargo.lock = cask; CHANGELOG has [Unreleased]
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

## Versioning & Releases

### Single source of truth

`Cargo.toml` (`[package] version`) is the **only** version number a human
edits. These must always agree with it:

- `Cargo.lock` (the `koma` package entry),
- `packaging/homebrew/koma.rb` (`version "…"`),
- `CHANGELOG.md` (a `## [Unreleased]` section, and `## [X.Y.Z] - YYYY-MM-DD`
  for every released version).

`./scripts/version.sh check` validates all of them and runs in CI; the release
workflow runs `check --tag "$GITHUB_REF_NAME"`, so a tag whose version differs
from `Cargo.toml` or has no changelog entry cannot publish. Git tags are
`v<version>` with no independent version of their own.

### Semantic Versioning 2.0.0

Versions are `MAJOR.MINOR.PATCH[-prerelease]`; build metadata is not part of
Koma's version (the commit SHA is reported separately by `--version`).

- **patch** — backwards-compatible bug fixes, performance work and internal
  changes. No breaking change to CLI roles, config keys, output paths, the
  agent hand-off contract or the on-disk format.
- **minor** — backwards-compatible features. While the version is `0.x`, a
  minor release may also contain a breaking change (SemVer permits this before
  `1.0.0`); call it out explicitly in `CHANGELOG.md` and in the release notes.
- **pre-release** — `-alpha.N`, `-beta.N`, `-rc.N`. Public testing only; it has
  lower precedence than the final `X.Y.Z` and must not be promoted to the
  Homebrew stable cask. Promote by releasing the final version.
- **1.0.0** — when the command-line roles, config file, capture/annotation
  output, pin/OCR behaviour and agent hand-off path have stayed stable through
  a full release cycle. From `1.0.0` onward a breaking change requires a major
  bump.

### macOS version numbers

A Koma bundle carries two version numbers, both generated by
`scripts/bundle-app.sh`:

- `CFBundleShortVersionString` — the SemVer version above, exactly. This is
  what users and the About/Homebrew metadata see.
- `CFBundleVersion` — a monotonically increasing build number. Locally it is
  `git rev-list --count HEAD`; the release workflow passes
  `GITHUB_RUN_NUMBER`. Never reuse or decrease it. It is not the marketing
  version and is not derived from it.

`KOMA_VERSION` and `KOMA_BUILD` exist for packaging experiments only. Do not
use them to ship a version that differs from `Cargo.toml`: the tag gate and
`--version` would disagree with the bundle.

### Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/):

| Prefix | Use for |
|---|---|
| `feat:` | a user-visible capability |
| `fix:` | a bug fix |
| `perf:` | a measured performance improvement |
| `docs:` | documentation, comments, README |
| `refactor:` | behaviour-preserving restructuring |
| `test:` | tests and test fixtures |
| `chore:` | tooling, dependencies, packaging, releases |

Keep commits focused. A breaking change is `feat!:`/`fix!:` or a
`BREAKING CHANGE:` footer, and it must be reflected in the version and the
changelog. The release commit is `chore(release): vX.Y.Z`.

### Standard release flow

```sh
# 1. choose the next version; updates Cargo.toml, Cargo.lock, the cask and
#    inserts a dated CHANGELOG heading below [Unreleased]
./scripts/version.sh bump minor          # or patch | major | 0.2.0

# 2. review/edit CHANGELOG.md: the Unreleased notes are now the release notes
#    for the new version; add anything missing

# 3. run the gates before committing
./scripts/version.sh check --tag v0.2.0
cargo fmt -p koma --check
cargo test --locked
cargo build --release --locked --bins
./scripts/measure-memory.sh

# 4. commit and create an annotated tag
git add -A
git commit -m "chore(release): v0.2.0"
git tag -a v0.2.0 -m "Koma v0.2.0"

# 5a. local signed + notarised build (Developer ID and Apple credentials)
CODESIGN_IDENTITY="Developer ID Application: …" \
NOTARY_PROFILE="<your-notarytool-profile>" \
./scripts/notarize.sh

# 5b. or push the tag for CI-built artefacts
git push origin main v0.2.0
```

`bump` deliberately does not commit or tag. Review the diff first. The release
workflow re-runs the tag gate before building, so never move or reuse a tag to
make a mismatched version pass; bump and tag a new version instead.

After a signed DMG exists, replace `sha256` in `packaging/homebrew/koma.rb`
with the value in `build/Koma-<version>-arm64.dmg.sha256` (the version line is
already kept in sync by `bump`).

## License

By contributing, you agree that your changes are licensed under the
[MIT License](LICENSE). Koma links NSH (Apache-2.0); distributions must keep
its license and any NOTICE file.
