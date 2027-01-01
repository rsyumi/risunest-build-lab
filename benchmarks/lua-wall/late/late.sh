#!/usr/bin/env bash
# usage: late.sh <out>   before and after the change of the clock, in turns in one job
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd); root=$(cd "$here/../../.." && pwd); out=$1; mkdir -p "$out"
for form in after before; do
  [ $form = after ] || git -C "$root" apply "$here/before.patch"
  bash "$root/crates/lua-box/make-guest.sh" > "$out/guest-$form.log" 2>&1 || { tail -20 "$out/guest-$form.log"; exit 1; }
  cargo build --release --manifest-path "$here/Cargo.toml" 2>&1 | tail -1
  cp "${CARGO_TARGET_DIR:-$here/target}/release/lua-late" "$out/late-$form"
done
git -C "$root" checkout -q crates
for turn in 1 2; do for form in before after; do "$out/late-$form" "$form $turn"; done; done | tee "$out/late.tsv"
