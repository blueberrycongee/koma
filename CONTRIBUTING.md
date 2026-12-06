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
bash -n scripts/*.sh            # shell syntax gate (CI also runs this)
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
| `scripts/` | packaging, release automation, memory gates, icon generation |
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
workflow runs `check --tag "$GITHUB_REF_NAME"`, which also rejects an empty
`## [X.Y.Z]` section, so a tag whose version differs from `Cargo.toml` or has no
release notes cannot publish. Git tags are `v<version>` with no independent
version of their own.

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

### One-command release

Write the user-visible notes under `## [Unreleased]` first: `bump` moves that
body under the new dated `## [X.Y.Z]` heading. Then run:

```sh
# always start with a plan; no file, commit, tag or upload is touched
./scripts/release.sh minor --dry-run

# sign, notarise, staple, sync the cask checksum, commit, tag and publish
CODESIGN_IDENTITY="Developer ID Application: …" \
NOTARY_PROFILE="<your-notarytool-profile>" \
./scripts/release.sh minor --publish
```

The target is `patch`, `minor`, `major`, an exact `X.Y.Z`, or `current`
(package what `Cargo.toml` already says). `./scripts/release.sh current
--publish` publishes a version whose release commit already exists (for example
after preparing it by hand).

| Option | Effect |
|---|---|
| `--publish` | annotated tag `vX.Y.Z`, push `main` and the tag, extract the exact `## [X.Y.Z]` section as release notes, `gh release create` with the notarised DMG + `.sha256`. Refuses to overwrite an existing Release or move an existing tag. |
| `--install` | install the stapled app into `/Applications/Koma.app` and restart it after notarisation. |
| `--dry-run` | validate the branch, worktree, version, changelog and credentials; print the complete plan. It never bumps, builds, commits, tags, installs or uploads. |
| `--skip-gates` | emergency only: skip `perf-probe.sh` and `measure-memory.sh`. `cargo fmt --check` and `cargo test` still run. |

The real pipeline is fail-fast:

1. require branch `main` and a clean worktree;
2. `./scripts/version.sh bump <target>` (skipped for `current`);
3. `./scripts/version.sh check --tag "v$VERSION"`, which requires a non-empty
   `## [$VERSION]` changelog section;
4. `cargo fmt -p koma --check`, `cargo test --locked` (after the same
   one-time Vision warm-up CI uses), `cargo build --release --locked --bins`,
   then `./scripts/perf-probe.sh` and `./scripts/measure-memory.sh`;
5. `./scripts/notarize.sh`: Developer ID signature, Apple notarisation,
   stapling, `spctl` verification and the DMG + `.sha256`;
6. write the notarised DMG's SHA-256 into `packaging/homebrew/koma.rb`;
7. commit `chore(release): vX.Y.Z` if version or cask files changed;
8. only with `--publish`, tag, push and create the GitHub Release.

If the run fails before step 7, the four version files are restored to `HEAD`;
a half-release is never published. `bump` itself still does not commit or tag,
so the manual flow below remains available.

### Apple credentials

`scripts/notarize.sh` accepts either local or CI authentication; they are
interchangeable and never stored in the repository:

```sh
# local: a notarytool profile created once
xcrun notarytool store-credentials "<profile>" \
  --apple-id "…" --team-id "…" --password "<app-specific-password>"
CODESIGN_IDENTITY="Developer ID Application: …" \
NOTARY_PROFILE="<profile>" ./scripts/notarize.sh

# CI: App Store Connect API key
APPLE_API_KEY=/path/to/AuthKey_<id>.p8 \
APPLE_API_KEY_ID="<id>" \
APPLE_API_ISSUER="<issuer-uuid>" \
CODESIGN_IDENTITY="Developer ID Application: …" ./scripts/notarize.sh
```

For GitHub Actions, keep these repository secrets. The certificate and key are
base64-encoded; `APPLE_SIGNING_CERT_P12` is the exported `.p12`,
`APPLE_API_KEY_P8` is the `.p8` (raw PEM also works), and the workflow deletes
both from `$RUNNER_TEMP` and removes the temporary keychain in an `always()`
step:

| Secret | Contents |
|---|---|
| `APPLE_SIGNING_CERT_P12` | base64 of the Developer ID Application `.p12` |
| `APPLE_SIGNING_CERT_PASSWORD` | password for that `.p12` |
| `APPLE_API_KEY_P8` | base64 of `AuthKey_<id>.p8` |
| `APPLE_API_KEY_ID` | the App Store Connect key ID |
| `APPLE_API_ISSUER` | the App Store Connect issuer UUID |
| `CODESIGN_IDENTITY` | e.g. `Developer ID Application: Name (TEAMID)` |

### CI release safety

`.github/workflows/release.yml` is deliberately not a second, competing
publisher:

- A `v*` tag push runs the shell/version gates, formatting, tests, release
  build, `bundle-app.sh` and `build-dmg.sh`. With no Apple secrets it uploads
  the DMG and `.sha256` as a **workflow artifact for 14 days** and writes this
  to the step summary:
  `未配置 Apple 公证 Secrets，跳过覆盖 GitHub Release；正式公证包请使用本机 ./scripts/release.sh 发布。`
- It **never overwrites an existing GitHub Release**. If `gh release view` finds
  the tag, the existing assets and notes are preserved, even when the run has
  full Apple credentials.
- When all six Apple secrets above are configured, CI signs, notarises and
  staples the artefacts with the same `scripts/notarize.sh`, then creates the
  Release only if it does not already exist.
- `workflow_dispatch` takes an existing `tag` and a `publish_unsigned` boolean
  (default `false`). An unsigned **pre-release** is created only when that box
  is explicitly checked *and* the target Release is absent. It is never attached
  to an existing Release.
- This is what makes the local flow safe: after `./scripts/release.sh --publish`
  uploads the notarised DMG, the tag-triggered CI run finds the Release and
  leaves it alone.

The workflow re-runs the tag gate before building, so never move or reuse a tag
to make a mismatched version pass; bump and tag a new version instead.

### Manual release (fallback)

```sh
./scripts/version.sh bump minor          # or patch | major | 0.3.0
# edit CHANGELOG.md: [Unreleased] was moved under the new dated heading
./scripts/version.sh check --tag v0.3.0  # also rejects an empty section
cargo fmt -p koma --check
cargo test --locked
cargo build --release --locked --bins
./scripts/perf-probe.sh
./scripts/measure-memory.sh

CODESIGN_IDENTITY="Developer ID Application: …" \
NOTARY_PROFILE="<your-notarytool-profile>" \
./scripts/notarize.sh

# release.sh does this automatically; for a manual run, replace the cask sha256
# with build/Koma-<version>-arm64.dmg.sha256, then commit, tag and publish.
git add -A
git commit -m "chore(release): v0.3.0"
git tag -a v0.3.0 -m "Koma v0.3.0"
git push origin main v0.3.0
gh release create v0.3.0 --title "Koma 0.3.0" --notes-file <notes> \
  build/Koma-0.3.0-arm64.dmg build/Koma-0.3.0-arm64.dmg.sha256
```

`gh release create` fails if the Release already exists; do not delete or
force-overwrite a published Release to work around that. Fix the release notes
or bump to a new version instead. If `gh release create` fails after the tag is
pushed, create the Release from the existing `build/Koma-<version>-arm64.dmg`
and `.sha256`; do not rebuild, move the tag, or overwrite a Release.

`packaging/homebrew/koma.rb` must always point at the notarised DMG. The
one-command flow rewrites its `sha256` from the `.sha256` produced by
`notarize.sh`; the cask `version` is kept in sync by `scripts/version.sh bump`.

## License

By contributing, you agree that your changes are licensed under the
[MIT License](LICENSE). Koma links NSH (Apache-2.0); distributions must keep
its license and any NOTICE file.
