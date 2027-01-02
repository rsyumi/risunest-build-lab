import { get } from 'svelte/store'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import { SelectedConversationPromotionStaleError } from '../storage/activeWorkingSet.svelte'
import { acquireCompleteConversation, getActiveConversationSession, getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { PersistentConversationViewportSource } from '../conversationViewportSource'
import { createSelectedConversationOperations } from '../selectedConversationOperations'
import { activeRerollConversations } from '../durableReroll'
import { isGenerationIn } from '../process/generationState'
import { DBState, selectedCharID } from '../stores.svelte'
import { applyMessageTextEdits, type MessageTextEdit } from './messageTextEdits'
import { storeMessageTextEdits } from './storedTextEdits'
import type { ConversationReader } from './conversationTexts'

/** What the chat search needs from the app. */
export interface ChatSearchHost {
    /** Names the open chat. Null while there is none. */
    chatIdentity(): string | null
    openReader(): ConversationReader | null
    /** Calls `listener` when a message of the open chat may have changed. */
    subscribe(listener: () => void): () => void
    /** Whether a reply of the open chat is being written. */
    isGenerating(): boolean
    /** Returns the place of the message each edit was written to, or null for one that was left out. */
    write(edits: readonly MessageTextEdit[]): Promise<readonly (number | null)[]>
}

function current() {
    const character = DBState.db.characters[get(selectedCharID)]
    const conversation = character?.chats[character.chatPage]
    return character && conversation ? { character, conversation } : null
}

function chatIdentity(): string | null {
    const open = current()
    return open?.conversation.id ? `${open.character.chaId}/${open.conversation.id}` : null
}

function shownFirstMessage(): string | null {
    const open = current()
    if (!open) return null
    const { firstMessage, alternateGreetings } = open.character
    return alternateGreetings?.[open.conversation.fmIndex ?? -1] ?? firstMessage ?? null
}

function openReader(): ConversationReader | null {
    const open = current()
    if (!open) return null
    const runtime = getPersistentDataRuntime()
    const firstMessage = shownFirstMessage()
    const source = runtime.getActiveConversationViewportSource()
    const session = runtime.getActiveConversationSession()
    if (source) {
        const { sourceToken, historyVersion, version, totalMessages } = source.snapshot()
        const reader = { version: JSON.stringify([sourceToken, historyVersion ?? version, firstMessage]), totalMessages, firstMessage }
        if (source instanceof PersistentConversationViewportSource) {
            return { ...reader, read: (start, limit) => source.readProjectedRange(start, limit) }
        }
        if (session?.matchesConversation(open.character.chaId, open.conversation)) {
            return { ...reader, read: async (start, limit) => session.materializeCompatibilityArray().slice(start, start + limit) }
        }
    }
    if (isMetadataOnlySelectedConversation(open.conversation)) return null
    const messages = open.conversation.message
    return {
        version: JSON.stringify([open.conversation.id, messages.length, firstMessage]),
        totalMessages: messages.length,
        firstMessage,
        read: async (start, limit) => messages.slice(start, start + limit),
    }
}

function subscribe(listener: () => void): () => void {
    const runtime = getPersistentDataRuntime()
    let source = runtime.getActiveConversationViewportSource()
    let release = source?.subscribe(listener)
    const releaseRuntime = runtime.subscribeActiveConversationViewportSource(next => {
        if (next !== source) {
            release?.()
            source = next
            release = next?.subscribe(listener)
        }
        listener()
    })
    return () => {
        release?.()
        releaseRuntime()
    }
}

const operations = createSelectedConversationOperations({
    captureSelectedConversationTarget: () => getPersistentDataRuntime().captureSelectedConversationTarget(),
    acquireCompleteConversation: (reason, target) => acquireCompleteConversation(reason, target),
    captureCurrent: current,
    getCurrentSession: () => getActiveConversationSession(),
    getCurrentViewportSource: () => null,
})

function isGenerating(): boolean {
    const open = current()
    const id = open?.conversation.id ?? ''
    return isGenerationIn(open?.character.chaId ?? '', id) || (!!id && get(activeRerollConversations).includes(id))
}

/** Other changes of the chat that a write makes way for before it is given up. */
const WRITE_ATTEMPTS = 5

async function write(edits: readonly MessageTextEdit[]): Promise<readonly (number | null)[]> {
    const identity = chatIdentity()
    const mayWrite = () => chatIdentity() === identity && !isGenerating()
    for (let attempt = 0; attempt < WRITE_ATTEMPTS && mayWrite(); attempt++) {
        const runtime = getPersistentDataRuntime()
        if (!runtime.captureSelectedConversationAuthority()?.overlay) return writeComplete(edits)
        const places = await storeMessageTextEdits(runtime, edits, mayWrite)
        if (places) return places
    }
    return []
}

/** Writes to a chat whose messages are all in memory. */
async function writeComplete(edits: readonly MessageTextEdit[]): Promise<readonly (number | null)[]> {
    if (!getPersistentDataRuntime().captureSelectedConversationTarget()) {
        const open = current()
        if (!open || isMetadataOnlySelectedConversation(open.conversation)) return []
        return applyMessageTextEdits(open.character.chaId, open.conversation, getActiveConversationSession(), edits)
    }
    try {
        return await operations.withCompleteSelectedConversation('chat-search-replace', context => {
            const { character, conversation, session } = context.requireCurrent()
            return isGenerating() ? [] : applyMessageTextEdits(character.chaId, conversation, session, edits)
        }) ?? []
    } catch (error) {
        if (error instanceof SelectedConversationPromotionStaleError) return []
        throw error
    }
}

export const chatSearchHost: ChatSearchHost = {
    chatIdentity,
    openReader,
    subscribe,
    isGenerating,
    write,
}
