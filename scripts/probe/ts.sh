# Scenarios on the change and on the base, then the tests against broken lines.
set -uo pipefail
FILES="src/ts/storage/persistentDataRuntime.nativeGeneration.test.ts src/ts/conversationViewportSource.test.ts src/ts/storage/activeConversationSession.test.ts src/lib/ChatScreens/ChatBody.inlayLifecycle.test.ts src/lib/ChatScreens/Chats.test.ts"
run() { pnpm exec vitest run "$@" > "$RUNNER_TEMP/out.log" 2>&1; code=$?; sed -i 's/\x1b\[[0-9;]*m//g' "$RUNNER_TEMP/out.log"; return $code; }
echo "== change"; run src/ts/storage/persistentDataRuntime.nativeGeneration.test.ts -t 'review scenarios' || true; grep -E "^RS|✗|×|FAIL|Error:|Tests " "$RUNNER_TEMP/out.log" | head -60
mutate() { # name, file, python expression over s
  python3 - "$2" "$3" <<'PY' || { echo "$1: NOT APPLIED"; return; }
import sys
p, change = sys.argv[1], sys.argv[2]
s = open(p, encoding='utf-8', newline='').read()
old, new = change.split('=>>')
assert s.count(old) == 1, (s.count(old), old)
open(p, 'w', encoding='utf-8', newline='').write(s.replace(old, new))
PY
  run $FILES -t '^(?!.*review scenarios)'; code=$?
  echo "== $1: exit $code, $(grep -E '^ +Tests ' "$RUNNER_TEMP/out.log" | tail -1)"; grep -E "^ +FAIL|^ FAIL" "$RUNNER_TEMP/out.log" | sort -u | head -4 | cut -c1-260
  git checkout -q -- "$2"
}
R=src/ts/storage/persistentDataRuntime.ts
run $FILES -t '^(?!.*review scenarios)'; echo "== nothing broken: exit $?, $(grep -E '^ +Tests ' "$RUNNER_TEMP/out.log" | tail -1)"
mutate viewport-keeps-rows src/ts/conversationViewportSource.ts ' || event.projectedVariablesOnly=>>'
mutate any-conversation-field $R "selectedFields?.size === 1 && selectedFields.has('scriptstate')=>>selectedFields?.has('scriptstate') === true"
mutate window-any-base $R 'commit.base === shown && shown + 1 === lease.revision && lease.revision === commit.revision &&=>>'
mutate window-any-keys $R 'commit.affectedUnitKeys.length === 1 && keys.size === 1 &&=>>'
mutate window-foreign $R '!commit.foreign && !pendingStoredReceiveRecovery && !commit.replyId &&=>>'
mutate window-never $R 'const changes = variablesOnly ? []=>>const changes = false ? []'
mutate readers-always $R 'return before && dependencies.state.afterChatVariablesChange ? workingSet.activeConversationViewportSource ?? undefined : undefined=>>return workingSet.activeConversationViewportSource ?? undefined'
mutate session-other-object src/ts/storage/activeConversationSession.ts 'variablesOnly && replacement === this.conversation=>>variablesOnly'
mutate body-pending-tracked src/lib/ChatScreens/ChatBody.svelte 'if (pending !== reads) pending.markUntracked()=>>'
mutate body-pending-stays src/lib/ChatScreens/ChatBody.svelte "displayRow?.track('body-pending', job.reads)=>>"
mutate chats-no-registration src/lib/ChatScreens/Chats.svelte 'state.pendingReads = registerDisplayRow(() => state.row.absoluteIndex)=>>'
mutate chats-no-dispose src/lib/ChatScreens/Chats.svelte 'token.pendingReads?.dispose()=>>'
git apply --whitespace=nowarn --exclude="*.test.ts" --include="src/*" scripts/probe/base.patch
echo "== base"; run src/ts/storage/persistentDataRuntime.nativeGeneration.test.ts -t 'review scenarios' || true; grep -E "^RS|✗|×|FAIL|Error:|Tests " "$RUNNER_TEMP/out.log" | head -60
