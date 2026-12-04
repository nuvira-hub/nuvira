#!/usr/bin/env bash
# Uploads a release's debug symbols to the developers' GlitchTip
# (https://errors.nuvirahub.dev, project nuvira-client), where the error
# reports' addresses become functions, files and lines (docs/54-error-reports.md,
# "Symbols"). The symbols never go into a package or a public place:
#
#   Windows  target/release/nuvira.pdb             (tools/build-setup.sh)
#   Linux    dist/symbols/*.debug                  (tools/package-linux.sh)
#   macOS    dist/symbols/<target>/*.dSYM          (tools/package-macos.sh)
#
#   tools/upload-symbols.sh <folder or file>...
#
# Needs SENTRY_AUTH_TOKEN: a GlitchTip API token with the scope project:write
# (CI: the secret GLITCHTIP_SYMBOLS_TOKEN; locally: nuvira-test-lab,
# secrets/vps-glitchtip). Without it nothing is sent and the script says so
# (exit 0; exit 1 with NUVIRA_SYMBOLS_REQUIRED=1). sentry-cli comes from PATH
# (SENTRY_CLI=path to choose one) or is downloaded once into target/tools, at
# the version and checksum below. Files already uploaded are skipped (sentry-cli
# asks first), so running it twice is harmless.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ $# -gt 0 ] || { echo "usage: $0 <folder or file>..." >&2; exit 2; }

export SENTRY_URL="${SENTRY_URL:-https://errors.nuvirahub.dev}"
ORG="${NUVIRA_SYMBOLS_ORG:-nuvirahub}"
PROJECT="${NUVIRA_SYMBOLS_PROJECT:-nuvira-client}"

if [ -z "${SENTRY_AUTH_TOKEN:-}" ]; then
    echo "upload-symbols: SENTRY_AUTH_TOKEN is not set: the symbols in $* were NOT uploaded" >&2
    [ "${NUVIRA_SYMBOLS_REQUIRED:-0}" = 1 ] && exit 1
    exit 0
fi

# sentry-cli 3.8.2 (2026-10-22), SHA-256 of the release files on GitHub.
CLI_VERSION=3.8.2
cli_file() {
    case "$(uname -s)-$(uname -m)" in
        Linux-x86_64) echo "sentry-cli-Linux-x86_64 c958865f9d4000183509ea21b1f04925d5390de6d8d87386b9e69f2b305070c3" ;;
        Linux-aarch64) echo "sentry-cli-Linux-aarch64 b6e49fca868a36d20da2ada1832a0ce2f9ac7012c128207518b09d6b6c991f4d" ;;
        Darwin-*) echo "sentry-cli-Darwin-universal 2d1b118fa46960ba5e8e0cca9a6e197366905776a0ddc5a89c7d05a3908b77db" ;;
        MINGW*|MSYS*|CYGWIN*) echo "sentry-cli-Windows-x86_64.exe 50009f23c49d6e9ff7624204c7035855303b49c5e326708ee783c1fdf783ac83" ;;
        *) echo "upload-symbols: no sentry-cli for $(uname -s)-$(uname -m)" >&2; return 1 ;;
    esac
}
sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

cli="${SENTRY_CLI:-}"
if [ -z "$cli" ]; then
    read -r name sum < <(cli_file)
    cli="$ROOT/target/tools/sentry-cli-$CLI_VERSION/$name"
    if [ ! -x "$cli" ] || [ "$(sha256 "$cli")" != "$sum" ]; then
        mkdir -p "$(dirname "$cli")"
        curl -fsSL -o "$cli.part" "https://github.com/getsentry/sentry-cli/releases/download/$CLI_VERSION/$name"
        got=$(sha256 "$cli.part")
        if [ "$got" != "$sum" ]; then
            rm -f "$cli.part"
            echo "upload-symbols: $name has SHA-256 $got, expected $sum" >&2
            exit 1
        fi
        mv "$cli.part" "$cli"
        chmod +x "$cli"
    fi
fi

# What will be sent: each file's kind, debug ID and features ("symtab",
# "debug": a file without "debug" gives function names only, no lines).
for f in "$@"; do
    [ -e "$f" ] || { echo "upload-symbols: $f does not exist" >&2; exit 1; }
    find "$f" -type f \( -name '*.pdb' -o -name '*.debug' -o -path '*.dSYM/Contents/Resources/DWARF/*' \) |
        while read -r file; do "$cli" debug-files check "$file" || true; done
done
"$cli" debug-files upload --org "$ORG" --project "$PROJECT" "$@"
