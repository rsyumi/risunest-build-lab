# usage: old.sh <playwright version> <version>... : the scenes in an older WebKit, on Windows. That of 1.40 does not know content-visibility.
set -u; set +e; mkdir -p "$EXEC_OUT"; pw=$1; shift; root=$PWD; old=$RUNNER_TEMP/oldpw; [ -n "${RUNNER_TEMP:-}" ] || old=$root/../oldpw
mkdir -p $old && (cd $old && printf '{"name":"old","private":true}' > package.json && npm install --no-audit --no-fund @playwright/test@$pw > install.log 2>&1 && npx playwright install webkit >> install.log 2>&1; tail -3 install.log)
python tests/browser/zzSetup.py || python3 tests/browser/zzSetup.py || exit 1
for v in "$@"; do
  python tests/browser/zzv/version.py ${v%_*} || exit 1
  ( cd tests/browser && pnpm exec vite build --mode agent --config zz.vite.config.ts ) > "$EXEC_OUT/build-$v.log" 2>&1 || { tail -30 "$EXEC_OUT/build-$v.log"; exit 1; }
  ( cd tests/browser && exec pnpm exec vite preview --mode agent --config zz.vite.config.ts --host 127.0.0.1 --port 4391 --strictPort ) > "$EXEC_OUT/serve-$v.log" 2>&1 & server=$!
  sleep 8
  rm -rf $old/t; mkdir -p $old/t; cp tests/browser/zz*.spec.ts tests/browser/zz*Lib.ts $old/t/
  cat > $old/playwright.config.ts <<'C'
import { defineConfig } from '@playwright/test'
export default defineConfig({ testDir: './t', testMatch: 'zz*.browser.spec.ts', workers: Number(process.env.ZZ_WORKERS ?? 2), fullyParallel: true, retries: 0, timeout: 300_000, reporter: 'line',
    projects: [{ name: 'webkit', use: { browserName: 'webkit' } }], use: { headless: true, baseURL: 'http://127.0.0.1:4391', serviceWorkers: 'block', viewport: { width: 800, height: 700 } } })
C
  ( cd $old && ZZ_OUT="$EXEC_OUT/$v.jsonl" ZZ_VERSION=$v timeout 2400 npx playwright test ${SPECS:-zzcEdit} ${EXTRA:-} > "$EXEC_OUT/test-$v.log" 2>&1; echo "$v exit $?" )
  grep -a "passed\|failed\|Error:" "$EXEC_OUT/test-$v.log" | sort | uniq -c | tail; wc -l "$EXEC_OUT/$v.jsonl"
  taskkill //F //T //PID $(cat /proc/$server/winpid 2>/dev/null || echo 0) > /dev/null 2>&1; kill $server 2>/dev/null
  powershell -NoProfile -Command "Get-NetTCPConnection -LocalPort 4391 -State Listen -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id \$_.OwningProcess -Force }" > /dev/null 2>&1; sleep 2
done
git checkout -q -- src; rm -f tests/browser/zz.vite.config.ts; true
