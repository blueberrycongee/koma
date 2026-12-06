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
# CI can use an App Store Connect API key instead of a profile. Set all three:
#
#   APPLE_API_KEY      path to the AuthKey_<id>.p8 file
#   APPLE_API_KEY_ID   the key ID (the <id> in the file name)
#   APPLE_API_ISSUER   the issuer UUID
#
# The two authentication modes are interchangeable: the same script runs
# locally with NOTARY_PROFILE and in GitHub Actions with the API key trio.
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
[ "$CODESIGN_IDENTITY" != "-" ] ||
    die "CODESIGN_IDENTITY=\"-\" is ad-hoc signing; notarisation needs a Developer ID Application certificate"

# Apple accepts either a stored notarytool profile (local development) or the
# App Store Connect API key triple (CI). The key file is temporary in CI and is
# removed by the workflow's always() cleanup step.
NOTARY_AUTH=()
if [ -n "${APPLE_API_KEY:-}" ] || [ -n "${APPLE_API_KEY_ID:-}" ] || [ -n "${APPLE_API_ISSUER:-}" ]; then
    if [ -z "${APPLE_API_KEY:-}" ] || [ -z "${APPLE_API_KEY_ID:-}" ] || [ -z "${APPLE_API_ISSUER:-}" ]; then
        die "APPLE_API_KEY, APPLE_API_KEY_ID and APPLE_API_ISSUER must be set together"
    fi
    [ -f "$APPLE_API_KEY" ] || die "APPLE_API_KEY does not point at a file: $APPLE_API_KEY"
    [ -r "$APPLE_API_KEY" ] || die "APPLE_API_KEY is not readable: $APPLE_API_KEY"
    NOTARY_AUTH=(--key "$APPLE_API_KEY" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER")
    NOTARY_MODE="App Store Connect API key $APPLE_API_KEY_ID"
elif [ -n "${NOTARY_PROFILE:-}" ]; then
    NOTARY_AUTH=(--keychain-profile "$NOTARY_PROFILE")
    NOTARY_MODE="notarytool profile '$NOTARY_PROFILE'"
else
    die "set NOTARY_PROFILE, or APPLE_API_KEY + APPLE_API_KEY_ID + APPLE_API_ISSUER"
fi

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
            "${NOTARY_AUTH[@]}" --wait >"$log" 2>&1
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
                xcrun notarytool log "$id" "${NOTARY_AUTH[@]}" || true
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

echo "==> notarization credentials: $NOTARY_MODE"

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
