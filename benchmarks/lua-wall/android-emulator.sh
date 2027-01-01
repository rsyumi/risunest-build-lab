#!/usr/bin/env bash
# usage: android-emulator.sh <guest folder> <output folder>. Linux with the Android SDK, an emulator image and the NDK compilers in the environment.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); export LUA_WALL_GUEST=$(cd "$1" && pwd); mkdir -p "$2"; out=$(cd "$2" && pwd)
export CARGO_TARGET_DIR=$here/host/target
cargo build --release --locked --target x86_64-linux-android --manifest-path "$here/host/Cargo.toml" --features loops 2>&1 | tail -3
image=$(sdkmanager --list_installed 2> /dev/null | grep -o 'system-images;[^ |]*' | head -1)
echo no | avdmanager create avd -n wall -k "$image" --force > /dev/null
emulator -avd wall -no-window -no-audio -no-boot-anim -gpu swiftshader_indirect -memory 3072 > "$out/emulator.log" 2>&1 &
adb wait-for-device
for _ in $(seq 1 120); do [ "$(adb shell getprop sys.boot_completed | tr -d '\r')" = 1 ] && break; sleep 2; done
adb push "$CARGO_TARGET_DIR/x86_64-linux-android/release/lua-wall" /data/local/tmp/lua-wall > /dev/null
adb shell 'chmod 755 /data/local/tmp/lua-wall; /data/local/tmp/lua-wall android-emulator /data/local/tmp/wall/result.jsonl; echo "exit $?"'
adb pull /data/local/tmp/wall/result.jsonl "$out/android-emulator.jsonl" > /dev/null
adb emu kill > /dev/null || true
cut -c1-260 "$out/android-emulator.jsonl"
