#!/bin/sh
# Checks the Android release build (mobile/android, after
# `gradlew :app:bundleRelease :app:assembleRelease`) and copies what is worth keeping
# into a folder:
#   tools/check-android-build.sh <signed|unsigned> <out-dir>
# - the AAB and the APK hold the Rust library for arm64-v8a only, stripped, and the
#   APK is aligned for 16 KB pages;
# - the native debug symbols are in the AAB (for Play) and in native-debug-symbols.zip,
#   with the line tables of the Rust library and the same build ID as the packed one;
# - signed: the APK verifies with apksigner (v2+), the AAB with jarsigner, and both carry
#   the same certificate (its SHA-256 is printed: compare it with the upload key's);
#   unsigned: neither carries a signature.
# Needs ANDROID_HOME (build-tools and the NDK of the build), unzip and a JDK (jarsigner,
# keytool) on the PATH or in JAVA_HOME. Used by .github/workflows/client-android.yml; it
# runs in Git Bash on Windows too.
set -eu
mode=$1
dist=$2
# A relative output folder is taken from where the script was started, not from mobile/android.
case $dist in /* | [A-Za-z]:*) ;; *) dist="$PWD/$dist" ;; esac
cd "$(dirname "$0")/../mobile/android"
case $mode in signed|unsigned) ;; *) echo "usage: $0 <signed|unsigned> <out-dir>" >&2; exit 2 ;; esac

out=app/build/outputs
aab=$out/bundle/release/app-release.aab
if [ "$mode" = signed ]; then apk=$out/apk/release/app-release.apk; else apk=$out/apk/release/app-release-unsigned.apk; fi
symbols=$out/native-debug-symbols/release/native-debug-symbols.zip
mapping=$out/mapping/release/mapping.txt
lib=lib/arm64-v8a/libnuvira_mobile.so

fail() { echo "FAILED: $*" >&2; exit 1; }
# A program of the SDK or the JDK, with the Windows suffixes too.
find_tool() {
  for candidate in "$1" "$1.exe" "$1.bat"; do
    if [ -f "$candidate" ]; then echo "$candidate"; return 0; fi
  done
  return 1
}
# shellcheck disable=SC2012 # SDK folder names: versions, no odd characters
build_tools=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -n 1)
apksigner=$(find_tool "$build_tools/apksigner") || fail "apksigner not in $build_tools"
zipalign=$(find_tool "$build_tools/zipalign") || fail "zipalign not in $build_tools"
aapt2=$(find_tool "$build_tools/aapt2") || fail "aapt2 not in $build_tools"
# shellcheck disable=SC2012
readelf=$(ls "$ANDROID_HOME"/ndk/*/toolchains/llvm/prebuilt/*/bin/llvm-readelf* | sort -V | tail -n 1)
jdk_bin=${JAVA_HOME:+$JAVA_HOME/bin/}
jarsigner=$(find_tool "${jdk_bin}jarsigner" || command -v jarsigner) || fail "jarsigner not found"
keytool=$(find_tool "${jdk_bin}keytool" || command -v keytool) || fail "keytool not found"

for file in "$aab" "$apk" "$symbols" "$mapping"; do
  [ -s "$file" ] || fail "$file missing"
done
ls -l "$aab" "$apk" "$symbols" "$mapping"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Native libraries: only arm64-v8a, the Rust library present and stripped.
unzip -Z1 "$aab" > "$tmp/aab.txt"
unzip -Z1 "$apk" > "$tmp/apk.txt"
grep -q "^base/$lib\$" "$tmp/aab.txt" || fail "$lib not in the AAB"
grep -q "^$lib\$" "$tmp/apk.txt" || fail "$lib not in the APK"
if grep '/lib/\|^lib/' "$tmp/aab.txt" "$tmp/apk.txt" | grep -v '/arm64-v8a/'; then fail "libraries for other ABIs"; fi
unzip -p "$apk" "$lib" > "$tmp/packed.so"
"$readelf" -S -W "$tmp/packed.so" > "$tmp/packed.txt"
if grep -q '\.debug_\|\.symtab' "$tmp/packed.txt"; then fail "the packed $lib is not stripped"; fi
echo "packed $lib: $(wc -c < "$tmp/packed.so") bytes, stripped"
"$zipalign" -c -P 16 4 "$apk" > /dev/null || fail "APK not aligned for 16 KB pages"
echo "APK aligned for 16 KB pages"

# Native debug symbols: in the AAB for Play and in the zip.
grep -q "^BUNDLE-METADATA/com.android.tools.build.debugsymbols/arm64-v8a/libnuvira_mobile.so" "$tmp/aab.txt" \
  || fail "no debug symbols of libnuvira_mobile.so in the AAB"
grep -q "^BUNDLE-METADATA/com.android.tools.build.obfuscation/proguard.map\$" "$tmp/aab.txt" \
  || fail "no R8 mapping in the AAB"
entry=$(unzip -Z1 "$symbols" | grep '^arm64-v8a/libnuvira_mobile\.so') || fail "libnuvira_mobile.so not in the symbols zip"
unzip -p "$symbols" "$entry" > "$tmp/symbols.so"
"$readelf" -S -W "$tmp/symbols.so" > "$tmp/symbols.txt" 2> /dev/null
grep -q '\.debug_line' "$tmp/symbols.txt" || fail "the symbols of libnuvira_mobile.so have no line tables"
grep -q '\.symtab' "$tmp/symbols.txt" || fail "the symbols of libnuvira_mobile.so have no symbol table"
echo "native debug symbols: $entry, $(wc -c < "$symbols") bytes zipped, with line tables and symbol table"
# The same build ID in the packed library and in its symbols.
packed_id=$("$readelf" -n "$tmp/packed.so" | sed -n 's/^ *Build ID: //p' | tr -d '\r')
symbols_id=$("$readelf" -n "$tmp/symbols.so" 2> /dev/null | sed -n 's/^ *Build ID: //p' | tr -d '\r')
[ -n "$packed_id" ] || fail "the packed $lib has no build ID"
[ "$packed_id" = "$symbols_id" ] || fail "build IDs differ: packed $packed_id, symbols $symbols_id"
echo "build ID $packed_id in the library and in its symbols"

# Signatures.
if [ "$mode" = signed ]; then
  "$apksigner" verify --verbose --print-certs "$apk" > "$tmp/apksigner.txt" || { cat "$tmp/apksigner.txt"; fail "apksigner"; }
  grep -q 'Verified using v2 scheme (APK Signature Scheme v2): true' "$tmp/apksigner.txt" || fail "APK without v2 signature"
  # "Signer #1 certificate ..." or, with newer build-tools and SDK ranges, "Signer (minSdkVersion=...) certificate ...".
  apk_cert=$(sed -n 's/^Signer.* certificate SHA-256 digest: //p' "$tmp/apksigner.txt" | sort -u)
  [ "$(printf '%s\n' "$apk_cert" | grep -c .)" -le 1 ] || { cat "$tmp/apksigner.txt"; fail "the APK carries more than one certificate"; }
  [ -n "$apk_cert" ] || { cat "$tmp/apksigner.txt"; fail "no certificate digest in apksigner's output"; }
  "$jarsigner" -verify "$aab" > "$tmp/jarsigner.txt" 2>&1 || { cat "$tmp/jarsigner.txt"; fail "jarsigner"; }
  grep -q '^jar verified' "$tmp/jarsigner.txt" || { cat "$tmp/jarsigner.txt"; fail "AAB not signed"; }
  aab_cert=$("$keytool" -printcert -jarfile "$aab" | sed -n 's/^[[:space:]]*SHA256: //p' | head -n 1 | tr -d ':' | tr 'A-F' 'a-f' | tr -d '\r')
  [ -n "$apk_cert" ] && [ "$apk_cert" = "$aab_cert" ] || fail "APK ($apk_cert) and AAB ($aab_cert) certificates differ"
  echo "signed: APK (v2) and AAB, certificate SHA-256 $apk_cert"
else
  if "$apksigner" verify "$apk" > /dev/null 2>&1; then fail "the unsigned APK verifies"; fi
  if grep -q '^META-INF/.*\.\(RSA\|EC\|DSA\)$' "$tmp/aab.txt"; then fail "the unsigned AAB carries a signature"; fi
  echo "unsigned: no signature on the APK nor on the AAB"
fi

# What the workflow keeps.
"$aapt2" dump badging "$apk" | head -n 1 | tr -d '\r' > "$tmp/badging.txt"
cat "$tmp/badging.txt"
grep -q "^package: name='dev.nuvirahub.app'" "$tmp/badging.txt" || fail "not dev.nuvirahub.app"
version=$(sed -n "s/.* versionName='\([^']*\)'.*/\1/p" "$tmp/badging.txt")
code=$(sed -n "s/.* versionCode='\([^']*\)'.*/\1/p" "$tmp/badging.txt")
if [ -n "${NUVIRA_BUILD_NUMBER:-}" ] && [ "$code" != "$NUVIRA_BUILD_NUMBER" ]; then
  fail "versionCode $code, expected $NUVIRA_BUILD_NUMBER"
fi
suffix=""
[ "$mode" = signed ] || suffix="-unsigned"
name="nuvirahub-android-$version-$code$suffix"
mkdir -p "$dist"
cp "$aab" "$dist/$name.aab"
cp "$apk" "$dist/$name.apk"
cp "$symbols" "$dist/$name-native-debug-symbols.zip"
cp "$mapping" "$dist/$name-mapping.txt"
ls -l "$dist"
