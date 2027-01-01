#!/usr/bin/env bash
# usage: android-emulator.sh <folder of the guests> <output folder>. Linux with the Android SDK, an emulator image and the NDK compilers in the environment.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); guests=$(cd "$1" && pwd); export LUA_WALL_GUEST=$guests/guest-call; mkdir -p "$2"; out=$(cd "$2" && pwd)
export CARGO_TARGET_DIR=$here/host/target
bash "$here/engine.sh" call
cargo build --release --locked --target x86_64-linux-android --manifest-path "$here/host/Cargo.toml" --features loops,moving 2>&1 | tail -3
export ANDROID_AVD_HOME=${RUNNER_TEMP:-/tmp}/avd; mkdir -p "$ANDROID_AVD_HOME"
echo no | avdmanager create avd -n wall -k "system-images;android-${ANDROID_EMULATOR_API:-34};google_apis;x86_64" -d pixel_6 --force > /dev/null
"$ANDROID_HOME/emulator/emulator" -avd wall -port 5554 -no-window -no-audio -no-boot-anim -no-snapshot -no-metrics -gpu swiftshader_indirect \
  -memory 4096 -cores 4 > "$out/emulator.log" 2>&1 < /dev/null &
booted() { [ "$(adb shell getprop sys.boot_completed 2> /dev/null | tr -d '\r')" = 1 ]; }
timeout 120 adb wait-for-device || { tail -30 "$out/emulator.log"; exit 1; }
for _ in $(seq 1 140); do booted && break; sleep 3; done
booted || { tail -30 "$out/emulator.log"; exit 1; }
adb push "$CARGO_TARGET_DIR/x86_64-linux-android/release/lua-wall" /data/local/tmp/lua-wall > /dev/null
adb shell 'chmod 755 /data/local/tmp/lua-wall; /data/local/tmp/lua-wall android-emulator /data/local/tmp/wall/result.jsonl; echo "exit $?"'
adb pull /data/local/tmp/wall/result.jsonl "$out/android-emulator.jsonl" > /dev/null
ADB_RUN=1 bash "$here/checks.sh" "$guests" "$out" android loops+moving x86_64-linux-android
adb emu kill > /dev/null || true
cut -c1-260 "$out/android-emulator.jsonl"
