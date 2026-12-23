import { get } from 'svelte/store'
import { recoverInterruptedReroll, type ResponseTailWindow } from '../durableReroll'
import {
    acquireCompleteConversation,
    captureSelectedConversationTarget,
    flushPendingData,
} from '../storage/persistentDataRuntime.svelte'
import { DBState, selectedCharID } from '../stores.svelte'
import { reportConversationWrite, type ConversationCommitObserver } from './conversationOperationContext'

/**
 * A send goes on from the reply that the chat shows, so a reroll that no longer runs ends first and keeps its reply.
 * `openTail` is given where the chat screen works over history windows. Returns false when no window opened.
 */
export async function settleInterruptedReroll(
    openTail: ((tailStart: () => number) => Promise<ResponseTailWindow | null>) | null,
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
        // The tail from the message before the reroll holds everything recovery rewrites.
        const window = await openTail(() => Math.max(recovery.startIndex - 1, 0))
        if (!window) return false
        try {
            recoverInterruptedReroll(window.chat, window.controller, true)
        } finally {
            window.release()
        }
    } else {
        const lease = target && await acquireCompleteConversation('recover-reroll', target)
        try {
            const chat = selected()
            const session = lease?.session ?? null
            if (chat) reportConversationWrite(session, onCommitted, () => recoverInterruptedReroll(chat, session, true))
        } finally {
            lease?.release()
        }
    }
    await flushPendingData('recover-reroll')
    return true
}
