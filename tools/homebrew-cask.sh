#!/usr/bin/env bash
# Writes the Homebrew cask of a GitHub release (docs/19-updates.md, "Homebrew"):
# Casks/nuvirahub.rb of our tap, github.com/nuvira-hub/homebrew-tap, which installs
# the release's signed and notarized nuvira-macos.dmg:
#   brew install --cask nuvira-hub/tap/nuvirahub
#
#   tools/homebrew-cask.sh VERSION [TAP_DIR]
#
# TAP_DIR defaults to dist/homebrew-tap; the cask lands in TAP_DIR/Casks. The
# .dmg's SHA-256 is read from the release's SHA256SUMS.txt (gh release download).
# Check it with `brew style` and `brew audit --cask nuvira-hub/tap/nuvirahub`.
set -euo pipefail
VERSION="${1:?usage: tools/homebrew-cask.sh VERSION [TAP_DIR]}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${2:-$ROOT/dist/homebrew-tap}"
REPO="nuvira-hub/nuvira"

SUMS="$(gh release download "v$VERSION" -R "$REPO" -p SHA256SUMS.txt -O -)"
SHA="$(printf '%s\n' "$SUMS" | awk '$2 == "nuvira-macos.dmg" || $2 == "*nuvira-macos.dmg" { print $1 }')"
[ -n "$SHA" ] || { echo "nuvira-macos.dmg not in the SHA256SUMS.txt of v$VERSION" >&2; exit 1; }
mkdir -p "$OUT/Casks"

# The app updates itself (from its server) when the person can write it, as in
# /Applications: auto_updates. Uninstall stops the user's unattended access agent;
# the parts for the sign-in screen (root's) are removed with Remove in the app
# first, as the caveat says. zap also deletes the ID and the settings.
cat > "$OUT/Casks/nuvirahub.rb" <<EOF
cask "nuvirahub" do
  version "$VERSION"
  sha256 "$SHA"

  url "https://github.com/$REPO/releases/download/v#{version}/nuvira-macos.dmg"
  name "NuviraHub"
  desc "Remote desktop and remote support, with your own server"
  homepage "https://nuvirahub.dev/"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true
  depends_on macos: :ventura

  app "NuviraHub.app"

  uninstall launchctl: "io.github.nuvira-hub.nuvira.agent",
            quit:      "io.github.nuvira-hub.nuvira"

  zap trash: [
    "~/Library/Application Support/nuvira",
    "~/Library/Caches/com.nuvirahub.paste",
    "~/Library/Logs/NuviraHub",
  ]

  caveats <<~EOS
    If you turned on unattended access, turn it off in NuviraHub (Remove)
    before uninstalling: it also removes the parts for the sign-in screen.
  EOS
end
EOF
echo "$OUT/Casks/nuvirahub.rb"
