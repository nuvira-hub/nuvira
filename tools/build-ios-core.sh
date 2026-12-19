#!/bin/sh
# Builds the Rust core of the iOS app (client/mobile) as static libraries, where
# the Xcode project (mobile/ios/project.yml) looks for them:
#   mobile/ios/build/rust/iphoneos/libnuvira_mobile.a         (iPhone and iPad, arm64)
#   mobile/ios/build/rust/iphonesimulator/libnuvira_mobile.a  (simulators, arm64 + x86_64)
# On a Mac with Xcode and the Rust targets aarch64-apple-ios, aarch64-apple-ios-sim
# and x86_64-apple-ios. NUVIRA_IOS_SIMULATOR=0 skips the simulators.
set -eu
cd "$(dirname "$0")/.."
out=mobile/ios/build/rust
# As the Xcode project's deployment target.
export IPHONEOS_DEPLOYMENT_TARGET=16.0
# No debug information in the static library: Xcode strips the app anyway, and
# the workspace's release profile keeps it (the .a would be hundreds of MB).
export CARGO_PROFILE_RELEASE_DEBUG=false

build() {
    cargo build --release --locked -p nuvira-mobile --lib --target "$1"
}

mkdir -p "$out/iphoneos" "$out/iphonesimulator"
build aarch64-apple-ios
cp target/aarch64-apple-ios/release/libnuvira_mobile.a "$out/iphoneos/"
if [ "${NUVIRA_IOS_SIMULATOR:-1}" != 0 ]; then
    build aarch64-apple-ios-sim
    build x86_64-apple-ios
    lipo -create \
        target/aarch64-apple-ios-sim/release/libnuvira_mobile.a \
        target/x86_64-apple-ios/release/libnuvira_mobile.a \
        -output "$out/iphonesimulator/libnuvira_mobile.a"
fi
ls -l "$out"/*/libnuvira_mobile.a
