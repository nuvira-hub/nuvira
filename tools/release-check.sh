#!/usr/bin/env bash
# The SHA-256 a published release file must have, from something that whoever can
# change the GitHub release cannot make: used by publish-repo.sh, aur-package.sh,
# homebrew-cask.sh and winget-manifests.sh. SHA256SUMS.txt is no proof: it is in
# the same release as the files.
#
#   tools/release-check.sh signed VERSION CHANNEL [FILE]
#       from the update manifest signed with the release key (docs/19-updates.md),
#       of dist/update/ when it is of this version, otherwise of the release's
#       nuvira-update-VERSION.zip: where it comes from does not matter, the
#       signature does. The public keys are those of client/update/src/lib.rs.
#       CHANNEL: windows-x64, linux-x64, linux-x64-deb, linux-x64-rpm or macos.
#       With FILE, its size and SHA-256 are checked too.
#
#   tools/release-check.sh local VERSION NAME
#       for the files with no update channel (nuvira-setup.exe, nuvira-macos.dmg):
#       from the copy on this computer that was uploaded to the release, in
#       $NUVIRA_RELEASE_DIR, dist/rel, dist or dist/ci. The release's
#       SHA256SUMS.txt must say the same.
#
# Prints the SHA-256 alone on standard output, the rest on standard error.
# Needs OpenSSL 3 (signed) or gh (local).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO="nuvira-hub/nuvira"
USAGE="usage: tools/release-check.sh signed VERSION CHANNEL [FILE] | local VERSION NAME"
die() { echo "release-check: $*" >&2; exit 1; }

KIND="${1:?$USAGE}"
VERSION="${2:?$USAGE}"
WHAT="${3:?$USAGE}"
[[ "$VERSION" =~ ^[0-9]+(\.[0-9]+)+$ ]] || die "$VERSION is not a version"
[[ "$WHAT" =~ ^[A-Za-z0-9._-]+$ ]] || die "unexpected name $WHAT"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

sha_of() { sha256sum < "$1" | cut -d' ' -f1; }

# A string or number of the manifest (nuvira-release writes one field per line).
field() { sed -n "s/^ *\"$1\": \"\{0,1\}\([A-Za-z0-9._-]*\)\"\{0,1\},\{0,1\}\r\{0,1\}\$/\1/p" "$work/manifest.json" | head -n 1; }

unhex() { printf '%b' "$(printf '%s' "$1" | sed 's/../\\x&/g')"; }

signed() {
    local file="$1" zip key keys good=0 sha size
    if [ -f "$ROOT/dist/update/$WHAT.json" ] && grep -q "\"version\": \"$VERSION\"" "$ROOT/dist/update/$WHAT.json"; then
        cp "$ROOT/dist/update/$WHAT.json" "$work/manifest.json"
    else
        zip="$work/update.zip"
        curl -fsSL -o "$zip" "https://github.com/$REPO/releases/download/v$VERSION/nuvira-update-$VERSION.zip" ||
            die "no nuvira-update-$VERSION.zip in the release"
        if command -v unzip > /dev/null; then
            unzip -p "$zip" "$WHAT.json" > "$work/manifest.json" || die "no $WHAT.json in nuvira-update-$VERSION.zip"
        else
            python3 -I -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' \
                "$zip" "$WHAT.json" > "$work/manifest.json" || die "no $WHAT.json in nuvira-update-$VERSION.zip"
        fi
    fi
    sha="$(field sha256)"
    size="$(field size)"
    [[ "$sha" =~ ^[0-9a-f]{64}$ && "$size" =~ ^[0-9]+$ && "$(field signature)" =~ ^[0-9a-f]{128}$ ]] ||
        die "the manifest of $WHAT cannot be read"
    # The version and the channel asked for, not those the manifest claims: an old
    # or another manifest, although signed, does not pass.
    printf 'nuvira-update\n%s\n%s\n%s\n%s' "$VERSION" "$WHAT" "$size" "$sha" > "$work/message"
    unhex "$(field signature)" > "$work/signature"
    keys="$(sed -n '/^pub const PUBLIC_KEYS/,/^];/p' "$ROOT/client/update/src/lib.rs" | grep -v '^ *//' |
        grep -o '0x[0-9a-f][0-9a-f]' | cut -c3- | tr -d '\n')"
    [ "${#keys}" -ge 64 ] && [ $((${#keys} % 64)) = 0 ] || die "no public keys in client/update/src/lib.rs"
    while [ -n "$keys" ]; do
        key="${keys:0:64}"
        keys="${keys:64}"
        # The fixed DER header of an Ed25519 public key, then its 32 bytes.
        unhex "302a300506032b6570032100$key" > "$work/key.der"
        if openssl pkeyutl -verify -pubin -keyform DER -inkey "$work/key.der" -rawin \
            -in "$work/message" -sigfile "$work/signature" > /dev/null 2>&1; then
            good=1
        fi
    done
    [ "$good" = 1 ] || die "the manifest of $WHAT $VERSION is not signed with the release key (or OpenSSL 3 is missing)"
    echo "release-check: $WHAT $VERSION signed with the release key" >&2
    if [ -n "$file" ]; then
        [ "$(wc -c < "$file" | tr -d ' ')" = "$size" ] && [ "$(sha_of "$file")" = "$sha" ] ||
            die "$file is not the signed $WHAT $VERSION"
        echo "release-check: $file is the signed one" >&2
    fi
    echo "$sha"
}

from_local() {
    local dir file="" sha sums published
    for dir in "${NUVIRA_RELEASE_DIR:-}" "$ROOT/dist/rel" "$ROOT/dist" "$ROOT/dist/ci"; do
        if [ -n "$dir" ] && [ -f "$dir/$WHAT" ]; then
            file="$dir/$WHAT"
            break
        fi
    done
    [ -n "$file" ] || die "no $WHAT on this computer to compare the release with: put the files uploaded to the release in dist/rel or set NUVIRA_RELEASE_DIR"
    sha="$(sha_of "$file")"
    sums="$(gh release download "v$VERSION" -R "$REPO" -p SHA256SUMS.txt -O -)"
    published="$(printf '%s\n' "$sums" | tr -d '\r' | awk -v n="$WHAT" '$2 == n || $2 == "*" n { print $1 }')"
    [ "$published" = "$sha" ] ||
        die "SHA256SUMS.txt of v$VERSION says ${published:-nothing} for $WHAT, $file is $sha: another version's file here, or the release was changed"
    echo "release-check: $WHAT of v$VERSION is $file" >&2
    echo "$sha"
}

case "$KIND" in
signed) signed "${4:-}" ;;
local) from_local ;;
*) die "$USAGE" ;;
esac
