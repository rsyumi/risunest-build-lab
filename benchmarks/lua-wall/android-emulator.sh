#!/usr/bin/env bash
# usage: android-emulator.sh <folder of the guests> <output folder> <rounds> <variant>... Linux with the Android SDK, an emulator image and the NDK compilers in the environment.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); guests=$(cd "$1" && pwd); mkdir -p "$2"; out=$(cd "$2" && pwd); rounds=$3; shift 3
export ANDROID_AVD_HOME=${RUNNER_TEMP:-/tmp}/avd; mkdir -p "$ANDROID_AVD_HOME"
echo no | avdmanager create avd -n wall -k "system-images;android-${ANDROID_EMULATOR_API:-34};google_apis;x86_64" -d pixel_6 --force > /dev/null
"$ANDROID_HOME/emulator/emulator" -avd wall -port 5554 -no-window -no-audio -no-boot-anim -no-snapshot -no-metrics -gpu swiftshader_indirect \
  -memory 4096 -cores 4 > "$out/emulator.log" 2>&1 < /dev/null &
booted() { [ "$(adb shell getprop sys.boot_completed 2> /dev/null | tr -d '\r')" = 1 ]; }
timeout 120 adb wait-for-device || { tail -30 "$out/emulator.log"; exit 1; }
for _ in $(seq 1 140); do booted && break; sleep 3; done
booted || { tail -30 "$out/emulator.log"; exit 1; }
ADB_RUN=1 LUA_WALL_TARGET_TRIPLE=x86_64-linux-android bash "$here/variants.sh" time "$guests" "$out" android "$rounds" "$@"
adb emu kill > /dev/null || true
