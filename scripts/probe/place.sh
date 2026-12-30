export REVIEW_MAIN=1
set -uo pipefail
pnpm exec playwright install --with-deps chromium webkit > "$RUNNER_TEMP/install.log" 2>&1
sed -i "s#'\*\*/chatPlace.browser.spec.ts'#'**/chatPlace.browser.spec.ts', '**/reviewPlace.browser.spec.ts'#" tests/browser/playwright.config.ts
pnpm exec playwright test --config tests/browser/playwright.config.ts reviewPlace > "$EXEC_OUT/place.log" 2>&1; echo "exit $?"
grep -E "^PLACE|^ERRORS|passed|failed|Error" "$EXEC_OUT/place.log"
