#!/usr/bin/env bash
# usage: engine.sh call|inline|none. Changes the engine of this checkout for a measurement, never for a commit: the highest
# count of instructions means no hook, and the look at the clock and the stop flag before every instruction is a call as it
# is, a call only when it is due, or left out.
set -euo pipefail
crates=$(cd "$(dirname "$0")/../../crates" && pwd); lua=$crates/lua-src-terminal/lua-5.4.9
change() { # file, old text, new text
  [ -f "$1.before" ] || cp "$1" "$1.before"
  OLD=$2 NEW=$3 perl -0pi -e 'my ($old, $new) = @ENV{"OLD", "NEW"}; my $count = s/\Q$old\E/$new/g; die "$ARGV: $count places for $old\n" if $count != 1' "$1"
}
for file in "$crates/native-lua-experimental/src/lib.rs" "$lua/lvm.c" "$lua/lrisu.c"; do [ ! -f "$file.before" ] || cp "$file.before" "$file"; done
change "$crates/native-lua-experimental/src/lib.rs" 'HookTriggers::new().every_nth_instruction(limits.instructions_per_slice)' \
  'if limits.instructions_per_slice == u32::MAX { HookTriggers::new() } else { HookTriggers::new().every_nth_instruction(limits.instructions_per_slice) }'
case $1 in
  call) ;;
  inline)
    change "$lua/lvm.c" 'lua_risu_checkpoint(L);' 'if (l_unlikely(--G(L)->risu_countdown == 0)) { G(L)->risu_countdown = 1; lua_risu_checkpoint(L); }'
    change "$lua/lrisu.c" 'if (!g->risu_reason) g->risu_reason = reason;' 'if (!g->risu_reason) g->risu_reason = reason; g->risu_countdown = 1;' ;;
  none) change "$lua/lvm.c" 'lua_risu_checkpoint(L);' '' ;;
  *) echo "unknown $1"; exit 2 ;;
esac
