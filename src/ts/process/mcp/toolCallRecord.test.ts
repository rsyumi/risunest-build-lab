import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { Chat } from 'src/ts/storage/database.svelte'
import { ActiveConversationSession, type ActiveConversationMutationEvent } from 'src/ts/storage/activeConversationSession'

const state = vi.hoisted(() => ({ chat: null as Chat | null, session: null as ActiveConversationSession | null }))

vi.mock('src/ts/storage/database.svelte', () => ({
    getCurrentCharacter: () => ({ chaId: 'character' }),
    getCurrentChat: () => state.chat,
    getDatabase: () => ({}),
}))
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({
    peekActiveConversationSession: () => state.session,
}))
vi.mock('src/ts/stores.svelte', () => ({
    DBState: { db: {} },
    selIdState: { selId: -1 },
    selectedCharID: { subscribe: () => () => {} },
}))
vi.mock('../modules', () => ({ getModuleMcps: () => [] }))
vi.mock('src/ts/alert', () => ({
    alertError: vi.fn(), alertInput: vi.fn(), alertNormal: vi.fn(),
}))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule({ runtime: 'web', os: 'windows' }))
vi.mock('src/ts/util', async () => (await import('src/ts/plugins/apiV3/v3Host.testSupport')).utilModule())
vi.mock('./pluginmcp', () => ({ registeredCustomPluginMCPs: new Map() }))
vi.mock('./mcplib', () => ({ MCPClient: class {} }))

import { decodeToolCall, encodeToolCall, type toolCallData } from './mcp'

function conversation(): Chat {
    return { message: [], note: '', name: 'chat', localLore: [] } as unknown as Chat
}

const call = (id: string): toolCallData => ({
    call: { id, name: 'search', arg: { query: 'synthetic' } },
    response: [{ type: 'text', text: 'result' }] as toolCallData['response'],
})

describe('tool call records', () => {
    beforeEach(() => {
        state.chat = conversation()
        state.session = null
    })

    it('records calls in order even if generation stops before publishing a reply', async () => {
        const chat = state.chat!
        chat.id = 'chat'
        const events: ActiveConversationMutationEvent[] = []
        const session = state.session = new ActiveConversationSession({
            characterId: 'character', conversationId: chat.id, conversation: chat, storeRevision: 1,
            onMutation: event => events.push(event),
        })
        const started = session.version
        await encodeToolCall(call('first'))
        await encodeToolCall(call('second'))
        expect(events.map(event => event.conversation.toolCalls)).toEqual([
            { first: call('first') }, { first: call('first'), second: call('second') },
        ])
        expect(session.canContinueGenerationFrom(started)).toBe(true)
        expect(session.isContentUnchangedSince(started)).toBe(false)
        expect(chat.message).toEqual([])
        state.chat = { ...conversation(), id: chat.id }
        await encodeToolCall(call('other'))
        expect(Object.keys(chat.toolCalls!)).toEqual(['first', 'second'])
        expect(Object.keys(state.chat.toolCalls!)).toEqual(['other'])
    })

    it('keeps the call on the conversation that references it', async () => {
        const marker = await encodeToolCall(call('call-1'))

        expect(marker).toBe('<tool_call>call-1search</tool_call>\n\n')
        expect(Object.keys(state.chat!.toolCalls ?? {})).toEqual(['call-1'])
        await expect(decodeToolCall('call-1search')).resolves.toMatchObject({
            call: { id: 'call-1', name: 'search' },
        })
    })

    it('gives an id to a call that arrives without one', async () => {
        await encodeToolCall(call(''))

        const [id] = Object.keys(state.chat!.toolCalls ?? {})
        expect(id).toMatch(/^[0-9a-f-]{36}$/)
    })

    it('reports a call another conversation recorded as unknown', async () => {
        await encodeToolCall(call('call-1'))
        state.chat = conversation()

        await expect(decodeToolCall('call-1search')).resolves.toBeUndefined()
        await expect(decodeToolCall('search')).resolves.toBeUndefined()
    })
})
