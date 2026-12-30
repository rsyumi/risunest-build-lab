# The reading place on the change, then the scenes that use both changes.
set -uo pipefail
pnpm exec playwright install --with-deps chromium webkit > "$RUNNER_TEMP/install.log" 2>&1
sed -i "s#'\*\*/chatPlace.browser.spec.ts'#'**/chatPlace.browser.spec.ts', '**/review*.browser.spec.ts'#" tests/browser/playwright.config.ts
REVIEW_MODES="${REVIEW_MODES:-change base gui edit}" pnpm exec playwright test --config tests/browser/playwright.config.ts "$1" > "$EXEC_OUT/run.log" 2>&1; echo "exit $?"
grep -E "passed|failed|did not run|Error" "$EXEC_OUT/run.log" | head -40
wc -l "$EXEC_OUT"/*.txt
