#!/usr/bin/env bash
# Builds the Lua guest and translates it to C, once for each engine of engine.sh. usage: build-guest.sh <output folder> [call|inline|none]... Linux x64, Rust on the PATH.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); all=$(mkdir -p "$1" && cd "$1" && pwd); shift; [ $# -gt 0 ] || set -- call
work=${LUA_WALL_WORK:-${RUNNER_TEMP:-/tmp}/lua-wall}; mkdir -p "$work"
EMSDK_COMMIT=5ae2b4675db7bf3f066f9b2c74f6e45837e2c0dd; EMSCRIPTEN=7.0.5; WABT_COMMIT=7c8c1043fcf26dec415eafd97780737cd98be32b
if [ ! -d "$work/emsdk" ]; then git clone -q https://github.com/emscripten-core/emsdk.git "$work/emsdk"; fi
(cd "$work/emsdk" && git checkout -q "$EMSDK_COMMIT" && ./emsdk install "$EMSCRIPTEN" > /dev/null && ./emsdk activate "$EMSCRIPTEN" > /dev/null)
if [ ! -x "$work/wabt/build/wasm2c" ]; then
  git clone -q https://github.com/WebAssembly/wabt.git "$work/wabt"
  (cd "$work/wabt" && git checkout -q "$WABT_COMMIT" && git submodule -q update --init third_party/picosha2 third_party/simde 2> /dev/null || git submodule -q update --init
   cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTS=OFF -DBUILD_LIBWASM=OFF > /dev/null && cmake --build build -j4 --target wasm2c wasm2wat wasm-objdump wasm-validate > /dev/null)
fi
# shellcheck disable=SC1091
source "$work/emsdk/emsdk_env.sh" 2> /dev/null
rustup target add wasm32-unknown-emscripten
emcc --version | head -1; git -C "$work/wabt" rev-parse HEAD; rustc --version
PATH="$work/wabt/build:$PATH"
for check in "$@"; do
out=$all/guest-$check; mkdir -p "$out"; bash "$here/engine.sh" "$check"
export CARGO_TARGET_DIR="$work/target-$check"
cargo build --release --locked --target wasm32-unknown-emscripten --manifest-path "$here/guest/Cargo.toml"
emcc "$CARGO_TARGET_DIR/wasm32-unknown-emscripten/release/liblua_wall_guest.a" -o "$out/guest.wasm" -O3 -fwasm-exceptions -sSUPPORT_LONGJMP=wasm \
  -sSTANDALONE_WASM=1 --no-entry -sEXPORTED_FUNCTIONS=_wall_alloc,_wall_free,_wall_call -sALLOW_MEMORY_GROWTH=1 -sMAXIMUM_MEMORY=335544320 \
  -sINITIAL_MEMORY=4194304 -sSTACK_SIZE=1048576 -sABORTING_MALLOC=0 -sERROR_ON_UNDEFINED_SYMBOLS=0 ${LUA_WALL_FLAGS:-}
ls -l "$out"
wasm-objdump -x -j Import "$out/guest.wasm"; wasm-objdump -x -j Export "$out/guest.wasm"
wasm2c "$out/guest.wasm" -n guest --num-outputs=8 -o "$out/guest.c"
# Every backward jump passes one of these labels.
sed -i -E 's/^( *var_L[0-9]+:) *$/\1 WALL_LOOP/' "$out"/guest_*.c
cat "$here/host/c/generated.h" >> "$out/guest-impl.h"
mkdir -p "$out/runtime"; cp "$work"/wabt/wasm2c/wasm-rt*.[chi]* "$out/runtime/"; cp "$work/wabt/LICENSE" "$out/runtime/LICENSE"
ls -l "$out" "$out/runtime"
done
bash "$here/engine.sh" call
