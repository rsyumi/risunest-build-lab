# The committed scenes with the way to the end that they had before, on both versions. Does the longer wait hide something?
set -u; set +e; mkdir -p "$EXEC_OUT"
pnpm exec playwright install --with-deps chromium webkit > "$EXEC_OUT/install.log" 2>&1 || tail -5 "$EXEC_OUT/install.log"
for v in "$@"; do
  python3 tests/browser/zzv/version.py $v || exit 1
  for spec in old new; do
    git checkout -q -- tests/browser/chatPlace.browser.spec.ts; [ $spec = old ] && cp tests/browser/zzv/base/chatPlace.txt tests/browser/chatPlace.browser.spec.ts
    timeout 2400 pnpm exec playwright test --config tests/browser/playwright.config.ts --reporter=line --repeat-each=${N:-10} --project=webkit chatPlace -g "longer last message|drawn again where it is|left at its end" > "$EXEC_OUT/helper-$v-$spec.log" 2>&1; echo "$v $spec exit $?"
    grep -a "passed\|failed" "$EXEC_OUT/helper-$v-$spec.log"; grep -a "^    \[webkit" "$EXEC_OUT/helper-$v-$spec.log" | sort | uniq -c
  done
done
git checkout -q -- src tests; true
