import { resolveChatMessageTarget, type CapturedChatMessageTarget, type ChatMessageUiContext } from '../chatMessageUi'
import { ConversationSessionInactiveError } from '../storage/activeConversationSession'
import { getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { findActiveHistoryWindow } from './historyWindowIndex'
import { writeHistoryWindowMessage } from './historyWindowWrite'

/** Writes the text an `@@inject` script leaves in its message, while the conversation it was captured in is open. */
export async function editScriptMessage(target: CapturedChatMessageTarget, context: ChatMessageUiContext, data: string): Promise<void> {
    const current = resolveChatMessageTarget(target, context)
    if (!current) throw new ConversationSessionInactiveError()
    if (current.session) {
        current.session.edit(current.locator, { ...current.message, data })
        return
    }
    const window = findActiveHistoryWindow(current.character.chaId, current.conversation.id)
    if (window) {
        if (!writeHistoryWindowMessage(window, current.absoluteIndex, (message) => ({ ...message, data }))) throw new ConversationSessionInactiveError()
        return
    }
    if (current.kind !== 'persistent') {
        current.message.data = data
        return
    }
    const controller = await getPersistentDataRuntime().captureWindowedMessageMutation(current.selection, current.absoluteIndex, current.message)
    try {
        if (!controller?.applyRange(0, 1, [{ ...current.message, data }], 'edit')) throw new ConversationSessionInactiveError()
    } finally {
        controller?.release()
    }
}
