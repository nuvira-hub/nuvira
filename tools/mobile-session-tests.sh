#!/usr/bin/env bash
# The Android app's session menu, tested automatically against a real Linux computer
# running the NuviraHub agent (mobile/android/app/src/androidTest/.../SessionMenuTest.kt).
#
# The tests run on an emulator or a phone, one at a time; this script prepares the computer
# (a file to download, a tone, text on its clipboard) and checks there what only the
# computer can tell (pasted text, the file that arrived, the agent's log).
#
# The app under test is a test build NEXT TO the installed NuviraHub, never replacing it:
#   cd mobile/android && ./gradlew assembleDebug assembleDebugAndroidTest -PnuviraIdSuffix=.test
# Both test packages are removed at the end (KEEP=1 keeps them).
#
# Environment:
#   SERIAL     adb serial of the emulator or phone
#   PC         ssh destination of the computer (user@host); PC_KEY its key (optional)
#   TARGET     the computer's NuviraHub ID; PASSWORD its permanent password; SERVER the server
#   ROTATE=1   turn the screen in the resolution test (emulators only: it changes the
#              rotation setting of the device)
#   RESTART=1  also restart the computer and wait for the session to come back
#   TESTS      which tests (default: all), e.g. "t03_clipboardPaste t10_upload"
set -u
ADB=${ADB:-adb}
SERIAL=${SERIAL:?SERIAL}
PC=${PC:?PC}
TARGET=${TARGET:?TARGET}
PASSWORD=${PASSWORD:?PASSWORD}
SERVER=${SERVER:-}
HERE=$(cd "$(dirname "$0")/.." && pwd)
OUT=$HERE/mobile/android/app/build/outputs/apk
# Git Bash on Windows: adb gets Windows paths (and no conversion of the computer's paths).
command -v cygpath >/dev/null && OUT=$(cygpath -m "$OUT")
APP=dev.nuvirahub.app.test
RUNNER=$APP.test/androidx.test.runner.AndroidJUnitRunner
CLASS=dev.nuvirahub.app.SessionMenuTest

adb_() { MSYS_NO_PATHCONV=1 "$ADB" -s "$SERIAL" "$@"; }
pc() { ssh -o BatchMode=yes ${PC_KEY:+-i "$PC_KEY"} "$PC" "$@"; }
# The desktop session's clipboard from ssh (Wayland, or X11).
PCENV='export XDG_RUNTIME_DIR=/run/user/$(id -u); W=$(ls $XDG_RUNTIME_DIR 2>/dev/null | grep -m1 "^wayland-[0-9]*$"); [ -n "$W" ] && export WAYLAND_DISPLAY=$W; export DISPLAY=${DISPLAY:-:0};'
pc_copy() { printf %s "$1" | pc "$PCENV"' if [ -n "${WAYLAND_DISPLAY:-}" ]; then wl-copy >/dev/null 2>&1; else xclip -selection clipboard; fi'; }
pc_paste() { pc "$PCENV"' if [ -n "${WAYLAND_DISPLAY:-}" ]; then wl-paste -n; else xclip -o -selection clipboard; fi'; }
pc_log() { pc "journalctl --user --since '@$1' --no-pager -o cat 2>/dev/null"; }

PASS=0; FAIL=0; SKIP=0; RESULTS=""
note() { RESULTS+="$1"$'\n'; echo "$1"; }

for apk in "$OUT/debug/app-debug.apk" "$OUT/androidTest/debug/app-debug-androidTest.apk"; do
    [ -f "$apk" ] || { echo "missing $apk: build with -PnuviraIdSuffix=.test"; exit 2; }
done
# Never over an installed NuviraHub: the test build must have its own package.
pkg=$(aapt2 dump packagename "$OUT/debug/app-debug.apk" 2>/dev/null || true)
if [ -n "$pkg" ] && [ "$pkg" != "$APP" ]; then echo "the app is $pkg, not $APP: build with -PnuviraIdSuffix=.test"; exit 2; fi
adb_ install -r -t "$OUT/debug/app-debug.apk" >/dev/null || exit 2
adb_ install -r -t "$OUT/androidTest/debug/app-debug-androidTest.apk" >/dev/null || exit 2
adb_ shell pm list packages "$APP" | grep -qx "package:$APP" || { echo "$APP not installed"; exit 2; }
# The permission to read the phone's notices is not needed; reading its own log is.

# The computer: a folder with a file to download.
DIR=nuvira-mobile-test
DL=pc-file.bin
pc "mkdir -p ~/$DIR && head -c 3000000 /dev/urandom > ~/$DIR/$DL"
DL_MD5=$(pc "md5sum ~/$DIR/$DL" | cut -d' ' -f1)
DL_FOLDER=$(pc "cd ~/$DIR && pwd")
UP=phone-file-$$.bin
UP_SIZE=2500000
UP_MD5=$(python3 -c "import hashlib,sys;n=int(sys.argv[1]);print(hashlib.md5(bytes((i*31+i//251)%256 for i in range(n))).hexdigest())" $UP_SIZE 2>/dev/null \
    || python -c "import hashlib,sys;n=int(sys.argv[1]);print(hashlib.md5(bytes((i*31+i//251)%256 for i in range(n))).hexdigest())" $UP_SIZE)

run() { # test, extra args...
    local t=$1; shift
    local out
    # Raw results: the test's last status is 0 passed, -4 skipped (an assumption), -2 failed.
    out=$(adb_ shell am instrument -w -r -e class "$CLASS#$t" -e target "'$TARGET'" -e password "'$PASSWORD'" -e server "'$SERVER'" "$@" "$RUNNER" 2>&1 | tr -d '\r')
    code=$(grep "^INSTRUMENTATION_STATUS_CODE:" <<<"$out" | tail -1 | awk '{print $2}')
    case $code in
        0) return 0 ;;
        -4) grep -m1 "AssumptionViolatedException" <<<"$out" >&2; return 2 ;;
    esac
    grep -E "^(INSTRUMENTATION_STATUS: stack=)?[a-zA-Z.]*(Error|Exception)" <<<"$out" | head -3 >&2
    return 1
}
check() { # name, status (0 ok, 2 skipped), detail
    case $2 in
        0) PASS=$((PASS+1)); note "PASS  $1 ${3:-}" ;;
        2) SKIP=$((SKIP+1)); note "SKIP  $1 ${3:-}" ;;
        *) FAIL=$((FAIL+1)); note "FAIL  $1 ${3:-}" ;;
    esac
}
wanted() { [ -z "${TESTS:-}" ] || [[ " $TESTS " == *" $1 "* ]]; }

if wanted t01_menu; then run t01_menu; check t01_menu $?; fi

if wanted t02_clipboardFromPc; then
    TEXT="Copied on the computer $RANDOM"
    # Copied again and again while the session opens (a change is what the agent sends).
    # The same text with and without a space at the end (the test takes both).
    ( for i in $(seq 25); do pc_copy "$TEXT"; sleep 2; pc_copy "$TEXT "; sleep 2; done ) &
    LOOP=$!
    run t02_clipboardFromPc -e pcClip "'$TEXT'"; s=$?
    kill $LOOP 2>/dev/null; wait $LOOP 2>/dev/null
    check t02_clipboardFromPc $s "($TEXT)"
fi

if wanted t03_clipboardPaste; then
    TEXT="Pasted from the phone $RANDOM"
    run t03_clipboardPaste -e clipText "'$TEXT'"; s=$?
    got=$(pc_paste)
    [ $s -eq 0 ] && [ "$got" != "$TEXT" ] && s=1
    check t03_clipboardPaste $s "(computer's clipboard: $got)"
fi

if wanted t04_clipboardCopyOnly; then
    TEXT="Only copied $RANDOM"
    run t04_clipboardCopyOnly -e copyText "'$TEXT'"; s=$?
    got=$(pc_paste)
    [ $s -eq 0 ] && [ "$got" != "$TEXT" ] && s=1
    check t04_clipboardCopyOnly $s "(computer's clipboard: $got)"
fi

if wanted t05_screenshot; then run t05_screenshot; check t05_screenshot $?; fi

if wanted t06_quality; then
    since=$(pc date +%s)
    run t06_quality; s=$?
    log=$(pc_log "$since" | grep -i "quality" | tr '\n' ' ')
    for q in Sharp Fast Balanced; do [ $s -eq 0 ] && ! grep -q "quality $q" <<<"$log" && s=1; done
    check t06_quality $s "(agent: $log)"
fi

if wanted t07_resolution; then
    since=$(pc date +%s)
    run t07_resolution ${ROTATE:+-e rotate true}; s=$?
    log=$(pc_log "$since" | grep -i "resolution" | tr '\n' ' ')
    [ $s -eq 0 ] && ! grep -qE "put back|already at" <<<"$log" && s=1
    check t07_resolution $s "(agent: $log)"
fi

if wanted t08_oneToOne; then run t08_oneToOne; check t08_oneToOne $?; fi

if wanted t09_download; then
    run t09_download -e dlFolder "$DL_FOLDER" -e dlName "$DL" -e dlMd5 "$DL_MD5"; check t09_download $? "(md5 $DL_MD5)"
fi

if wanted t10_upload; then
    pc "rm -f ~/Downloads/$UP"
    run t10_upload -e upName "$UP" -e upSize "$UP_SIZE"; s=$?
    got=$(pc "md5sum ~/Downloads/$UP 2>/dev/null" | cut -d' ' -f1)
    [ $s -eq 0 ] && [ "$got" != "$UP_MD5" ] && s=1
    pc "rm -f ~/Downloads/$UP"
    check t10_upload $s "(on the computer: $got, expected $UP_MD5)"
fi

if wanted t11_sound; then
    # A 440 Hz tone on the computer for the length of the test.
    pc "python3 -c \"import math,struct,wave;r=48000;w=wave.open('/tmp/nuvira-tone.wav','wb');w.setnchannels(2);w.setsampwidth(2);w.setframerate(r);w.writeframes(b''.join(struct.pack('<hh',v,v) for v in (int(12000*math.sin(2*math.pi*440*i/r)) for i in range(r*60))));w.close()\""
    pc "$PCENV"' nohup setsid timeout 70 pw-play /tmp/nuvira-tone.wav >/dev/null 2>&1 </dev/null &'
    since=$(pc date +%s)
    run t11_sound; s=$?
    log=$(pc_log "$since" | grep -i "sound" | tail -3 | tr '\n' ' ')
    pc "pkill -f nuvira-tone.wav; rm -f /tmp/nuvira-tone.wav /tmp/nuvira-tone.raw"
    check t11_sound $s "(agent: $log)"
fi

if wanted t12_privacy; then run t12_privacy; check t12_privacy $?; fi

if [ -n "${RESTART:-}" ] && wanted t13_restart; then
    run t13_restart -e restart true; check t13_restart $?
fi

pc "rm -rf ~/$DIR"
if [ -z "${KEEP:-}" ]; then
    adb_ uninstall "$APP.test" >/dev/null 2>&1
    adb_ uninstall "$APP" >/dev/null 2>&1
fi
echo
echo "passed $PASS, failed $FAIL, skipped $SKIP"
[ $FAIL -eq 0 ]
