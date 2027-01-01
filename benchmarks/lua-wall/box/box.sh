#!/usr/bin/env bash
# The tests of the box, also with a memory that moves at every growth.
# usage: box.sh make <out>                two packed guests, with and without unwinding, and their generated C
#        box.sh test <guests> <label>     tests both guests, in both kinds of memory, with the compiler of CC
#        box.sh places <guests> <out>     where the memory moves during the tests, and what happens without the reading there
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd); root=$(cd "$here/../../.." && pwd); box=$root/crates/lua-box; packed=$box/guest/packed
logs=${EXEC_OUT:-/tmp}/logs; mkdir -p "$logs"
tests() { # label, features
  local log=$logs/$1.log; cargo test --manifest-path "$box/Cargo.toml" ${2:+--features $2} -- ${3:-} > "$log" 2>&1
  echo "$1: exit $?, $(grep -aoE "test result: .*ignored|signal: [0-9]+, [A-Z]+|STATUS_[A-Z_]+|0xc0000005" "$log" | sort -u | tr '\n' ' ')"
  grep -aE "^test .*FAILED|^error(:|\[)|^  left|^ right" "$log" | head -12 | cut -c1-240
}
case $1 in
  make)
    for kind in unwind abort; do
      [ $kind = abort ] || sed -i '/^panic = "abort"$/d' "$box/guest/Cargo.toml"
      bash "$box/make-guest.sh" > "$logs/make-$kind.log" 2>&1 || { tail -30 "$logs/make-$kind.log"; exit 1; }
      git -C "$root" checkout -q crates/lua-box/guest/Cargo.toml
      echo "$kind: $(grep -E "read again|bytes of" "$logs/make-$kind.log" | tr '\n' ' ')"
      mkdir -p "$2/$kind"; cp "$packed"/* "$2/$kind/"; rm -rf "$2/$kind/c"; cp -r /tmp/risunest-lua-box/c "$2/$kind/c"
    done ;;
  test)
    for kind in unwind abort; do
      mkdir -p "$packed"; cp "$2/$kind"/guest.* "$packed/"
      for memory in "" moving-memory; do tests "$3 $kind ${memory:-usual-memory}" "$memory"; done
    done ;;
  places)
    for kind in unwind abort; do
      c=$2/$kind/c; mkdir -p "$packed"; cp "$2/$kind"/guest.* "$packed/"
      python3 "$here/places.py" mark "$c" /tmp/marked && node "$here/pack.mjs" /tmp/marked "$packed/guest.br"
      tests "$kind marked" moving-memory --nocapture
      grep -aoE "MOVED [0-9]+" "$logs/$kind marked.log" | sort -u | cut -d' ' -f2 > "/tmp/moved-$kind"
      python3 "$here/places.py" count "$c" "/tmp/moved-$kind" | tee "$3/places-$kind.txt"
      for place in $(python3 "$here/places.py" some "$c" "/tmp/moved-$kind" 3); do
        python3 "$here/places.py" drop "$c" /tmp/dropped "$place" && node "$here/pack.mjs" /tmp/dropped "$packed/guest.br"
        tests "$kind without place $place" moving-memory
      done
    done ;;
esac
