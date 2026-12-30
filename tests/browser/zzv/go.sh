# usage: go.sh <workers> "<specs>" "<playwright arguments>" <version>... : the scenes on each version, on this machine
set -u; set +e; mkdir -p "$EXEC_OUT"; workers=$1; specs=$2; extra=$3; shift 3
pnpm exec playwright install --with-deps chromium webkit > "$EXEC_OUT/install.log" 2>&1 || tail -5 "$EXEC_OUT/install.log"
python3 tests/browser/zzSetup.py || exit 1
for v in ${ORDER:-$*}; do
  python3 tests/browser/zzv/version.py ${v%_*} || exit 1
  export ZZ_OUT=$EXEC_OUT/$v.jsonl ZZ_VERSION=$v ZZ_WORKERS=$workers
  ( cd tests/browser && timeout 900 pnpm exec vite build --mode agent --config zz.vite.config.ts ) > "$EXEC_OUT/build-$v.log" 2>&1 || { tail -30 "$EXEC_OUT/build-$v.log"; exit 1; }
  timeout ${LIMIT:-5000} pnpm exec playwright test --config tests/browser/zz.playwright.config.ts $specs $extra > "$EXEC_OUT/test-$v.log" 2>&1; echo "$v playwright $?"
  grep -a "passed\|failed\|Error:" "$EXEC_OUT/test-$v.log" | sort | uniq -c | tail -20; wc -l "$ZZ_OUT"
done
git checkout -q -- src; rm -f tests/browser/zz.vite.config.ts
grep -m1 "model name" /proc/cpuinfo
true
