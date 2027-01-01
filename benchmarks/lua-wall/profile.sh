#!/usr/bin/env bash
# Where the time of each task goes, by function. usage: profile.sh <output folder> [variant]. Linux with perf.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); mkdir -p "$1"; out=$(cd "$1" && pwd); variant=${2:-names}
export CARGO_PROFILE_RELEASE_DEBUG=1 CARGO_PROFILE_RELEASE_STRIP=none
bash "$here/variants.sh" guests "$here/host/profiled" "$variant"
bash "$here/variants.sh" time "$here/host/profiled" "$here/host/profiled" profile 1 "$variant" > "$out/time.log"
sudo sysctl -q kernel.perf_event_paranoid=-1 kernel.kptr_restrict=0
program=$here/host/programs/$variant
for task in arithmetic html json_case calls states full_chat big_value objects promises matches start; do
  for form in native wall; do
    perf record -q -F 1500 -g -o "$here/host/perf.data" "$program" profile "$here/host/one.jsonl" "only:$task:$form:3" > /dev/null 2>&1
    { echo "=== $task $form"; perf report -i "$here/host/perf.data" --no-children -g none --percent-limit 0.7 --stdio 2> /dev/null | grep -v '^#' | grep -v '^$' | sed -E 's/ +[a-z-]+ +\[/ [/; s/ +$//' | cut -c1-150 | head -28; } >> "$out/profile.txt"
  done
done
