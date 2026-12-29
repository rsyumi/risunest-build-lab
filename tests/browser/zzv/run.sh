# usage: run.sh <workers> "<specs>" <version>...
set -u; set +e; mkdir -p "$EXEC_OUT"; workers=$1; specs=$2; shift 2
pnpm exec playwright install --with-deps chromium webkit > "$EXEC_OUT/install.log" 2>&1
python3 tests/browser/zzSetup.py || exit 1
for v in "$@"; do
  cp tests/browser/zzv/$v.txt src/lib/ChatScreens/Chats.svelte
  export ZZ_OUT=$EXEC_OUT/$v.jsonl ZZ_VERSION=$v ZZ_WORKERS=$workers
  ( [ "${v%log}" != "$v" ] && export TAURI_ENV_DEBUG=true; cd tests/browser && timeout 900 pnpm exec vite build --mode agent --config zz.vite.config.ts ) > "$EXEC_OUT/build-$v.log" 2>&1 || { tail -30 "$EXEC_OUT/build-$v.log"; exit 1; }
  timeout 5000 pnpm exec playwright test --config tests/browser/zz.playwright.config.ts $specs ${EXTRA:-} > "$EXEC_OUT/test-$v.log" 2>&1; echo "$v playwright $?"
  grep -a "passed\|failed\|Error:" "$EXEC_OUT/test-$v.log" | sort | uniq -c | tail -20; wc -l "$ZZ_OUT"
done
git checkout -q -- src/lib/ChatScreens/Chats.svelte; rm -f tests/browser/zz.vite.config.ts
true
