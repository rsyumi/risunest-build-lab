#!/usr/bin/env bash
# run.sh <job> <minutes>: random patterns against V8 and without the memory until the time is over.
set -euo pipefail
JOB=$1; END=$(( $(date +%s) + $2 * 60 ))
cargo build --release --locked --manifest-path crates/core/Cargo.toml -p risunest-regex --example review_regex
BIN=${CARGO_TARGET_DIR:-crates/core/target}/release/examples/review_regex
GEN=crates/core/regex/examples/review/gen.mjs
WORK=$(mktemp -d); node --version
node $GEN texts $WORK/texts.json
worker() {
  local w=$1 n=0 focus
  while [ "$(date +%s)" -lt $END ]; do
    case $(( (w + n) % 4 )) in 0) focus= ;; 1) focus=refs ;; 2) focus=loops ;; 3) focus=starts ;; esac
    local seed=$(( JOB * 1000000 + w * 10000 + n ))
    node $GEN gen $WORK/texts.json $WORK/l$w $seed 1500 $focus >> $EXEC_OUT/gen$w.txt
    cut -f3- $WORK/l$w >> $WORK/all$w
    $BIN compare $WORK/texts.json $WORK/l$w >> $EXEC_OUT/out$w.txt
    head -250 $WORK/l$w > $WORK/s$w
    DUMP=$EXEC_OUT/dump$w.txt $BIN long $WORK/texts.json $WORK/s$w $seed >> $EXEC_OUT/long$w.txt
    n=$((n + 1))
  done
}
for w in 0 1 2 3; do worker $w & PIDS[$w]=$!; done
for w in 0 1 2 3; do wait ${PIDS[$w]} || { echo "worker $w failed"; exit 1; }; done
echo distinct $(cat $WORK/all* | sort -u | wc -l)
grep -h -c '^V8' $EXEC_OUT/out*.txt || true
grep -h '^SUM' $EXEC_OUT/out*.txt | awk '{for(i=2;i<NF;i+=2){s[$i]+=$(i+1)}} END {for(k in s) print k, s[k]}'
grep -h '^LONGSUM' $EXEC_OUT/long*.txt | awk '{for(i=2;i<NF;i+=2){s[$i]+=$(i+1)}} END {for(k in s) print "long", k, s[k]}'
grep -hE '^(MEMORY|LONG |SHARED|REFUSED)' $EXEC_OUT/*.txt | cut -c1-600 | head -40 || true
