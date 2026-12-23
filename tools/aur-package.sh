#!/usr/bin/env bash
# Writes the AUR package of a GitHub release (docs/19-updates.md, "AUR"):
# nuvirahub-bin, built from the release's nuvira-linux-x64.deb (the same files,
# repacked by makepkg), without the automatic update timer of the .deb: on Arch
# pacman updates NuviraHub, and the program in /usr/bin, not installed by dpkg or
# rpm, does not update itself.
#
#   tools/aur-package.sh VERSION [OUT_DIR]
#
# OUT_DIR defaults to dist/aur; it gets PKGBUILD, nuvirahub-bin.install and
# .SRCINFO, the files of the AUR git repository (ssh://aur@aur.archlinux.org/nuvirahub-bin.git).
# The .deb's SHA-256 is read from the release's SHA256SUMS.txt (gh release download).
# Check them in an Arch container: `makepkg -si`, `namcap PKGBUILD *.pkg.tar.zst`.
set -euo pipefail
VERSION="${1:?usage: tools/aur-package.sh VERSION [OUT_DIR]}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${2:-$ROOT/dist/aur}"
REPO="nuvira-hub/nuvira"
PKG="nuvirahub-bin"
URL="https://github.com/$REPO/releases/download/v$VERSION/nuvira-linux-x64.deb"

SUMS="$(gh release download "v$VERSION" -R "$REPO" -p SHA256SUMS.txt -O -)"
SHA="$(printf '%s\n' "$SUMS" | awk '$2 == "nuvira-linux-x64.deb" || $2 == "*nuvira-linux-x64.deb" { print $1 }')"
[ -n "$SHA" ] || { echo "nuvira-linux-x64.deb not in the SHA256SUMS.txt of v$VERSION" >&2; exit 1; }
PKGREL="${PKGREL:-1}"
DESC="Remote desktop and remote support, with your own server"
mkdir -p "$OUT"

cat > "$OUT/PKGBUILD" <<EOF
# Maintainer: NuviraHub <dev at nuvirahub dot dev>
# Created with tools/aur-package.sh of https://github.com/$REPO

pkgname=$PKG
pkgver=$VERSION
pkgrel=$PKGREL
pkgdesc="$DESC"
arch=('x86_64')
url="https://nuvirahub.dev"
license=('AGPL-3.0-or-later')
depends=('webkit2gtk-4.1' 'gtk3' 'libxkbcommon-x11' 'libpipewire' 'alsa-lib' 'glibc')
optdepends=('libayatana-appindicator: status icon (tray icon)'
            'cups: remote printing (the NuviraHub printer)'
            'polkit: unattended access (administrator prompt)')
provides=('nuvirahub')
conflicts=('nuvirahub')
options=('!strip' '!debug')
install=\$pkgname.install
source=("nuvira-\$pkgver.deb::https://github.com/$REPO/releases/download/v\$pkgver/nuvira-linux-x64.deb")
sha256sums=('$SHA')

package() {
  bsdtar -xf data.tar.* -C "\$pkgdir"
  # The .deb's automatic updates: pacman updates the package here.
  rm -f "\$pkgdir/usr/lib/systemd/system/nuvira-update.service" \
        "\$pkgdir/usr/lib/systemd/system/nuvira-update.timer"
  rmdir -p --ignore-fail-on-non-empty "\$pkgdir/usr/lib/systemd/system"
  # The .deb keeps the licence in its doc folder; Arch wants it here.
  install -Dm644 "\$pkgdir/usr/share/doc/nuvira/LICENSE" "\$pkgdir/usr/share/licenses/\$pkgname/LICENSE"
}
EOF

# The .deb's postinstall and preremove (client/app/linux), without the update timer.
cat > "$OUT/$PKG.install" <<'EOF'
# The NuviraHub printer (remote printing), when CUPS is installed; after an
# update, the sign-in screen's agent and the installation for the whole computer
# start again with the new program. Before removing: the printer, the sign-in
# screen's agent (unattended access) or the installation for the whole computer.
# Without them everything else works.

post_install() {
  if command -v lpstat >/dev/null 2>&1; then
    /usr/bin/nuvira service printer || echo "NuviraHub printer not installed: remote printing is not available"
  fi
}

post_upgrade() {
  post_install
  if [ -d /run/systemd/system ]; then
    if [ -e /etc/nuvira/policy.json ] || [ -e /etc/nuvira/managed.json ]; then
      /usr/bin/nuvira service deploy || echo "NuviraHub: the installation for the whole computer failed (see above)"
    else
      systemctl try-restart nuvira-signin.service >/dev/null 2>&1 || true
    fi
  fi
}

pre_remove() {
  if [ -e /etc/nuvira/managed.json ]; then
    /usr/bin/nuvira service deploy --remove || true
  else
    /usr/bin/nuvira service system --remove >/dev/null 2>&1 || true
  fi
  /usr/bin/nuvira service printer --remove || true
  # The app, its viewers and the people's own agents: nothing keeps running.
  /usr/bin/nuvira service end-running || true
}
EOF

# What `makepkg --printsrcinfo` writes, for the AUR's web page.
cat > "$OUT/.SRCINFO" <<EOF
pkgbase = $PKG
	pkgdesc = $DESC
	pkgver = $VERSION
	pkgrel = $PKGREL
	url = https://nuvirahub.dev
	install = $PKG.install
	arch = x86_64
	license = AGPL-3.0-or-later
	depends = webkit2gtk-4.1
	depends = gtk3
	depends = libxkbcommon-x11
	depends = libpipewire
	depends = alsa-lib
	depends = glibc
	optdepends = libayatana-appindicator: status icon (tray icon)
	optdepends = cups: remote printing (the NuviraHub printer)
	optdepends = polkit: unattended access (administrator prompt)
	provides = nuvirahub
	conflicts = nuvirahub
	options = !strip
	options = !debug
	source = nuvira-$VERSION.deb::$URL
	sha256sums = $SHA

pkgname = $PKG
EOF
echo "$OUT"
