#!/usr/bin/env bash
# usage: run.sh <guest folder> <output folder> <label> <variant>...; a variant is a + list of bounds, guard, loops, moving, O3, clang.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); export LUA_WALL_GUEST=$(cd "$1" && { pwd -W 2> /dev/null || pwd; }); mkdir -p "$2"; out=$(cd "$2" && pwd); label=$3; shift 3
export CARGO_TARGET_DIR=${LUA_WALL_TARGET:-$here/host/target}
bash "$here/engine.sh" call
for variant in "$@"; do
  features=(); unset LUA_WALL_OPT LUA_WALL_CC
  case "+$variant+" in *+guard+*) features+=(guard) ;; esac
  case "+$variant+" in *+loops+*) features+=(loops) ;; esac
  case "+$variant+" in *+moving+*) features+=(moving) ;; esac
  case "+$variant+" in *+O3+*) export LUA_WALL_OPT=3 ;; esac
  case "+$variant+" in *+clang+*) LUA_WALL_CC=$([ "${OS:-}" = Windows_NT ] && echo clang-cl || echo clang); export LUA_WALL_CC ;; esac
  started=$SECONDS
  cargo build --release --locked --manifest-path "$here/host/Cargo.toml" --features "${features[*]:-}" 2>&1 | grep -v "^ *Compiling\|^ *Download" | tail -30
  echo "$label $variant built in $((SECONDS - started)) s"
  binary=$CARGO_TARGET_DIR/release/lua-wall; [ "${OS:-}" != Windows_NT ] || binary=$binary.exe; ls -l "$binary"
  "$binary" "$label/$variant" > "$out/$label-${variant//+/-}.jsonl" 2> "$out/$label-${variant//+/-}.err" && echo "exit 0" || { echo "exit $?"; tail -5 "$out/$label-${variant//+/-}.err"; }
  grep -v '"name":"\(late\|recurse\|fault\|use\)' "$out/$label-${variant//+/-}.jsonl" | cut -c1-260
  grep -c '"ok":true' "$out/$label-${variant//+/-}.jsonl" || true; grep '"ok":false' "$out/$label-${variant//+/-}.jsonl" | cut -c1-400 || true
done
