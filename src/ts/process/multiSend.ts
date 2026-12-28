import { get } from 'svelte/store'
import { language } from '../../lang'
import {
    appendConversationMessage,
    captureConversationMutationTarget,
    isConversationMutationTargetCurrent,
    rebindConversationMutationTarget,
    refreshConversationMutationTarget,
    resetConversationWithMessage,
} from '../conversationMutations'
import { isTauri } from '../platform'
import { refuseGenerationWhilePluginsWait } from '../plugins/pluginStartupRefusal'
import type { ActiveConversationPin } from '../storage/activeConversationSession'
import { getDatabase } from '../storage/database.svelte'
import {
    flushPendingDataLocally,
    getActiveConversationSession,
    getPersistentNavigationGeneration,
    getPersistentStorageAuthorityEpoch,
} from '../storage/persistentDataRuntime.svelte'
import { selectedCharID } from '../stores.svelte'
import type { CommandGeneration, CommandWindowChat } from './command'
import type { ConversationOperationContext } from './conversationOperationContext'
import { sendChat } from './index.svelte'
import { holdFollowUp } from './leftFollowUps'

/** `refused` sent nothing, and `left` covers a conversation that was left or changed. */
export type MultiSendEnd = 'sent' | 'refused' | 'stopped' | 'left'

/**
 * Sends the parts of a `/multisend` one after another into the selected conversation, whose messages are loaded. A
 * failed request does not end the rest. `ordinary` sends run natively in the app, which reads the stored conversation,
 * so each message is stored before its request; it rejects when that fails. The send whose trigger runs the command
 * passes its `operation`, which keeps its reply, and the copy of the messages the trigger edits.
 */
export async function multiSend(
    text: string,
    generation: Pick<CommandGeneration, 'signal' | 'reservation'> | undefined,
    ordinary: boolean,
    operation?: ConversationOperationContext,
    windowChat?: CommandWindowChat,
): Promise<MultiSendEnd> {
    if (refuseGenerationWhilePluginsWait()) return 'refused'
    const parts = text.split('|||')
    const clear = parts[0].trim() === 'clear'
    if (clear) parts.shift()
    const current = () => {
        const character = getDatabase().characters[get(selectedCharID)]
        return [character, windowChat?.read() ?? character?.chats[character.chatPage], windowChat ? null : getActiveConversationSession()] as const
    }
    let target = captureConversationMutationTarget(...current())
    const owner = ordinary && generation ? {
        characterId: target.character.chaId,
        conversationId: target.conversation.id,
        reservation: generation.reservation,
        navigation: getPersistentNavigationGeneration(),
        authority: getPersistentStorageAuthorityEpoch(),
    } : undefined
    const ownerIsCurrent = () => !owner || owner.reservation.isCurrent() &&
        getPersistentNavigationGeneration() === owner.navigation &&
        getPersistentStorageAuthorityEpoch() === owner.authority
    /** Follows the messages. A save or a native send can publish a new working copy of the same conversation. */
    const follow = (published = false) => {
        const next = refreshConversationMutationTarget(target, ...current())
            ?? (published && owner && ownerIsCurrent() ? rebindConversationMutationTarget(owner, ...current()) : null)
        if (next) target = next
        return next !== null && ownerIsCurrent()
    }
    let replacementPin: ActiveConversationPin | undefined
    try {
        for (const [index, data] of parts.entries()) {
            if (generation?.signal.aborted) return 'stopped'
            if (!ownerIsCurrent() || !isConversationMutationTargetCurrent(target, ...current())) return 'left'
            const previousSession = target.session
            const message = { role: 'user', data } as const
            if (clear) windowChat?.writeMessages()
            const write = () => clear ? resetConversationWithMessage(target, message) : appendConversationMessage(target, message)
            if (operation) operation.reportWrite(write)
            else write()
            if (!follow()) return 'left'
            if (owner && isTauri) {
                try {
                    await flushPendingDataLocally('multisend')
                } catch (error) {
                    throw new Error(language.chatConversationActionFailed, { cause: error })
                }
                if (generation?.signal.aborted) return 'stopped'
                if (!follow(true)) return 'left'
            }
            // The caller of the trigger follows what the send writes, but nobody else's change.
            const releaseRest = index < parts.length - 1 ? holdFollowUp('multisend') : undefined
            try {
                if (generation) await sendChat({
                    signal: generation.signal,
                    nativeIntent: ordinary ? 'ordinary' : undefined,
                    onConversationCommit: operation?.onCommitted,
                }, generation.reservation)
                else await sendChat()
            } finally { releaseRest?.() }
            if (!follow(true)) return 'left'
            if (target.session !== previousSession) {
                replacementPin?.release()
                replacementPin = target.session?.acquirePin('compatibility')
            }
        }
        return generation?.signal.aborted ? 'stopped' : 'sent'
    } finally {
        replacementPin?.release()
    }
}
