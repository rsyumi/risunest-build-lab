#!/usr/bin/env bash
# usage: checks.sh <folder with guest-call, guest-inline, guest-none> <output folder> <label> <variant> [target]. Builds the three engines of engine.sh and times
# them in turns. With ADB_RUN set the programs run on the connected Android device.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); guests=$(cd "$1" && { pwd -W 2> /dev/null || pwd; }); mkdir -p "$2"; out=$(cd "$2" && pwd); label=$3; variant=$4; target=${5:-}
case "+$variant+" in *+clang+*) LUA_WALL_CC=$([ "${OS:-}" = Windows_NT ] && echo clang-cl || echo clang); export LUA_WALL_CC ;; esac
suffix=; [ "${OS:-}" != Windows_NT ] || suffix=.exe
for check in call inline none; do
  bash "$here/engine.sh" $check
  LUA_WALL_GUEST=$guests/guest-$check CARGO_TARGET_DIR=$here/host/target-$check \
    cargo build --release --locked --manifest-path "$here/host/Cargo.toml" --features loops,moving ${target:+--target "$target"} 2>&1 | tail -2
  cp "$here/host/target-$check/${target:+$target/}release/lua-wall$suffix" "$here/host/lua-wall-$check$suffix"
  [ -z "${ADB_RUN:-}" ] || { adb push "$here/host/lua-wall-$check" "/data/local/tmp/lua-wall-$check" > /dev/null; adb shell chmod 755 "/data/local/tmp/lua-wall-$check"; }
done
bash "$here/engine.sh" call; rm -rf "$here"/host/target-*
for round in 1 2 3; do
  for check in $(case $round in 1) echo call inline none ;; 2) echo inline none call ;; *) echo none call inline ;; esac); do
    if [ -n "${ADB_RUN:-}" ]; then
      adb shell "/data/local/tmp/lua-wall-$check $label/$check /data/local/tmp/wall/$check.jsonl brief; echo exit \$?"; adb shell cat "/data/local/tmp/wall/$check.jsonl" >> "$out/$label-checks.jsonl"
    else
      "$here/host/lua-wall-$check$suffix" "$label/$check" "$out/one.jsonl" brief || echo "exit $?"; cat "$out/one.jsonl" >> "$out/$label-checks.jsonl"; rm "$out/one.jsonl"
    fi
  done
done
grep '"name":"\(arithmetic\|html\)' "$out/$label-checks.jsonl" | cut -c1-240
rm -f "$here"/host/lua-wall-*
