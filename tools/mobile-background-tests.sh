#!/usr/bin/env bash
# The Android app with a session in the background (SessionService, the reopen after a
# loss), tested automatically on an EMULATOR against a real computer running the agent
# (mobile/android/app/src/androidTest/.../BackgroundSessionTest.kt). Some tests change
# device settings (rotation, font size, airplane mode): never on a phone someone uses.
#
# Build the test app next to the installed one, as for mobile-session-tests.sh:
#   cd mobile/android && ./gradlew assembleDebug assembleDebugAndroidTest -PnuviraIdSuffix=.test
# A computer without a screen to capture works: an agent started with --synthetic, e.g.
#   nuvira agent --server HOST --password PW --identity /tmp/t/device.key --synthetic 1280x720@30
#
# Environment:
#   SERIAL     adb serial of the emulator
#   PC, PC_KEY ssh destination of the computer and its key (for its agent's log)
#   PC_LOG     the agent's log there (default: the user journal)
#   TARGET, PASSWORD, SERVER   the computer's ID, its permanent password, the server
#   LONG=1     also the test of more than 5 minutes away (about 6 minutes)
#   TESTS      which tests (default: all), e.g. "b01_homeAndBack b06_networkLostWhileAway"
set -u
ADB=${ADB:-adb}
SERIAL=${SERIAL:?SERIAL}; PC=${PC:?PC}
TARGET=${TARGET:?TARGET}; PASSWORD=${PASSWORD:?PASSWORD}; SERVER=${SERVER:-}
HERE=$(cd "$(dirname "$0")/.." && pwd)
OUT=$HERE/mobile/android/app/build/outputs/apk
command -v cygpath >/dev/null && OUT=$(cygpath -m "$OUT")
APP=dev.nuvirahub.app.test
RUNNER=$APP.test/androidx.test.runner.AndroidJUnitRunner
CLASS=dev.nuvirahub.app.BackgroundSessionTest

adb_() { MSYS_NO_PATHCONV=1 "$ADB" -s "$SERIAL" "$@"; }
pc() { ssh -o BatchMode=yes ${PC_KEY:+-i "$PC_KEY"} "$PC" "$@"; }
pc_log() { # since (epoch seconds)
    if [ -n "${PC_LOG:-}" ]; then
        pc "awk -v s=\"\$(date -u -d @$1 +%Y-%m-%dT%H:%M:%S)\" 'substr(\$1,1,19) >= s' $PC_LOG"
    else
        pc "journalctl --user --since '@$1' --no-pager -o cat 2>/dev/null"
    fi
}

PASS=0; FAIL=0; SKIP=0
check() {
    case $2 in
        0) PASS=$((PASS+1)); echo "PASS  $1 ${3:-}" ;;
        2) SKIP=$((SKIP+1)); echo "SKIP  $1 ${3:-}" ;;
        *) FAIL=$((FAIL+1)); echo "FAIL  $1 ${3:-}" ;;
    esac
}
wanted() { [ -z "${TESTS:-}" ] || [[ " $TESTS " == *" $1 "* ]]; }

for apk in "$OUT/debug/app-debug.apk" "$OUT/androidTest/debug/app-debug-androidTest.apk"; do
    [ -f "$apk" ] || { echo "missing $apk: build with -PnuviraIdSuffix=.test"; exit 2; }
done
adb_ shell getprop ro.kernel.qemu | grep -q 1 || { echo "$SERIAL is not an emulator"; exit 2; }
adb_ install -r -t "$OUT/debug/app-debug.apk" >/dev/null || exit 2
adb_ install -r -t "$OUT/androidTest/debug/app-debug-androidTest.apk" >/dev/null || exit 2

run() { # test, extra args...
    local t=$1; shift
    local out code
    out=$(adb_ shell am instrument -w -r -e class "$CLASS#$t" -e target "'$TARGET'" -e password "'$PASSWORD'" -e server "'$SERVER'" "$@" "$RUNNER" 2>&1 | tr -d '\r')
    code=$(grep "^INSTRUMENTATION_STATUS_CODE:" <<<"$out" | tail -1 | awk '{print $2}')
    case $code in
        0) return 0 ;;
        -4) return 2 ;;
    esac
    grep -E "^(INSTRUMENTATION_STATUS: stack=)?[a-zA-Z.]*(Error|Exception)" <<<"$out" | head -3 >&2
    return 1
}

# Each test, then what the computer saw: the sessions it ended, and for the network
# test the reopen with the token (no new confirmation).
for t in b01_homeAndBack b02_backFromNotification b03_endFromNotification b04_rotateWhileAway \
    b05_pageRecreated b06_networkLostWhileAway b07_longAway b08_filePicker; do
    wanted "$t" || continue
    extra=()
    if [ "$t" = b07_longAway ]; then
        [ "${LONG:-}" = 1 ] || { check "$t" 2 "(LONG=1 not given)"; continue; }
        extra=(-e long true)
    fi
    since=$(date +%s)
    run "$t" "${extra[@]}"; s=$?
    sleep 3
    log=$(pc_log "$since")
    ended=$(grep -c "session ended" <<<"$log")
    detail="(computer: $ended session(s) ended"
    if [ "$t" = b06_networkLostWhileAway ]; then
        if grep -q "reopened without asking again" <<<"$log"; then detail+=", reopened with the token"; else [ $s -eq 0 ] && s=1; detail+=", NOT reopened with the token"; fi
    fi
    # Every session the test opened is over on the computer's side too (no ghost session).
    [ $s -eq 0 ] && [ "$ended" -lt 1 ] && s=1
    check "$t" $s "$detail)"
done

[ "${KEEP:-}" = 1 ] || { adb_ uninstall "$APP.test" >/dev/null; adb_ uninstall "$APP" >/dev/null; }
echo "passed $PASS, failed $FAIL, skipped $SKIP"
[ $FAIL -eq 0 ]
