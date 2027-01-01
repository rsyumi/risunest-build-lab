#!/usr/bin/env bash
# run.sh <job> <minutes>: random patterns against V8 and without the memory until the time is over, with the product and
# with a memory that rests at random places.
set -euo pipefail
JOB=$1; END=$(( $(date +%s) + $2 * 60 ))
WORK=$(mktemp -d); node --version
build() {
  find crates/regress crates/regex-compat-experimental crates/core/regex -name '*.rs' -exec touch {} +
  cargo build --release --locked --manifest-path crates/core/Cargo.toml -p risunest-regex --example review_regex
  cp ${CARGO_TARGET_DIR:-crates/core/target}/release/examples/review_regex $WORK/$1
}
build product
python3 crates/core/regex/examples/review/rests.py .
build rests
GEN=crates/core/regex/examples/review/gen.mjs
node $GEN texts $WORK/texts.json
worker() {
  local w=$1 n=0 focus
  while [ "$(date +%s)" -lt $END ]; do
    case $(( (w + n) % 5 )) in 0) focus= ;; 1) focus=refs ;; 2) focus=loops ;; 3) focus=starts ;; 4) focus=behind ;; esac
    local seed=$(( JOB * 1000000 + w * 10000 + n ))
    node $GEN gen $WORK/texts.json $WORK/l$w $seed 700 $focus >> $EXEC_OUT/gen$w.txt
    cut -f3- $WORK/l$w >> $WORK/all$w
    head -200 $WORK/l$w > $WORK/s$w
    for bin in rests product; do
      $WORK/$bin compare $WORK/texts.json $WORK/l$w >> $EXEC_OUT/$bin-out$w.txt
      DUMP=$EXEC_OUT/$bin-dump$w.txt $WORK/$bin long $WORK/texts.json $WORK/s$w $seed >> $EXEC_OUT/$bin-long$w.txt
    done
    n=$((n + 1))
  done
}
for w in 0 1 2 3; do worker $w & PIDS[$w]=$!; done
for w in 0 1 2 3; do wait ${PIDS[$w]} || { echo "worker $w failed"; exit 1; }; done
echo distinct $(cat $WORK/all* | sort -u | wc -l)
for bin in rests product; do
  echo "== $bin, different from V8: $(cat $EXEC_OUT/$bin-out*.txt | grep -c '^V8' || true)"
  grep -h '^SUM' $EXEC_OUT/$bin-out*.txt | awk '{for(i=2;i<NF;i+=2){s[$i]+=$(i+1)}} END {for(k in s) print k, s[k]}'
  grep -h '^LONGSUM' $EXEC_OUT/$bin-long*.txt | awk '{for(i=2;i<NF;i+=2){s[$i]+=$(i+1)}} END {for(k in s) print "long", k, s[k]}'
  grep -hE '^(MEMORY|LONG |SHARED|REFUSED)' $EXEC_OUT/$bin-*.txt | cut -c1-600 | head -40 || true
done
