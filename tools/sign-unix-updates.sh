#!/usr/bin/env bash
# Signs the Linux and macOS updates built by the CI, next to the Windows one of
# tools/publish-update.sh (run that first: it empties dist/update/):
#
#   gh run download <linux run> -n nuvira-linux-x64 -D dist/ci
#   gh run download <macos run> -n nuvira-macos -D dist/ci
#   tools/sign-unix-updates.sh dist/ci
#
# Before signing, every file must carry GitHub's attestation that our workflow
# (client-linux.yml, client-macos.yml) built it from the commit of the tag
# vVERSION (`gh attestation verify`; needs gh signed in and the tag here): a
# signature makes every installed copy take the file. For files built on this
# computer, which have none, say so:
#
#   tools/sign-unix-updates.sh --local-build FOLDER
#
# Channels written into dist/update/ (docs/19-updates.md):
#   linux-x64      the program, from nuvira-linux-x64.tar.gz
#   linux-x64-deb  nuvira-linux-x64.deb
#   linux-x64-rpm  nuvira-linux-x64.rpm
#   macos          nuvira-macos-app.zip (the signed NuviraHub.app)
# A missing file is skipped. dist/nuvira-update-VERSION.zip is made again with
# every channel, for the GitHub release.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO="nuvira-hub/nuvira"
LOCAL=0
if [ "${1:-}" = --local-build ]; then
    LOCAL=1
    shift
fi
CI="${1:?folder with the CI artifacts}"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
RELEASE="$ROOT/target/release/nuvira-release"
[ -x "$RELEASE.exe" ] && RELEASE="$RELEASE.exe"
[ -x "$RELEASE" ] || (cd "$ROOT" && cargo build --release --locked -p nuvira-update)
OUT="$ROOT/dist/update"
mkdir -p "$OUT"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ "$LOCAL" = 1 ]; then
    echo "== NOT checking where the files come from (--local-build)" >&2
else
    COMMIT="$(git -C "$ROOT" rev-parse --verify --quiet "v$VERSION^{commit}")" ||
        { echo "no tag v$VERSION here: tag the release first (git fetch --tags)" >&2; exit 1; }
fi

# attested FILE WORKFLOW: stops unless WORKFLOW of our repository built FILE from the tag.
attested() {
    [ "$LOCAL" = 1 ] && return 0
    gh attestation verify "$1" --repo "$REPO" --signer-workflow "$REPO/.github/workflows/$2" \
        --source-digest "$COMMIT" --deny-self-hosted-runners > /dev/null ||
        { echo "$1: no attestation of $2 at v$VERSION ($COMMIT): not signed" >&2; exit 1; }
    echo "== $1: built by $2 from v$VERSION ($COMMIT)"
}

# Every file is checked before the first one is signed.
for f in nuvira-linux-x64.tar.gz nuvira-linux-x64.deb nuvira-linux-x64.rpm; do
    if [ -f "$CI/$f" ]; then attested "$CI/$f" client-linux.yml; fi
done
if [ -f "$CI/nuvira-macos-app.zip" ]; then attested "$CI/nuvira-macos-app.zip" client-macos.yml; fi

sign() {
    echo "== $2: SHA-256 $(sha256sum < "$1" | cut -d' ' -f1)"
    "$RELEASE" sign "$1" --platform "$2" --version "$VERSION" --out "$OUT"
}

if [ -f "$CI/nuvira-linux-x64.tar.gz" ]; then
    tar -xzf "$CI/nuvira-linux-x64.tar.gz" -C "$work"
    program="$work/nuvira-$VERSION/nuvira"
    [ -f "$program" ] || { echo "the tar.gz is not version $VERSION"; exit 1; }
    sign "$program" linux-x64
fi
[ -f "$CI/nuvira-linux-x64.deb" ] && sign "$CI/nuvira-linux-x64.deb" linux-x64-deb
[ -f "$CI/nuvira-linux-x64.rpm" ] && sign "$CI/nuvira-linux-x64.rpm" linux-x64-rpm
[ -f "$CI/nuvira-macos-app.zip" ] && sign "$CI/nuvira-macos-app.zip" macos

ZIP="$ROOT/dist/nuvira-update-$VERSION.zip"
rm -f "$ZIP"
if [ -x /c/Windows/System32/tar.exe ]; then
    # Windows' bsdtar writes "/" in the paths (see publish-update.sh).
    (cd "$OUT" && /c/Windows/System32/tar.exe -a -cf "$(cygpath -w "$ZIP")" *)
else
    (cd "$OUT" && zip -qr "$ZIP" .)
fi
echo "== $ZIP"
ls -R "$OUT"
