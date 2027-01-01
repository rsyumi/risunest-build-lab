#!/usr/bin/env bash
# Builds variants of both engines and times them in turns in one job.
# usage: variants.sh guests <folder> <variant>...                                 Linux, makes <folder>/<guest variant>/guest
#        variants.sh time <folder of the guests> <output> <label> <rounds> <variant>...
# A variant is `base` or a + list of changes. Those that begin with h- concern only the C that the host compiles.
# LUA_WALL_TARGET_TRIPLE and ADB_RUN build for the connected Android device and run there.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); root=$(cd "$here/../.." && pwd); lua=$root/crates/lua-src-terminal
change() { # file, old text, new text: exactly one place
  OLD=$2 NEW=$3 perl -0pi -e 's/\r\n/\n/g; my ($old, $new) = @ENV{"OLD", "NEW"}; my $count = s/\Q$old\E/$new/g; die "$ARGV: $count places for $old\n" if $count != 1' "$1"
}
guest_of() { local own; own=$(tr + '\n' <<< "$1" | { grep -v '^h-' || true; } | paste -sd+); echo "${own:-base}"; }
apply() {
  git -C "$root" checkout -q -- crates benchmarks/lua-wall/guest
  unset LUA_WALL_OUTPUTS LUA_WALL_LINK LUA_WALL_PLAIN LUA_WALL_FLAGS LUA_WALL_OPT; features=loops,moving; local=
  for one in $(tr + ' ' <<< "$1"); do
    case $one in
      base|h-same) ;;
      cached)
        change "$lua/lua-5.4.9/lvm.c" '  luaR_checkpoint(L); \' '  if (l_unlikely(--g->risu_countdown == 0)) luaR_due(L); \'
        change "$lua/lua-5.4.9/lvm.c" $'  int trap;\n#if LUA_USE_JUMPTABLE' $'  int trap;\n  global_State *const g = G(L);\n#if LUA_USE_JUMPTABLE' ;;
      nolook) change "$lua/lua-5.4.9/lvm.c" '  luaR_checkpoint(L); \' ' \' ;;
      mimalloc|emmalloc) export LUA_WALL_LINK="${LUA_WALL_LINK:-} -sMALLOC=$one" ;;
      one) export LUA_WALL_OUTPUTS=1 ;;
      names) export LUA_WALL_LINK="${LUA_WALL_LINK:-} --profiling-funcs" ;;
      h-local) local=1 ;;
      h-noloops) features=moving ;;
      h-plain) export LUA_WALL_PLAIN=1 ;;
      h-O3) export LUA_WALL_OPT=3 ;;
      *) [ -f "$here/variants/$one.patch" ] || { echo "unknown change $one"; exit 2; }; git -C "$root" apply "$here/variants/$one.patch" ;;
    esac
  done
  touch "$lua/src/lib.rs"
}
# The translator keeps the size of the memory in a local variable and reads it again wherever the memory may have grown. Here the address as well.
refresh_base() {
  sed -i -E 's/^( *)uint8_t\* const wasm_rt_local_memory_base = /\1uint8_t* wasm_rt_local_memory_base = /; s/^( *)wasm_rt_local_memory_size = \(&instance->w2c_memory\)->size;/& wasm_rt_local_memory_base = (\&instance->w2c_memory)->data;/' "$1"/guest_*.c
  sed -i 's/#if WASM_RT_USE_LOCAL_MEMORY_BASE_SIZE \&\& WASM_RT_USE_MMAP/#if WASM_RT_USE_LOCAL_MEMORY_BASE_SIZE/' "$1/guest-impl.h"
  echo "refreshed in $(cat "$1"/guest_*.c | grep -c 'size; wasm_rt_local_memory_base = ') of $(cat "$1"/guest_*.c | grep -c '^ *wasm_rt_local_memory_size = ') places"
}
action=$1; folder=$(mkdir -p "$2" && cd "$2" && { pwd -W 2> /dev/null || pwd; }); shift 2
if [ "$action" = guests ]; then
  for variant in "$@"; do
    own=$(guest_of "$variant"); [ ! -d "$folder/$own" ] || continue
    apply "$own"; bash "$here/build-guest.sh" "$folder/$own" > "$folder/$own.log" 2>&1 || { tail -40 "$folder/$own.log"; exit 1; }
    echo "$own: $(stat -c %s "$folder/$own/guest/guest.wasm") bytes of WebAssembly"
  done
  exit
fi
mkdir -p "$1"; out=$(cd "$1" && pwd); label=$2; rounds=$3; shift 3
suffix=; compiler=clang; [ "${OS:-}" != Windows_NT ] || { suffix=.exe; compiler=clang-cl; }
case "$(uname -s)" in Darwin) ;; *) [ -n "${LUA_WALL_TARGET_TRIPLE:-}" ] || export LUA_WALL_CC=$compiler ;; esac
export CARGO_TARGET_DIR=${LUA_WALL_TARGET:-$here/host/target}
programs=$here/host/programs; mkdir -p "$programs"
for variant in "$@"; do
  apply "$variant"; own=$folder/$(guest_of "$variant")/guest
  if [ -n "$local" ]; then rm -rf "$here/host/local-$variant"; cp -r "$own" "$here/host/local-$variant"; own=$(cd "$here/host/local-$variant" && { pwd -W 2> /dev/null || pwd; }); refresh_base "$own"; fi
  started=$SECONDS
  LUA_WALL_GUEST=$own cargo build --release --locked --manifest-path "$here/host/Cargo.toml" --features "$features" ${LUA_WALL_TARGET_TRIPLE:+--target "$LUA_WALL_TARGET_TRIPLE"} 2>&1 | { grep -v "Compiling\|Download" || true; } | tail -3
  cp "$CARGO_TARGET_DIR/${LUA_WALL_TARGET_TRIPLE:+$LUA_WALL_TARGET_TRIPLE/}release/lua-wall$suffix" "$programs/$variant$suffix"
  echo "$variant: $((SECONDS - started)) s, $(stat -c %s "$programs/$variant$suffix" 2> /dev/null || stat -f %z "$programs/$variant") bytes"
  [ -z "${ADB_RUN:-}" ] || { adb push "$programs/$variant" "/data/local/tmp/$variant" > /dev/null; adb shell chmod 755 "/data/local/tmp/$variant"; }
done
apply base
order=("$@")
for round in $(seq "$rounds"); do
  for variant in "${order[@]}"; do
    if [ -n "${ADB_RUN:-}" ]; then
      adb shell "/data/local/tmp/$variant $variant /data/local/tmp/one.jsonl brief" < /dev/null || echo "$variant: exit $?"; adb shell cat /data/local/tmp/one.jsonl < /dev/null | tr -d '\r' >> "$out/$label.jsonl"
    else
      "$programs/$variant$suffix" "$variant" "$out/one.jsonl" brief || echo "$variant: exit $?"; cat "$out/one.jsonl" >> "$out/$label.jsonl"; rm "$out/one.jsonl"
    fi
  done
  order=("${order[@]:1}" "${order[0]}")
done
python3 "$here/compare.py" "$out/$label.jsonl" || python "$here/compare.py" "$out/$label.jsonl"
