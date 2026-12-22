import { isTauri } from '../platform'
import type { character, Chat } from '../storage/database.svelte'
import { getNativeOllamaGeneration } from '../storage/deviceSettings'
import type { CommandGeneration } from './command'
import type { ConversationCommitObserver } from './conversationOperationContext'
import type { SelectedHistoryWindow } from './index.svelte'
import { createPromptScriptOperationScope, processScript } from './scripts'
import { runTrigger } from './triggers'

// The input trigger and the `editinput` scripts of a send in TypeScript. The native app uses them with the native send
// off and for scripts the native engine declines.

export function usesTypeScript(declined = false): boolean {
    return declined || !isTauri || !getNativeOllamaGeneration()
}

export function runInputTrigger(char: character, chat: Chat, generation: CommandGeneration,
    onConversationCommit: ConversationCommitObserver) {
    return runTrigger(char, 'input', { chat, onConversationCommit, generation })
}

export function runInputScripts(char: character, input: string, onConversationCommit: ConversationCommitObserver): Promise<string> {
    return processScript(char, input, 'editinput', {}, { onConversationCommit })
}

/** Both over a history window, which their edits go into. Null once the send stopped. */
export async function runWindowedInput(char: character, input: string, window: Pick<SelectedHistoryWindow, 'chat' | 'controller'>,
    conversationId: string, generation: CommandGeneration): Promise<string | null> {
    await runTrigger(char, 'input', { chat: window.chat, historyWindow: window.controller, generation })
    if (generation.signal.aborted) return null
    const scope = createPromptScriptOperationScope(char, { historyWindow: { chat: window.chat, conversationId } })
    try {
        const processed = await processScript(char, input, 'editinput', {}, { promptOperationScope: scope })
        if (generation.signal.aborted) return null
        scope.finish()
        return processed
    } finally {
        scope.release()
    }
}
