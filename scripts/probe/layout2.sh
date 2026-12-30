set -uo pipefail
pnpm exec vitest run src/lib/ChatScreens/Chat.capturePresentation.test.ts -t 'review layout' > "$EXEC_OUT/layout.log" 2>&1; echo "exit $?"
grep -E "LAYOUT|Tests |Error|✗|×" "$EXEC_OUT/layout.log" | head -80
