#!/bin/bash
# Builds a minimal Koma.app around the two release binaries:
# `koma` (resident launcher) and `koma-helper` (on-demand work), LSUIElement
# (no Dock icon), stripped and ad-hoc signed.
#
#   scripts/bundle-app.sh [output-dir]
#
# Both executables live in Contents/MacOS. The launcher finds its helper as
# a sibling, and TCC sees one app bundle (and one Info.plist) for both: the
# helper is spawned by the launcher, inside the bundle, and runs under the
# bundle's identity. An ad-hoc signature has a new cdhash on every build,
# so macOS treats each build as a new app and asks again; a Developer ID
# signature keeps the grant across rebuilds.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$ROOT/build}"
APP="$OUT/Koma.app"
BIN="$ROOT/target/release/koma"
HELPER="$ROOT/target/release/koma-helper"

if [ "${KOMA_SKIP_BUILD:-0}" != "1" ]; then
    echo "==> cargo build --release"
    (cd "$ROOT" && cargo build --release --bins)
fi

for file in "$BIN" "$HELPER"; do
    if [ ! -x "$file" ]; then
        echo "missing $file (cargo build --release --bins first)" >&2
        exit 2
    fi
done

echo "==> $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/koma"
cp "$HELPER" "$APP/Contents/MacOS/koma-helper"
chmod +x "$APP/Contents/MacOS/koma" "$APP/Contents/MacOS/koma-helper"

# Cargo's `strip = "symbols"` cannot run here: the rust-objcopy shipped in
# this toolchain aborts on a missing libLLVM.dylib. Xcode's strip is on every
# macOS and removes the same local symbols, keeping the dynamic symbol table
# the ObjC runtime needs. Strip before signing, or the signature breaks.
if [ "${KOMA_SKIP_STRIP:-0}" != "1" ]; then
    echo "==> strip -x"
    strip -x "$APP/Contents/MacOS/koma" "$APP/Contents/MacOS/koma-helper"
fi

cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>Koma</string>
    <key>CFBundleExecutable</key>
    <string>koma</string>
    <key>CFBundleIdentifier</key>
    <string>com.blueberrycongee.koma</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Koma</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <key>NSScreenCaptureUsageDescription</key>
    <string>koma 仅在按下截图快捷键时读取屏幕，图像只留在本机。</string>
    <!-- A menu-bar app: no Dock icon, no app switcher entry. -->
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSHumanReadableCopyright</key>
    <string>MIT. Built with NSH.</string>
</dict>
</plist>
PLIST

# Sign each nested executable first, then the bundle with one ad-hoc
# identity. Both binaries are covered by the bundle signature; signing the
# helper explicitly keeps codesign's nested-code rule satisfied.
codesign --force --sign - --timestamp=none "$APP/Contents/MacOS/koma-helper" >/dev/null
codesign --force --sign - --timestamp=none "$APP/Contents/MacOS/koma" >/dev/null
codesign --force --sign - --timestamp=none --identifier com.blueberrycongee.koma "$APP" >/dev/null
codesign --verify --strict --verbose=2 "$APP" 2>&1 | tail -3

echo
echo "bundle: $APP ($(du -sh "$APP" | awk '{print $1}'))"
echo "launcher: $(stat -f '%z' "$APP/Contents/MacOS/koma" | awk '{printf "%.2f MiB", $1/1048576}')  ($APP/Contents/MacOS/koma)"
echo "helper:   $(stat -f '%z' "$APP/Contents/MacOS/koma-helper" | awk '{printf "%.2f MiB", $1/1048576}')  ($APP/Contents/MacOS/koma-helper)"
echo "run:    open -a \"$APP\"                 # resident launcher"
echo "        \"$APP/Contents/MacOS/koma\" --capture --headless   # forwarded to koma-helper"
echo "        \"$APP/Contents/MacOS/koma-helper\" --tcc-probe /tmp/koma/tcc.txt"
