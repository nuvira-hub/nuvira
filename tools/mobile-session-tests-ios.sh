#!/usr/bin/env bash
# The iOS app's session menu, tested automatically in a simulator against a real Linux
# computer running the NuviraHub agent (mobile/ios/UITests, target NuviraHubUITests). The iOS twin of
# mobile-session-tests.sh: run from any machine that reaches both by ssh.
#
# The Mac needs a checkout of this repository (MAC_SRC), the Rust core for the simulator
# (tools/build-ios-core.sh) and the project built for testing:
#   cd mobile/ios && xcodegen generate && xcodebuild -project NuviraHub.xcodeproj \
#     -scheme NuviraHub -destination "platform=iOS Simulator,id=$SIM" \
#     -derivedDataPath "$MAC_DD" CODE_SIGNING_ALLOWED=NO build-for-testing
#
# Environment:
#   MAC, MAC_KEY   ssh destination of the Mac (user@host) and its key (optional);
#                  MAC_SSH more ssh options
#   MAC_SRC        the checkout on the Mac; MAC_DD the derived data folder used above
#   SIM            the simulator's UDID
#   PC, PC_KEY     ssh destination of the computer and its key
#   TARGET, PASSWORD, SERVER   the computer's ID, permanent password, the server as the
#                  Mac reaches it
#   HOME_NAME      the computer's home folder as the files sheet lists it (its user name)
#   RESTART=1      also restart the computer; TESTS: which tests (default: all)
set -u
MAC=${MAC:?MAC}; PC=${PC:?PC}; SIM=${SIM:?SIM}
MAC_SRC=${MAC_SRC:?MAC_SRC}; MAC_DD=${MAC_DD:?MAC_DD}
TARGET=${TARGET:?TARGET}; PASSWORD=${PASSWORD:?PASSWORD}; SERVER=${SERVER:?SERVER}
HOME_NAME=${HOME_NAME:-$(ssh -o BatchMode=yes ${PC_KEY:+-i "$PC_KEY"} "$PC" whoami)}

# MAC_SSH: more ssh options for the Mac (its own known_hosts file, for one).
mac() { ssh -o BatchMode=yes ${MAC_KEY:+-i "$MAC_KEY"} ${MAC_SSH:-} "$MAC" "$@"; }
pc() { ssh -o BatchMode=yes ${PC_KEY:+-i "$PC_KEY"} "$PC" "$@"; }
PCENV='export XDG_RUNTIME_DIR=/run/user/$(id -u); W=$(ls $XDG_RUNTIME_DIR 2>/dev/null | grep -m1 "^wayland-[0-9]*$"); [ -n "$W" ] && export WAYLAND_DISPLAY=$W; export DISPLAY=${DISPLAY:-:0};'
pc_copy() { printf %s "$1" | pc "$PCENV"' if [ -n "${WAYLAND_DISPLAY:-}" ]; then wl-copy >/dev/null 2>&1; else xclip -selection clipboard; fi'; }
pc_paste() { pc "$PCENV"' if [ -n "${WAYLAND_DISPLAY:-}" ]; then wl-paste -n; else xclip -o -selection clipboard; fi'; }
pc_log() { pc "journalctl --user --since '@$1' --no-pager -o cat 2>/dev/null"; }
# The app's Documents in the simulator (booted for that).
docs() { mac "xcrun simctl boot $SIM 2>/dev/null; xcrun simctl bootstatus $SIM >/dev/null; echo \$(xcrun simctl get_app_container $SIM dev.nuvirahub.app data)/Documents"; }

PASS=0; FAIL=0; SKIP=0
check() {
    case $2 in
        0) PASS=$((PASS+1)); echo "PASS  $1 ${3:-}" ;;
        2) SKIP=$((SKIP+1)); echo "SKIP  $1 ${3:-}" ;;
        *) FAIL=$((FAIL+1)); echo "FAIL  $1 ${3:-}" ;;
    esac
}
wanted() { [ -z "${TESTS:-}" ] || [[ " $TESTS " == *" $1 "* ]]; }

run() { # test, VAR=value...
    local t=$1; shift
    sleep 3  # the computer done with the last session
    local vars="TEST_RUNNER_TARGET='$TARGET' TEST_RUNNER_PASSWORD='$PASSWORD' TEST_RUNNER_SERVER='$SERVER'"
    for kv in "$@"; do vars+=" TEST_RUNNER_${kv%%=*}='${kv#*=}'"; done
    local out
    out=$(mac "cd $MAC_SRC/mobile/ios && env $vars xcodebuild -project NuviraHub.xcodeproj -scheme NuviraHub \
        -destination 'platform=iOS Simulator,id=$SIM' -derivedDataPath $MAC_DD CODE_SIGNING_ALLOWED=NO \
        test-without-building -only-testing:NuviraHubUITests/SessionMenuUITests/$t 2>&1")
    if grep -q "Test Case .*$t\]' skipped" <<<"$out"; then return 2; fi
    if grep -q "Test Case .*$t\]' passed" <<<"$out"; then return 0; fi
    grep -E "error: .*$t" <<<"$out" | head -2 >&2
    return 1
}

if wanted test01Menu; then run test01Menu; check test01Menu $?; fi

if wanted test02ClipboardFromPc; then
    TEXT="Copied on the computer $RANDOM"
    ( for i in $(seq 20); do pc_copy "$TEXT"; sleep 2; pc_copy "$TEXT "; sleep 2; done ) &
    LOOP=$!
    # Booted before: xcodebuild then leaves it on, with its clipboard.
    docs >/dev/null
    run test02ClipboardFromPc "CLIP_NOTICE=Text copied on the PC"; s=$?
    kill $LOOP 2>/dev/null; wait $LOOP 2>/dev/null
    docs >/dev/null
    got=$(mac "xcrun simctl pbpaste $SIM")
    [ $s -eq 0 ] && [ "${got% }" != "$TEXT" ] && s=1
    check test02ClipboardFromPc $s "(simulator's clipboard: $got)"
fi

for t in test03ClipboardPaste test04ClipboardCopyOnly; do
    wanted $t || continue
    TEXT="From the iPhone $RANDOM"
    run $t "CLIP_TEXT=$TEXT"; s=$?
    got=$(pc_paste)
    [ $s -eq 0 ] && [ "$got" != "$TEXT" ] && s=1
    check $t $s "(computer's clipboard: $got)"
done

if wanted test05Screenshot; then
    D=$(docs); mac "rm -f '$D'/nuvira-*.png"
    run test05Screenshot; s=$?
    D=$(docs); size=$(mac "sips -g pixelWidth -g pixelHeight '$D'/nuvira-*.png 2>/dev/null | awk '/pixel/{print \$2}' | paste -sd x -")
    [ $s -eq 0 ] && [ -z "$size" ] && s=1
    mac "rm -f '$D'/nuvira-*.png"
    check test05Screenshot $s "(file: $size)"
fi

if wanted test06Quality; then
    since=$(pc date +%s); run test06Quality; s=$?
    log=$(pc_log "$since" | grep -i "quality" | tr '\n' ' ')
    for q in Sharp Fast Balanced; do [ $s -eq 0 ] && ! grep -q "quality $q" <<<"$log" && s=1; done
    check test06Quality $s "(agent: $log)"
fi

if wanted test07Resolution; then
    since=$(pc date +%s); run test07Resolution; s=$?
    log=$(pc_log "$since" | grep -i "resolution" | tr '\n' ' ')
    check test07Resolution $s "(agent: $log)"
fi

if wanted test08OneToOne; then
    width=$(pc_log "$(($(pc date +%s) - 3600))" | grep -oE "screen resolution put back to [0-9]+" | tail -1 | grep -oE "[0-9]+$")
    run test08OneToOne "SCREEN_WIDTH=${SCREEN_WIDTH:-${width:-1024}}"; check test08OneToOne $?
fi

if wanted test09Download; then
    pc "mkdir -p ~/nuvira-mobile-test && head -c 3000000 /dev/urandom > ~/nuvira-mobile-test/pc-file.bin"
    want=$(pc "md5sum ~/nuvira-mobile-test/pc-file.bin" | cut -d' ' -f1)
    D=$(docs); mac "rm -f '$D'/pc-file*.bin"
    run test09Download "DL_PATH=$HOME_NAME/nuvira-mobile-test" "DL_NAME=pc-file.bin"; s=$?
    D=$(docs); got=$(mac "md5 -q '$D/pc-file.bin' 2>/dev/null")
    [ $s -eq 0 ] && [ "$got" != "$want" ] && s=1
    mac "rm -f '$D'/pc-file*.bin"; pc "rm -rf ~/nuvira-mobile-test"
    check test09Download $s "(on the phone: $got, expected $want)"
fi

if wanted test10Upload; then
    D=$(docs); want=$(mac "head -c 2500000 /dev/urandom > '$D/iphone-file.bin' && md5 -q '$D/iphone-file.bin'")
    pc "rm -f ~/Downloads/iphone-file.bin"
    run test10Upload "UP_NAME=iphone-file.bin"; s=$?
    got=$(pc "md5sum ~/Downloads/iphone-file.bin 2>/dev/null" | cut -d' ' -f1)
    [ $s -eq 0 ] && [ "$got" != "$want" ] && s=1
    pc "rm -f ~/Downloads/iphone-file.bin"; D=$(docs); mac "rm -f '$D/iphone-file.bin'"
    check test10Upload $s "(on the computer: $got, expected $want)"
fi

if wanted test11Sound; then
    pc "python3 -c \"import math,struct,wave;r=48000;w=wave.open('/tmp/nuvira-tone.wav','wb');w.setnchannels(2);w.setsampwidth(2);w.setframerate(r);w.writeframes(b''.join(struct.pack('<hh',v,v) for v in (int(12000*math.sin(2*math.pi*440*i/r)) for i in range(r*60))));w.close()\""
    pc "$PCENV"' nohup setsid timeout 90 pw-play /tmp/nuvira-tone.wav >/dev/null 2>&1 </dev/null &'
    docs >/dev/null
    run test11Sound; s=$?
    lines=$(mac "xcrun simctl spawn $SIM log show --last 2m --style compact --predicate 'eventMessage CONTAINS \"sound of the computer:\"' 2>/dev/null")
    # The fullest 5 s (the last one is cut short by the end of the session).
    line=$(grep -oE "[0-9]+ packets, peak [0-9]+" <<<"$lines" | sort -n | tail -1)
    packets=$(grep -oE "[0-9]+ packets" <<<"$line" | grep -oE "[0-9]+"); peak=$(grep -oE "peak [0-9]+" <<<"$line" | grep -oE "[0-9]+")
    [ $s -eq 0 ] && { [ "${packets:-0}" -lt 100 ] || [ "${peak:-0}" -lt 1000 ]; } && s=1
    pc "rm -f /tmp/nuvira-tone.wav" ; pc "pkill -x pw-play; true"
    check test11Sound $s "(app, fullest 5 s: $line)"
fi

if wanted test12Privacy; then
    run test12Privacy "PRIVACY_ON=Privacy mode on" "PRIVACY_OFF=Privacy mode off"; check test12Privacy $?
fi

if [ -n "${RESTART:-}" ] && wanted test13Restart; then run test13Restart "RESTART=true"; check test13Restart $?; fi

mac "xcrun simctl shutdown $SIM 2>/dev/null"
echo
echo "passed $PASS, failed $FAIL, skipped $SKIP"
[ $FAIL -eq 0 ]
