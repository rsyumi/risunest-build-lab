# usage: breaks.sh <unit|browser> <version>... : which of the committed tests fail when a line is broken
set -u; set +e; mkdir -p "$EXEC_OUT"; how=$1; shift
[ $how = browser ] && { pnpm exec playwright install --with-deps chromium webkit > "$EXEC_OUT/install.log" 2>&1 || tail -5 "$EXEC_OUT/install.log"; }
for v in "$@"; do
  python3 tests/browser/zzv/version.py $v || exit 1
  if [ $how = unit ]; then timeout 900 pnpm exec vitest run src/lib/ChatScreens/Chats.test.ts src/lib/ChatScreens/Chats.chatViewEvents.svelte.test.ts src/lib/ChatScreens/Chat.windowedInteractions.test.ts > "$EXEC_OUT/unit-$v.log" 2>&1; echo "unit $v exit $?"; grep -a "FAIL\|Tests " "$EXEC_OUT/unit-$v.log" | sort -u | head -20
  else timeout 1500 pnpm exec playwright test --config tests/browser/playwright.config.ts --reporter=line chatPlace chatRendering ${EXTRA:-} > "$EXEC_OUT/browser-$v.log" 2>&1; echo "browser $v exit $?"; grep -a "^  *\[\|passed\|failed" "$EXEC_OUT/browser-$v.log" | sort -u | tail -25; fi
done
git checkout -q -- src; true
