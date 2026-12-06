#!/bin/bash
# Sign with a Developer ID, notarise and staple Koma.app and its DMG.
#
#   CODESIGN_IDENTITY="Developer ID Application: ..." \
#   NOTARY_PROFILE="<your-notarytool-profile>" \
#   ./scripts/notarize.sh
#
#   INSTALL_APP=1   also install the stapled app into /Applications/Koma.app
#
# Credentials are never stored in this repository:
#
#   CODESIGN_IDENTITY  Developer ID Application certificate name or SHA-1
#   NOTARY_PROFILE     profile created with
#                      `xcrun notarytool store-credentials <profile>`
#
# The script enforces the version gate first, builds and signs the Hardened
# Runtime bundle, notarises the zipped app, staples and validates it, then
# signs, notarises, staples and validates the DMG and refreshes its SHA-256.
# Every notarytool upload is retried up to three times on a transport failure;
# an Apple rejection (Invalid/Rejected) fails immediately and prints the log.
set -euo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/build/Koma.app"
VERSION="$("$ROOT/scripts/version.sh" current)"
ARCH="${KOMA_ARCH:-$(uname -m)}"
DMG="$ROOT/build/Koma-${VERSION}-${ARCH}.dmg"
CHECKSUM="$DMG.sha256"
INSTALL_APP="${INSTALL_APP:-0}"
WORK="$(mktemp -d)"

cleanup() {
    rm -rf "$WORK"
}
trap cleanup EXIT

die() {
    printf 'notarize: error: %s\n' "$*" >&2
    exit 1
}

[ -n "${CODESIGN_IDENTITY:-}" ] ||
    die "CODESIGN_IDENTITY is required (a Developer ID Application identity, never \"-\")"
[ -n "${NOTARY_PROFILE:-}" ] ||
    die "NOTARY_PROFILE is required (created by: xcrun notarytool store-credentials <profile>)"
[ "$CODESIGN_IDENTITY" != "-" ] ||
    die "CODESIGN_IDENTITY=\"-\" is ad-hoc signing; notarisation needs a Developer ID Application certificate"

case "$INSTALL_APP" in
    0 | 1) ;;
    *) die "INSTALL_APP must be 0 or 1" ;;
esac

command -v xcrun >/dev/null 2>&1 || die "xcrun is missing (install the Xcode command line tools)"
command -v codesign >/dev/null 2>&1 || die "codesign is missing"
command -v ditto >/dev/null 2>&1 || die "ditto is missing"

# Retry only what can be transient. A notarisation verdict of Invalid or
# Rejected is final, so fetch Apple's log and stop rather than uploading the
# same rejected artefact three times.
notary_submit() {
    local artifact="$1" label="$2"
    local attempt=1 status log id

    while [ "$attempt" -le 3 ]; do
        log="$WORK/notary-${label}-${attempt}.log"
        echo "==> notarize $label (attempt $attempt/3)"
        set +e
        xcrun notarytool submit "$artifact" \
            --keychain-profile "$NOTARY_PROFILE" --wait >"$log" 2>&1
        status=$?
        set -e
        cat "$log"

        if [ "$status" -eq 0 ] && grep -q "status: Accepted" "$log"; then
            return 0
        fi

        if grep -Eq "status: (Invalid|Rejected)" "$log"; then
            id="$(awk '/^ *id: / { print $2; exit }' "$log")"
            printf 'notarize: Apple rejected %s; submission log follows\n' "$label" >&2
            if [ -n "$id" ]; then
                xcrun notarytool log "$id" --keychain-profile "$NOTARY_PROFILE" || true
            fi
            return 1
        fi

        if [ "$attempt" -lt 3 ]; then
            printf 'notarize: %s upload failed (exit %s); retrying in %ss\n' \
                "$label" "$status" "$((attempt * 10))" >&2
            sleep "$((attempt * 10))"
        fi
        attempt=$((attempt + 1))
    done

    printf 'notarize: %s failed after 3 attempts\n' "$label" >&2
    return 1
}

verify_gatekeeper_app() {
    local target="$1"
    codesign --verify --deep --strict --verbose=2 "$target" ||
        die "the signature of $target does not verify"
    xcrun stapler validate "$target" ||
        die "$target has no valid stapled notarisation ticket"
    spctl -a -vvv -t exec "$target" ||
        die "Gatekeeper rejected $target"
}

verify_gatekeeper_dmg() {
    local target="$1"
    codesign --verify --strict --verbose=2 "$target" ||
        die "the signature of $target does not verify"
    xcrun stapler validate "$target" ||
        die "$target has no valid stapled notarisation ticket"
    spctl -a -vvv -t open --context context:primary-signature "$target" ||
        die "Gatekeeper rejected $target"
}

echo "==> version gate"
"$ROOT/scripts/version.sh" check

echo "==> build + Developer ID sign Koma.app ($VERSION)"
CODESIGN_IDENTITY="$CODESIGN_IDENTITY" "$ROOT/scripts/bundle-app.sh"
[ -d "$APP" ] || die "bundle-app.sh did not produce $APP"

echo "==> zip and notarize the app"
ZIP="$WORK/Koma-${VERSION}.zip"
ditto -c -k --keepParent "$APP" "$ZIP"
notary_submit "$ZIP" "app" || die "Apple did not accept the app"

echo "==> staple and verify the app"
xcrun stapler staple "$APP"
verify_gatekeeper_app "$APP"

if [ "$INSTALL_APP" -eq 1 ]; then
    echo "==> install /Applications/Koma.app"
    rm -rf /Applications/Koma.app
    ditto "$APP" /Applications/Koma.app
    verify_gatekeeper_app /Applications/Koma.app
fi

echo "==> build the DMG from the notarized app"
KOMA_VERSION="$VERSION" KOMA_ARCH="$ARCH" KOMA_SKIP_BUNDLE=1 \
    "$ROOT/scripts/build-dmg.sh"
[ -f "$DMG" ] || die "build-dmg.sh did not produce $DMG"

echo "==> sign the DMG"
codesign --force --timestamp --sign "$CODESIGN_IDENTITY" "$DMG"

echo "==> notarize the DMG"
notary_submit "$DMG" "dmg" || die "Apple did not accept the DMG"

echo "==> staple and verify the DMG"
xcrun stapler staple "$DMG"
verify_gatekeeper_dmg "$DMG"

echo "==> refresh the SHA-256 after signing and stapling"
(cd "$ROOT/build" && shasum -a 256 "$(basename "$DMG")" > "$(basename "$CHECKSUM")")
cat "$CHECKSUM"

echo
echo "app:      $APP"
echo "dmg:      $DMG ($(du -h "$DMG" | awk '{ print $1 }'))"
echo "checksum: $CHECKSUM"
BUILD="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$APP/Contents/Info.plist")"
echo "version:  $VERSION (build $BUILD)"
if [ "$INSTALL_APP" -eq 1 ]; then
    echo "installed: /Applications/Koma.app"
fi
