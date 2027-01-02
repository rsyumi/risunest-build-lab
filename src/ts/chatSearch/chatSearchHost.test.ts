import { beforeEach, describe, expect, it, vi } from 'vitest'
import { writable } from 'svelte/store'
import type { Chat, Message } from '../storage/database.svelte'
import { PersistentConversationViewportSource, type ConversationViewportSource } from '../conversationViewportSource'
import { chatOf, message } from './chatSearchHost.testSupport'
import { noteNativeSend, reserveGeneration } from '../process/generationState'
import { chatSearchHost } from './chatSearchHost'

const mocks = vi.hoisted(() => ({
    runtime: null as unknown as Record<string, (...args: never[]) => unknown>,
    character: { chaId: 'char', chatPage: 0, firstMessage: 'hello', alternateGreetings: ['hi', 'hey'], chats: [] as unknown[] },
}))
vi.mock('../stores.svelte', () => ({ DBState: { db: { characters: [mocks.character] } }, selectedCharID: writable(0) }))
vi.mock('../storage/persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: () => mocks.runtime,
    getActiveConversationSession: () => null,
    acquireCompleteConversation: () => { throw new Error('not expected') },
}))

function use(chat: Chat, source: ConversationViewportSource | null = null) {
    mocks.character.chats = [chat]
    mocks.runtime = {
        getActiveConversationViewportSource: () => source,
        getActiveConversationSession: () => null,
        captureSelectedConversationTarget: () => null,
        captureSelectedConversationAuthority: () => null,
        subscribeActiveConversationViewportSource: () => () => {},
    }
}

/** A chat of which only some messages are in memory. */
function windowedSource(stored: Message[]) {
    return new PersistentConversationViewportSource({
        characterId: 'char', conversationId: 'chat', revision: 1, totalMessages: stored.length, rowBudget: 4,
        reader: {
            readConversationWindow: async ({ startIndex, limit }) => {
                const messages = stored.slice(startIndex, startIndex + limit)
                const endIndex = startIndex + messages.length
                return { revision: 1, value: {
                    characterId: 'char', conversationId: 'chat', messages, startIndex, endIndex, totalMessages: stored.length,
                    hasMoreBefore: startIndex > 0, hasMoreAfter: endIndex < stored.length,
                } }
            },
        },
    })
}

describe('the open chat as the search reads it', () => {
    beforeEach(() => use(chatOf('chat', ['a', 'b'])))

    it('reads all of a chat that is only partly in memory, and its version changes with its messages only', async () => {
        const source = windowedSource(Array.from({ length: 30 }, (_, index) => message(`text ${index}`, `m${index}`)))
        use(chatOf('chat', []), source)
        const listener = vi.fn()
        const release = chatSearchHost.subscribe(listener)
        const reader = chatSearchHost.openReader()!
        expect(reader.totalMessages).toBe(30)
        expect((await reader.read(5, 20)).map(({ data }) => data)).toEqual(Array.from({ length: 20 }, (_, offset) => `text ${offset + 5}`))

        await source.ensureRange({ startIndex: 0, limit: 2, reason: 'viewport' })
        expect(listener).toHaveBeenCalled()
        expect(chatSearchHost.openReader()!.version).toBe(reader.version)
        release()
        source.dispose()
    })

    it('reads the greeting the chat starts with', () => {
        const greeting = (fmIndex?: number) => {
            use({ ...chatOf('chat', []), fmIndex })
            return chatSearchHost.openReader()!.firstMessage
        }
        expect([greeting(), greeting(-1), greeting(1), greeting(7)]).toEqual(['hello', 'hello', 'hey', 'hello'])
    })

    it('waits for a reply of this chat only', async () => {
        const reservation = reserveGeneration()!
        const edits = [{ index: 0, chatId: 'chat-0', before: 'a', after: 'A' }]
        expect(chatSearchHost.isGenerating()).toBe(true)
        noteNativeSend({ characterId: 'char', conversationId: 'chat' })
        expect(chatSearchHost.isGenerating()).toBe(true)
        await expect(chatSearchHost.write(edits)).resolves.toEqual([])
        noteNativeSend({ characterId: 'char', conversationId: 'other' })
        expect(chatSearchHost.isGenerating()).toBe(false)
        await expect(chatSearchHost.write(edits)).resolves.toEqual([0])
        reservation.release()
    })

    it('writes to a chat that is wholly in memory', async () => {
        const chat = chatOf('chat', ['a', 'b'])
        use(chat)
        await expect(chatSearchHost.write([{ index: 1, chatId: 'chat-1', before: 'b', after: 'B' }])).resolves.toEqual([1])
        expect(chat.message.map(({ data }) => data)).toEqual(['a', 'B'])
    })
})
