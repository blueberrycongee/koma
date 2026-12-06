# Homebrew Cask template for Koma.
#
# Before submitting to homebrew/cask (or a personal tap), replace the
# placeholders with the release values:
#
#   VERSION  the tag without the leading "v" (e.g. 0.1.0)
#   SHA256   shasum -a 256 build/Koma-<version>-arm64.dmg
#
# The release workflow publishes Koma-<version>-arm64.dmg and its .sha256
# beside the tagged GitHub Release.
cask "koma" do
  version "0.3.0"
  sha256 "7e9e081747596b33bbeb7b79209d310c228f97e31dacde256b7c31342a81280a"

  url "https://github.com/blueberrycongee/koma/releases/download/v#{version}/Koma-#{version}-arm64.dmg"
  name "Koma"
  desc "Ultra-low-memory native screenshot, annotation, pin and OCR tool"
  homepage "https://github.com/blueberrycongee/koma"

  # The current release artefacts are built on Apple silicon. Add an
  # on_intel block with a x86_64 DMG when an Intel build is published.
  depends_on arch: :arm64
  depends_on macos: ">= :sonoma"

  app "Koma.app"

  zap trash: [
    "~/Library/Preferences/com.blueberrycongee.koma.plist",
    "~/Library/Saved Application State/com.blueberrycongee.koma.savedState",
    "~/Library/Caches/com.blueberrycongee.koma",
    # Koma's hand-off screenshots live in /tmp/koma by design.
    "/tmp/koma",
  ]
end
