set -uo pipefail
pnpm exec vitest run src/lib/ChatScreens/Chat.capturePresentation.test.ts -t 'review' > "$RUNNER_TEMP/out.log" 2>&1; echo "exit $?"
grep -E "^LAYOUT|Tests |Error" "$RUNNER_TEMP/out.log"
