#!/bin/bash
# The one-command local release: bump, gate, sign, notarise, staple, refresh the
# Homebrew cask checksum, commit, and (with --publish) tag and publish.
#
#   CODESIGN_IDENTITY="Developer ID Application: ..." \
#   NOTARY_PROFILE="<your-notarytool-profile>" \
#   ./scripts/release.sh 0.3.0 --publish
#
#   ./scripts/release.sh minor --dry-run
#
# Target (required):
#   patch | minor | major   run scripts/version.sh bump <target>
#   X.Y.Z                   bump to that exact SemVer version
#   current                 package the version already in Cargo.toml
#
# Options:
#   --publish      after the notarised DMG exists: create the annotated tag,
#                  push main and the tag, extract the matching CHANGELOG section
#                  and run `gh release create`. Never overwrites a release.
#   --install      install the stapled app into /Applications and restart it.
#   --dry-run      validate and print the complete plan; never bump, build,
#                  commit, tag, install or upload anything.
#   --skip-gates   skip only the slow perf-probe.sh and measure-memory.sh gates;
#                  cargo fmt --check and cargo test always run.
#
# Apple credentials (never committed):
#   CODESIGN_IDENTITY plus either
#     NOTARY_PROFILE, or
#     APPLE_API_KEY + APPLE_API_KEY_ID + APPLE_API_ISSUER (CI-style .p8 key).
#
# The script stops at the first failure. If it fails before the release commit,
# the four version files are restored to HEAD; no half-release is published.
set -Eeuo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION_SH="$ROOT/scripts/version.sh"
NOTARIZE="$ROOT/scripts/notarize.sh"
CHANGELOG="$ROOT/CHANGELOG.md"
CASK="$ROOT/packaging/homebrew/koma.rb"
VERSION_FILES=(Cargo.toml Cargo.lock packaging/homebrew/koma.rb CHANGELOG.md)

TARGET=""
PUBLISH=0
INSTALL=0
DRY_RUN=0
SKIP_GATES=0

CURRENT=""
VERSION=""
TAG=""
TOUCHED=0
COMMITTED=0
WORK=""

cleanup() {
    local status=$?
    if [ "$status" -ne 0 ] && [ "$DRY_RUN" -ne 1 ] &&
        [ "$COMMITTED" -ne 1 ] && [ "$TOUCHED" -eq 1 ]; then
        git -C "$ROOT" restore --source=HEAD --staged --worktree -- \
            "${VERSION_FILES[@]}" >/dev/null 2>&1 || true
        printf 'release: failed before the release commit; restored %s\n' \
            "${VERSION_FILES[*]}" >&2
    fi
    [ -z "$WORK" ] || rm -rf "$WORK"
    exit "$status"
}
trap cleanup EXIT

step() { printf '\n==> %s\n' "$*"; }
note() { printf 'release: %s\n' "$*"; }
warn() { printf 'release: warning: %s\n' "$*" >&2; }
die() {
    printf 'release: error: %s\n' "$*" >&2
    exit 1
}

usage() {
    cat <<'USAGE'
usage: scripts/release.sh <patch|minor|major|X.Y.Z|current> [options]

target:
  patch | minor | major   bump with scripts/version.sh and release
  X.Y.Z                   bump to this exact version and release
  current                 release the current Cargo.toml version as-is

options:
  --publish      tag, push main + tag, and create the GitHub Release
  --install      install the stapled app into /Applications and restart it
  --dry-run      print the full plan without changing or uploading anything
  --skip-gates   skip perf-probe.sh and measure-memory.sh (fmt/test still run)
  -h, --help     show this help

credentials:
  CODESIGN_IDENTITY plus NOTARY_PROFILE, or the
  APPLE_API_KEY + APPLE_API_KEY_ID + APPLE_API_ISSUER .p8 trio.

examples:
  CODESIGN_IDENTITY=... NOTARY_PROFILE=... ./scripts/release.sh 0.3.0 --publish
  ./scripts/release.sh minor --dry-run
  ./scripts/release.sh current --install
USAGE
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --publish) PUBLISH=1 ;;
        --install) INSTALL=1 ;;
        --dry-run | -n) DRY_RUN=1 ;;
        --skip-gates) SKIP_GATES=1 ;;
        -h | --help) usage; exit 0 ;;
        --)
            shift
            [ "$#" -eq 1 ] && [ -z "$TARGET" ] || die "-- must be followed by exactly one target"
            TARGET="$1"
            ;;
        -*) die "unknown option '$1' (see --help)" ;;
        *)
            [ -z "$TARGET" ] || die "only one target may be given (got '$TARGET' and '$1')"
            TARGET="$1"
            ;;
    esac
    shift
done

[ -n "$TARGET" ] || {
    usage >&2
    exit 2
}

# The same non-blank body rule as version.sh's tag gate. `### Added` alone is
# not release notes; at least one prose line or list item must follow it.
changelog_has_notes() {
    awk -v v="$1" '
        $0 == "## [" v "]" || index($0, "## [" v "] ") == 1 { inside = 1; next }
        inside && /^## / { exit }
        inside && /^###/ { next }
        inside && NF > 0 { found = 1; exit }
        END { exit found ? 0 : 1 }
    ' "$CHANGELOG"
}

write_cask_sha256() {
    local sha="$1" temp
    temp="$(mktemp "${CASK}.XXXXXX")"
    if ! awk -v s="$sha" '
        !replaced && /^[[:space:]]*sha256[[:space:]]+"/ {
            match($0, /^[[:space:]]*/)
            print substr($0, 1, RLENGTH) "sha256 \"" s "\""
            replaced = 1
            next
        }
        { print }
        END { if (!replaced) exit 3 }
    ' "$CASK" >"$temp"; then
        rm -f "$temp"
        die "could not find the sha256 line in $CASK"
    fi
    chmod "$(stat -f '%Lp' "$CASK" 2>/dev/null || stat -c '%a' "$CASK")" "$temp"
    mv "$temp" "$CASK"
}

cask_sha256() {
    awk '
        !found && /^[[:space:]]*sha256[[:space:]]+"/ {
            if (match($0, /"[^"]*"/)) {
                print substr($0, RSTART + 1, RLENGTH - 2)
                found = 1
                exit
            }
        }
    ' "$CASK"
}

release_notes() {
    local destination="$1"
    awk -v v="$VERSION" '
        $0 == "## [" v "]" || index($0, "## [" v "] ") == 1 { inside = 1; next }
        inside && /^## / { exit }
        inside { print }
    ' "$CHANGELOG" |
        awk '
            NF {
                while (blank > 0) { print ""; blank-- }
                print
                next
            }
            { blank++ }
        ' >"$destination"
}

credential_mode() {
    if [ -n "${APPLE_API_KEY:-}" ] || [ -n "${APPLE_API_KEY_ID:-}" ] || [ -n "${APPLE_API_ISSUER:-}" ]; then
        if [ -n "${APPLE_API_KEY:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ]; then
            printf 'App Store Connect API key (.p8)\n'
        else
            printf 'incomplete App Store Connect API key trio\n'
        fi
    elif [ -n "${NOTARY_PROFILE:-}" ]; then
        printf 'notarytool profile\n'
    else
        printf 'not configured\n'
    fi
}

check_credentials() {
    [ -n "${CODESIGN_IDENTITY:-}" ] ||
        die "CODESIGN_IDENTITY is required (a Developer ID Application identity)"
    [ "${CODESIGN_IDENTITY}" != "-" ] ||
        die "CODESIGN_IDENTITY=\"-\" is ad-hoc signing; a release needs Developer ID"

    if [ -n "${APPLE_API_KEY:-}" ] || [ -n "${APPLE_API_KEY_ID:-}" ] || [ -n "${APPLE_API_ISSUER:-}" ]; then
        [ -n "${APPLE_API_KEY:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER:-}" ] ||
            die "APPLE_API_KEY, APPLE_API_KEY_ID and APPLE_API_ISSUER must be set together"
        [ -f "$APPLE_API_KEY" ] && [ -r "$APPLE_API_KEY" ] ||
            die "APPLE_API_KEY is not a readable file: $APPLE_API_KEY"
    elif [ -n "${NOTARY_PROFILE:-}" ]; then
        :
    else
        die "set NOTARY_PROFILE, or APPLE_API_KEY + APPLE_API_KEY_ID + APPLE_API_ISSUER"
    fi
}

head_sha() {
    git -C "$ROOT" rev-parse HEAD
}

# Reuse an existing tag only when it already points at HEAD (for example after
# a failed `gh release create`). Never move or overwrite a tag.
check_local_tag() {
    local sha
    sha="$(git -C "$ROOT" rev-parse -q --verify "refs/tags/${TAG}^{commit}" 2>/dev/null || true)"
    [ -z "$sha" ] && return 1
    [ "$sha" = "$(head_sha)" ] ||
        die "tag $TAG already exists at $sha, not HEAD; refusing to move it"
    note "tag $TAG already points at HEAD; reusing it"
    return 0
}

check_remote_tag() {
    local listing peeled plain
    listing="$(git -C "$ROOT" ls-remote --tags origin "refs/tags/$TAG" 2>/dev/null || true)"
    [ -n "$listing" ] || return 1
    peeled="$(printf '%s\n' "$listing" | awk '$2 ~ /\^\{\}$/ { print $1; exit }')"
    plain="$(printf '%s\n' "$listing" | awk '{ print $1; exit }')"
    [ -n "$peeled" ] && plain="$peeled"
    [ "$plain" = "$(head_sha)" ] ||
        die "remote tag $TAG exists at $plain, not HEAD; refusing to move it"
    note "remote tag $TAG already points at HEAD; not pushing it again"
    return 0
}

# ---------------------------------------------------------------------------
# Validate arguments, branch, worktree, version and CHANGELOG before anything
# is written. A dry run stops after the plan.
# ---------------------------------------------------------------------------

step "preflight"
for tool in git cargo xcrun codesign ditto shasum; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        [ "$DRY_RUN" -eq 1 ] && warn "missing '$tool'; a real run would stop here" ||
            die "missing '$tool'"
    fi
done
[ -f "$CASK" ] || die "missing $CASK"
[ -f "$CHANGELOG" ] || die "missing $CHANGELOG"

CURRENT="$("$VERSION_SH" current)"
case "$TARGET" in
    current) VERSION="$CURRENT" ;;
    *) VERSION="$("$VERSION_SH" next "$TARGET")" ;;
esac
TAG="v$VERSION"

branch="$(git -C "$ROOT" branch --show-current)"
if [ "$branch" != "main" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        warn "current branch is '${branch:-detached HEAD}', not main; a real run would stop here"
    else
        die "releases must be cut from main (current branch: '${branch:-detached HEAD}')"
    fi
fi

dirty="$(git -C "$ROOT" status --porcelain)"
if [ -n "$dirty" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        warn "worktree is not clean; a real run would stop here"
    else
        die "worktree is not clean; commit or stash changes before releasing"
    fi
fi

if [ "$DRY_RUN" -eq 1 ]; then
    if [ "$TARGET" = "current" ]; then
        "$VERSION_SH" check --tag "$TAG"
    else
        "$VERSION_SH" check
        if changelog_has_notes "$VERSION"; then
            note "CHANGELOG.md already has a non-empty '## [$VERSION]' section"
        elif changelog_has_notes "Unreleased"; then
            note "bump will move the [Unreleased] notes under '## [$VERSION]'"
        else
            warn "CHANGELOG.md [Unreleased] is empty; the real bump would create an empty '## [$VERSION]' section and fail the tag gate"
        fi
    fi

    if [ "$PUBLISH" -eq 1 ] && ! command -v gh >/dev/null 2>&1; then
        warn "gh is not installed; a real --publish run would stop here"
    fi
    case "$(credential_mode)" in
        "not configured" | incomplete*)
            warn "Apple signing/notarisation credentials are not configured; a real run would stop at preflight"
            ;;
    esac
    if [ "$INSTALL" -eq 1 ]; then
        note "the stapled app will be installed into /Applications/Koma.app and restarted"
    fi

    step "dry run — nothing will be changed"
    cat <<PLAN
  repository: $ROOT
  branch:     ${branch:-detached HEAD} (required: main)
  worktree:   $(if [ -z "$dirty" ]; then echo clean; else echo dirty; fi)
  current:    $CURRENT
  target:     $VERSION ($TARGET)
  tag:        $TAG
  gates:      $(if [ "$SKIP_GATES" -eq 1 ]; then echo "fmt + test only (--skip-gates)"; else echo "fmt, test, perf-probe, measure-memory"; fi)
  signing:    $(credential_mode)
  publish:    $(if [ "$PUBLISH" -eq 1 ]; then echo yes; else echo "no (commit only)"; fi)
  install:    $(if [ "$INSTALL" -eq 1 ]; then echo yes; else echo no; fi)

  plan
  1. verify main and a clean worktree
  2. $(if [ "$TARGET" = "current" ]; then echo "keep the current version $VERSION"; else echo "scripts/version.sh bump $TARGET"; fi)
  3. scripts/version.sh check --tag $TAG
  4. cd $ROOT
     cargo fmt -p koma --check
     cargo test --locked            # after the one-time Vision warm-up
     cargo build --release --locked --bins
$(if [ "$SKIP_GATES" -eq 1 ]; then
    echo "./scripts/perf-probe.sh          # SKIPPED (--skip-gates)"
    echo "./scripts/measure-memory.sh      # SKIPPED (--skip-gates)"
else
    echo "./scripts/perf-probe.sh"
    echo "./scripts/measure-memory.sh"
fi | sed 's/^/     /')
  5. CODESIGN_IDENTITY=... <NOTARY_PROFILE | APPLE_API_KEY trio> \\
       INSTALL_APP=$(if [ "$INSTALL" -eq 1 ]; then echo 1; else echo 0; fi) KOMA_SKIP_BUILD=1 ./scripts/notarize.sh
  6. write the notarised DMG's SHA-256 into packaging/homebrew/koma.rb
  7. git add ${VERSION_FILES[*]} && git commit -m "chore(release): v$VERSION" (only if changed)
  8. $(if [ "$PUBLISH" -eq 1 ]; then echo "git tag -a $TAG -m \"Koma $TAG\"; git push origin main; git push origin $TAG;"; echo "     extract the '## [$VERSION]' CHANGELOG section"; echo "     gh release create $TAG build/Koma-$VERSION-<arch>.dmg ... (refuses if the Release exists)"; else echo "stop after the release commit (no tag, push or upload)"; fi)

  A real run stops at the first failure and restores the version files if it
  fails before the release commit. It never overwrites an existing GitHub
  Release or moves an existing tag.
PLAN
    exit 0
fi

check_credentials

if [ "$PUBLISH" -eq 1 ]; then
    command -v gh >/dev/null 2>&1 || die "gh is required for --publish"
    gh auth status >/dev/null 2>&1 ||
        die "gh is not authenticated; run 'gh auth login' first"
    if gh release view "$TAG" >/dev/null 2>&1; then
        die "GitHub Release $TAG already exists; refusing to overwrite it"
    fi
fi

WORK="$(mktemp -d)"

# ---------------------------------------------------------------------------
# 1. Version bump and tag-consistency gate.
# ---------------------------------------------------------------------------

if [ "$TARGET" != "current" ]; then
    step "bump to $VERSION"
    TOUCHED=1
    "$VERSION_SH" bump "$TARGET"
    [ "$("$VERSION_SH" current)" = "$VERSION" ] ||
        die "version.sh bump produced '$("$VERSION_SH" current)', expected $VERSION"
else
    step "release the current version $VERSION"
fi

step "version gate: $TAG"
"$VERSION_SH" check --tag "$TAG"

# ---------------------------------------------------------------------------
# 2. Quality gates. fmt and test are non-negotiable; --skip-gates removes only
#    the two slow measurement scripts.
# ---------------------------------------------------------------------------

step "quality gates"
cd "$ROOT"
printf '+ cargo fmt -p koma --check\n'
cargo fmt -p koma --check
# A fresh build's first Vision call compiles the model (13.5–25 s) while the
# end-to-end test asserts a 10 s warm budget; warm it exactly as CI does.
printf '+ cargo test --locked ocr::tests::vision_reads_rendered_chinese_and_english_offline || true\n'
cargo test --locked \
    ocr::tests::vision_reads_rendered_chinese_and_english_offline || true
printf '+ cargo test --locked\n'
cargo test --locked
printf '+ cargo build --release --locked --bins\n'
cargo build --release --locked --bins

if [ "$SKIP_GATES" -eq 1 ]; then
    warn "--skip-gates: skipping scripts/perf-probe.sh and scripts/measure-memory.sh"
else
    printf '+ ./scripts/perf-probe.sh\n'
    ./scripts/perf-probe.sh
    printf '+ ./scripts/measure-memory.sh\n'
    ./scripts/measure-memory.sh
fi

# ---------------------------------------------------------------------------
# 3. Sign, notarise, staple and produce the DMG + SHA-256.
# ---------------------------------------------------------------------------

step "sign, notarise and staple Koma $VERSION"
printf '+ CODESIGN_IDENTITY=... INSTALL_APP=%s KOMA_SKIP_BUILD=1 ./scripts/notarize.sh\n' \
    "$INSTALL"
INSTALL_APP="$INSTALL" KOMA_SKIP_BUILD=1 "$NOTARIZE"

ARCH="${KOMA_ARCH:-$(uname -m)}"
DMG="$ROOT/build/Koma-${VERSION}-${ARCH}.dmg"
CHECKSUM="$DMG.sha256"
[ -f "$DMG" ] || die "notarize.sh did not produce $DMG"
[ -f "$CHECKSUM" ] || die "notarize.sh did not produce $CHECKSUM"

if [ "$INSTALL" -eq 1 ]; then
    step "restart the installed app"
    pkill -x koma >/dev/null 2>&1 || true
    sleep 0.3
    open /Applications/Koma.app || die "could not restart /Applications/Koma.app"
fi

# ---------------------------------------------------------------------------
# 4. Keep the Homebrew cask's checksum identical to the notarised DMG.
# ---------------------------------------------------------------------------

step "sync the Homebrew cask checksum"
SHA="$(awk 'NR == 1 { print $1 }' "$CHECKSUM")"
printf '%s\n' "$SHA" | grep -Eq '^[0-9a-f]{64}$' ||
    die "unexpected checksum in $CHECKSUM"
[ "$SHA" = "$(shasum -a 256 "$DMG" | awk '{ print $1 }')" ] ||
    die "the checksum does not match $DMG"
TOUCHED=1
write_cask_sha256 "$SHA"
[ "$(cask_sha256)" = "$SHA" ] ||
    die "packaging/homebrew/koma.rb still has the wrong sha256"
printf 'packaging/homebrew/koma.rb: version %s, sha256 %s\n' "$VERSION" "$SHA"
cat "$CHECKSUM"

# ---------------------------------------------------------------------------
# 5. Commit the release metadata. Tagging happens only under --publish.
# ---------------------------------------------------------------------------

step "commit release metadata"
git -C "$ROOT" add -- "${VERSION_FILES[@]}"
if git -C "$ROOT" diff --cached --quiet; then
    note "no version or cask changes to commit"
else
    git -C "$ROOT" commit -m "chore(release): v$VERSION"
fi
COMMITTED=1

if [ "$PUBLISH" -eq 0 ]; then
    step "done — not published"
    echo "release commit: $VERSION"
    echo "dmg:            $DMG"
    echo "checksum:       $CHECKSUM"
    echo
    echo "to publish later, rerun with --publish once the worktree is clean:"
    echo "  ./scripts/release.sh current --publish"
    exit 0
fi

# ---------------------------------------------------------------------------
# 6. Publish: annotated tag, main + tag push, CHANGELOG notes, gh release.
#    An existing tag at HEAD may be reused; an existing Release never is.
# ---------------------------------------------------------------------------

step "publish $TAG"
if gh release view "$TAG" >/dev/null 2>&1; then
    die "GitHub Release $TAG already exists; refusing to overwrite it"
fi

if ! check_local_tag; then
    git -C "$ROOT" tag -a "$TAG" -m "Koma $TAG"
fi

release_notes "$WORK/release-notes.md"
[ -s "$WORK/release-notes.md" ] ||
    die "CHANGELOG.md has no non-empty '## [$VERSION]' section for the release notes"

git -C "$ROOT" push origin main
if ! check_remote_tag; then
    git -C "$ROOT" push origin "$TAG"
fi

release_args=(--title "Koma $VERSION" --notes-file "$WORK/release-notes.md" --verify-tag)
case "$VERSION" in
    *-*) release_args+=(--prerelease) ;;
esac

printf '+ gh release create %s --title %q --notes-file ... --verify-tag %s %s\n' \
    "$TAG" "Koma $VERSION" "$DMG" "$CHECKSUM"
gh release create "$TAG" "${release_args[@]}" "$DMG" "$CHECKSUM"

step "published $TAG"
url="$(gh release view "$TAG" --json url --jq .url 2>/dev/null || true)"
echo "release:  ${url:-$TAG}"
echo "dmg:      $DMG"
echo "checksum: $CHECKSUM"
