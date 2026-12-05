#!/bin/bash
# Build Koma.app around the two release binaries:
# `koma` (resident launcher) and `koma-helper` (on-demand work), LSUIElement
# (no Dock icon), the Koma icon, complete Info.plist metadata, stripped
# Mach-Os, a dSYM beside the bundle and a signature that defaults to ad-hoc.
#
#   scripts/bundle-app.sh [output-dir]
#
# Both executables live in Contents/MacOS. The launcher finds its helper as
# a sibling, and TCC sees one app bundle (and one Info.plist) for both: the
# helper is spawned by the launcher, inside the bundle, and runs under the
# bundle's identity.
#
# Environment:
#   KOMA_VERSION          override CFBundleShortVersionString (default: Cargo.toml)
#   KOMA_BUILD            override CFBundleVersion (default: git commit count)
#   KOMA_BUNDLE_ID        override CFBundleIdentifier
#   CODESIGN_IDENTITY     "-" for ad-hoc (default) or a Developer ID identity
#   KOMA_SKIP_BUILD=1     reuse target/release/koma and koma-helper
#   KOMA_SKIP_STRIP=1     keep local symbols (debugging a packaged build)
#
# TCC: Screen Recording is granted to the app bundle's code identity. An
# ad-hoc signature has a new cdhash on every build, so macOS treats each
# build as a new app and asks again; a Developer ID signature keeps the
# grant across rebuilds.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$ROOT/build}"
APP="$OUT/Koma.app"
BIN="$ROOT/target/release/koma"
HELPER="$ROOT/target/release/koma-helper"
ICON="$ROOT/assets/Koma.icns"
PLIST="$APP/Contents/Info.plist"

VERSION="${KOMA_VERSION:-$(awk -F'"' '/^version = / { print $2; exit }' "$ROOT/Cargo.toml")}"
BUILD="${KOMA_BUILD:-$(git -C "$ROOT" rev-list --count HEAD 2>/dev/null || echo 1)}"
BUNDLE_ID="${KOMA_BUNDLE_ID:-com.blueberrycongee.koma}"
IDENTITY="${CODESIGN_IDENTITY:--}"

if [ -z "$VERSION" ]; then
    echo "could not read the package version from Cargo.toml" >&2
    exit 2
fi

if [ ! -f "$ICON" ]; then
    echo "missing $ICON" >&2
    echo "run: python3 scripts/generate-icons.py" >&2
    exit 2
fi

if [ "${KOMA_SKIP_BUILD:-0}" != "1" ]; then
    echo "==> cargo build --release --bins"
    (cd "$ROOT" && cargo build --release --bins)
fi

for file in "$BIN" "$HELPER"; do
    if [ ! -x "$file" ]; then
        echo "missing $file (cargo build --release --bins first)" >&2
        exit 2
    fi
done

echo "==> $APP (Koma $VERSION, build $BUILD, $IDENTITY)"
rm -rf "$APP" "$APP.dSYM"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN" "$APP/Contents/MacOS/koma"
cp "$HELPER" "$APP/Contents/MacOS/koma-helper"
chmod +x "$APP/Contents/MacOS/koma" "$APP/Contents/MacOS/koma-helper"

# Keep symbols out of both shipped Mach-Os but preserve them beside the
# bundle for crash triage. (`Cargo.toml` cannot set `strip = true`: this
# machine's rust-objcopy cannot load libLLVM.dylib, so packaging does it with
# Apple's tools after the link.)
if [ "${KOMA_SKIP_STRIP:-0}" != "1" ]; then
    if command -v dsymutil >/dev/null 2>&1; then
        echo "==> dsymutil"
        dsymutil "$APP/Contents/MacOS/koma" -o "$APP.dSYM/koma.dSYM" >/dev/null 2>&1 || true
        dsymutil "$APP/Contents/MacOS/koma-helper" -o "$APP.dSYM/koma-helper.dSYM" >/dev/null 2>&1 || true
    fi
    # Strip before signing, or the signature breaks. Xcode's strip removes
    # the local symbols and keeps the dynamic symbol table the ObjC runtime
    # needs.
    echo "==> strip -x"
    strip -x "$APP/Contents/MacOS/koma" "$APP/Contents/MacOS/koma-helper"
fi

cp "$ICON" "$APP/Contents/Resources/Koma.icns"
cp "$ROOT/assets/menubar-template.png" "$APP/Contents/Resources/"
cp "$ROOT/assets/menubar-template@2x.png" "$APP/Contents/Resources/"
cp "$ROOT/LICENSE" "$APP/Contents/Resources/LICENSE"
printf 'APPL????' > "$APP/Contents/PkgInfo"

# `cat` rather than a quoted heredoc: the metadata below is generated.
cat > "$PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleLocalizations</key>
    <array>
        <string>en</string>
        <string>zh_CN</string>
    </array>
    <key>CFBundleDisplayName</key>
    <string>Koma</string>
    <key>CFBundleExecutable</key>
    <string>koma</string>
    <key>CFBundleIconFile</key>
    <string>Koma.icns</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Koma</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <!-- A menu-bar app: no Dock icon, no app switcher entry. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © blueberrycongee. MIT License.</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <!-- Shown by the first ScreenCaptureKit request. Koma only captures the
         region the user selects, locally, and never uploads a frame. -->
    <key>NSScreenCaptureUsageDescription</key>
    <string>Koma captures only the screen region you select. Frames are processed locally on this Mac and are never uploaded.</string>
</dict>
</plist>
PLIST

plutil -lint "$PLIST" >/dev/null

# A quarantine-free bundle is what a fresh `codesign` run expects.
xattr -cr "$APP" 2>/dev/null || true

echo "==> codesign ($IDENTITY)"
# Sign each nested executable first, then the bundle with one ad-hoc
# identity. Both binaries are covered by the bundle signature; signing the
# helper explicitly keeps codesign's nested-code rule satisfied.
if [ "$IDENTITY" = "-" ]; then
    codesign --force --sign - --timestamp=none --identifier "$BUNDLE_ID" \
        "$APP/Contents/MacOS/koma-helper" >/dev/null
    codesign --force --sign - --timestamp=none --identifier "$BUNDLE_ID" \
        "$APP/Contents/MacOS/koma" >/dev/null
    codesign --force --sign - --timestamp=none --identifier "$BUNDLE_ID" \
        "$APP" >/dev/null
else
    codesign --force --options runtime --timestamp --identifier "$BUNDLE_ID" \
        --sign "$IDENTITY" "$APP/Contents/MacOS/koma-helper" >/dev/null
    codesign --force --options runtime --timestamp --identifier "$BUNDLE_ID" \
        --sign "$IDENTITY" "$APP/Contents/MacOS/koma" >/dev/null
    codesign --force --options runtime --timestamp --identifier "$BUNDLE_ID" \
        --sign "$IDENTITY" "$APP" >/dev/null
fi
codesign --verify --strict --verbose=2 "$APP" 2>&1 | tail -3
# Both Mach-Os carry a valid signature of their own inside the bundle.
codesign --verify --strict "$APP/Contents/MacOS/koma"
codesign --verify --strict "$APP/Contents/MacOS/koma-helper"

echo
echo "bundle:   $APP ($(du -sh "$APP" | awk '{print $1}'))"
echo "version:  $VERSION ($BUILD)"
echo "launcher: $(stat -f '%z' "$APP/Contents/MacOS/koma" | awk '{printf "%.2f MiB", $1/1048576}')  ($APP/Contents/MacOS/koma)"
echo "helper:   $(stat -f '%z' "$APP/Contents/MacOS/koma-helper" | awk '{printf "%.2f MiB", $1/1048576}')  ($APP/Contents/MacOS/koma-helper)"
echo "icon:     $(stat -f '%z' "$APP/Contents/Resources/Koma.icns" | awk '{printf "%.0f KiB", $1/1024}')"
echo "run:      open -a \"$APP\"                 # resident launcher"
echo "          \"$APP/Contents/MacOS/koma\" --capture --headless   # forwarded to koma-helper"
echo "          \"$APP/Contents/MacOS/koma-helper\" --tcc-probe /tmp/koma/tcc.txt"
