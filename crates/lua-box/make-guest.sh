#!/usr/bin/env bash
# Makes guest/packed: the guest as WebAssembly, translated to C, with the parts of the translator's runtime it needs.
# usage: make-guest.sh. Linux x64 with rustup, git, CMake, a C++ compiler, Python 3 and xz.
# The tools stay in ~/.cache/risunest-lua-box. Equal sources give equal bytes, on any machine.
set -euo pipefail
# The guest does not unwind, and the errors of Lua pass through its Rust functions all the same. That rests on this compiler.
RUST=1.97.1
EMSDK_COMMIT=5ae2b4675db7bf3f066f9b2c74f6e45837e2c0dd
EMSCRIPTEN=7.0.5
WABT_COMMIT=7c8c1043fcf26dec415eafd97780737cd98be32b
[ "$(uname -sm)" = "Linux x86_64" ] || { echo "make-guest.sh needs Linux x64"; exit 2; }
# A shell that did not read the profile does not find rustup.
PATH=$PATH:${CARGO_HOME:-$HOME/.cargo}/bin
crate=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tools=${XDG_CACHE_HOME:-$HOME/.cache}/risunest-lua-box
mkdir -p "$tools"

emsdk=$tools/emsdk-$EMSDK_COMMIT
if [ ! -f "$emsdk/ready" ]; then
  rm -rf "$emsdk"
  git clone -q https://github.com/emscripten-core/emsdk.git "$emsdk"
  git -C "$emsdk" checkout -q "$EMSDK_COMMIT"
  EMSDK_KEEP_DOWNLOADS=1 "$emsdk/emsdk" install "$EMSCRIPTEN" > "$tools/emsdk.log" || { tail -20 "$tools/emsdk.log"; exit 1; }
  (cd "$emsdk/downloads" && sha256sum --check --strict --quiet) <<'SUMS'
7f9040402eddaa48a673ba1d4268a83b3271222fe6534d7d579f8607e715ebd0  0c579737e35d4ae5609d3984dbda51ac113f7dff-wasm-binaries.tar.xz
14b342e71204f811bde6153be8e04b62aef63c236fef92b55f9c83154b409647  node-v24.19.0-linux-x64.tar.xz
SUMS
  "$emsdk/emsdk" activate "$EMSCRIPTEN" > /dev/null
  touch "$emsdk/ready"
fi
wabt=$tools/wabt-$WABT_COMMIT
if [ ! -f "$wabt/ready" ]; then
  rm -rf "$wabt"
  git clone -q https://github.com/WebAssembly/wabt.git "$wabt"
  git -C "$wabt" checkout -q "$WABT_COMMIT"
  git -C "$wabt" submodule -q update --init third_party/picosha2 third_party/simde
  cmake -S "$wabt" -B "$wabt/build" -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTS=OFF -DBUILD_LIBWASM=OFF > "$tools/wabt.log"
  cmake --build "$wabt/build" -j "$(nproc)" --target wasm2c >> "$tools/wabt.log" || { tail -20 "$tools/wabt.log"; exit 1; }
  touch "$wabt/ready"
fi
rustup toolchain install "$RUST" --profile minimal --target wasm32-unknown-emscripten --no-self-update
node=$(echo "$emsdk"/node/*/bin/node)

# The names of functions, and with them their order, depend on where the sources are. So they are always built in the same place.
work=/tmp/risunest-lua-box
exec 9> "$work.lock"
flock 9
rm -rf "$work"
mkdir "$work" "$work/c"
"$node" "$crate/guest.mjs" stage "$work/source"
clean() {
  env -i HOME="$HOME" LC_ALL=C PATH="$emsdk:$emsdk/upstream/emscripten:$(dirname "$node"):$(dirname "$(command -v rustup)"):/usr/bin:/bin" EMSDK="$emsdk" \
    ${RUSTUP_HOME:+RUSTUP_HOME="$RUSTUP_HOME"} RUSTUP_TOOLCHAIN="$RUST" CARGO_HOME="$work/cargo" CARGO_TARGET_DIR="$work/target" \
    RUSTFLAGS="--remap-path-prefix=$work=/box" "$@"
}
clean cargo build --release --locked --target wasm32-unknown-emscripten --manifest-path "$work/source/crates/lua-box/guest/Cargo.toml"
clean emcc "$work/target/wasm32-unknown-emscripten/release/liblua_box_guest.a" -o "$work/guest.wasm" \
  -O3 -fwasm-exceptions -sSUPPORT_LONGJMP=wasm -sSTANDALONE_WASM=1 --no-entry -sERROR_ON_UNDEFINED_SYMBOLS=0 \
  -sEXPORTED_FUNCTIONS=_box_alloc,_box_call \
  -sINITIAL_MEMORY=4194304 -sMAXIMUM_MEMORY=1073741824 -sALLOW_MEMORY_GROWTH=1 -sABORTING_MALLOC=0 -sSTACK_SIZE=1048576
clean "$wabt/build/wasm2c" "$work/guest.wasm" -n guest --num-outputs=8 -o "$work/c/guest.c"
# Every jump back passes one of these labels.
sed -i -E 's/^( *var_L[0-9]+:) *$/\1 BOX_LOOP/' "$work"/c/guest_*.c
"$node" "$crate/keep-address.mjs" "$work/c"
echo '#include "generated.h"' >> "$work/c/guest-impl.h"
for name in wasm-rt.h wasm-rt-impl.h wasm-rt-impl.c wasm-rt-impl-tableops.inc wasm-rt-exceptions.h wasm-rt-exceptions-impl.c; do
  cp "$wabt/wasm2c/$name" "$work/c/"
done
"$node" "$crate/guest.mjs" pack "$work" "rust $RUST" "emsdk $EMSDK_COMMIT" "emscripten $EMSCRIPTEN" "wabt $WABT_COMMIT"
