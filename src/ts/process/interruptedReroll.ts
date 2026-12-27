import { get } from 'svelte/store'
import { language } from '../../lang'
import { openRerollTail, recoverInterruptedReroll, type OpenResponseTail } from '../durableReroll'
import { stalledRecoveryMessage } from '../storage/nativeGeneration'
import {
    acquireCompleteConversation,
    captureSelectedConversationTarget,
    flushPendingData,
    getActiveConversationSession,
    getPersistentDataRuntime,
} from '../storage/persistentDataRuntime.svelte'
import type { SelectedConversationTarget } from '../storage/activeWorkingSet.svelte'
import { DBState, selectedCharID } from '../stores.svelte'
import { reportConversationWrite, type ConversationCommitObserver } from './conversationOperationContext'

/** Waits while a native send can still store its reply in the conversation, or until `signal` aborts. */
async function untilNativeReleased(target: SelectedConversationTarget, signal: AbortSignal | undefined) {
    const runtime = getPersistentDataRuntime()
    let stop!: () => void
    const stopped = new Promise<'stopped'>((resolve) => { stop = () => resolve('stopped') })
    signal?.addEventListener('abort', stop, { once: true })
    if (signal?.aborted) stop()
    try {
        return await Promise.race([
            stopped, runtime.waitForNativeGenerationTarget(target), runtime.waitForStalledNativeRecovery(target),
        ])
    } finally { signal?.removeEventListener('abort', stop) }
}

/**
 * A reroll that no longer runs ends before a send as it does when its chat opens.
 * `openTail` is given where the chat screen works over history windows. Returns what to tell the user when the send
 * cannot go on, or null.
 */
export async function settleInterruptedReroll(
    openTail: OpenResponseTail | null,
    onCommitted: ConversationCommitObserver | undefined,
    signal: AbortSignal | undefined,
): Promise<string | null> {
    const selected = () => {
        const character = DBState.db.characters[get(selectedCharID)]
        return character?.chats[character.chatPage]
    }
    const failed = language.chatConversationActionFailed
    if (!selected()?.rerollRecovery) return null
    const target = captureSelectedConversationTarget()
    if (target) {
        // Native stores the reply only beside the record, so the record stays while native can still store it.
        const released = await untilNativeReleased(target, signal)
        if (released === 'stalled' || released === 'stalled-reply') return stalledRecoveryMessage(released)
        const current = captureSelectedConversationTarget()
        if (released !== 'released' || current?.characterId !== target.characterId
            || current.conversationId !== target.conversationId) return failed
    }
    const recovery = selected()?.rerollRecovery
    if (!recovery) return null
    if (target && openTail) {
        const window = await openRerollTail(openTail, recovery)
        if (!window) return failed
        try {
            if (window.chat.id !== target.conversationId) return failed
            reportConversationWrite(getActiveConversationSession(), onCommitted, () => recoverInterruptedReroll(window.chat, window.controller))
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
    return null
}
