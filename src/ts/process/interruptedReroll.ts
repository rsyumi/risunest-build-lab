import { get } from 'svelte/store'
import { openRerollTail, recoverInterruptedReroll, type OpenResponseTail } from '../durableReroll'
import {
    acquireCompleteConversation,
    captureSelectedConversationTarget,
    flushPendingData,
} from '../storage/persistentDataRuntime.svelte'
import { DBState, selectedCharID } from '../stores.svelte'
import { reportConversationWrite, type ConversationCommitObserver } from './conversationOperationContext'

/**
 * A reroll that no longer runs ends before a send as it does when its chat opens.
 * `openTail` is given where the chat screen works over history windows. Returns false when the conversation could not be written.
 */
export async function settleInterruptedReroll(
    openTail: OpenResponseTail | null,
    onCommitted: ConversationCommitObserver | undefined,
): Promise<boolean> {
    const selected = () => {
        const character = DBState.db.characters[get(selectedCharID)]
        return character?.chats[character.chatPage]
    }
    const recovery = selected()?.rerollRecovery
    if (!recovery) return true
    const target = captureSelectedConversationTarget()
    if (target && openTail) {
        const window = await openRerollTail(openTail, recovery)
        if (!window) return false
        try {
            if (window.chat.id !== target.conversationId) return false
            recoverInterruptedReroll(window.chat, window.controller)
        } finally {
            window.release()
        }
    } else {
        const lease = target && await acquireCompleteConversation('recover-reroll', target)
        try {
            const chat = selected()
            const session = lease?.session ?? null
            if (chat) reportConversationWrite(session, onCommitted, () => recoverInterruptedReroll(chat, session))
        } finally {
            lease?.release()
        }
    }
    await flushPendingData('recover-reroll')
    return true
}
