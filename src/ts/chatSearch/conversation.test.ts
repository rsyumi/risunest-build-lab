import { describe, expect, it, vi } from 'vitest'
import type { Chat, Message } from '../storage/database.svelte'
import { ActiveConversationSession } from '../storage/activeConversationSession'
import { ConversationTexts, type ConversationReader } from './conversationTexts'
import { applyMessageTextEdits } from './messageTextEdits'

const message = (data: string, chatId?: string): Message => ({ role: 'char', data, chatId })

function reader(messages: Message[], firstMessage: string | null = null) {
    return {
        version: '1', totalMessages: messages.length, firstMessage,
        read: vi.fn(async (start: number, limit: number) => messages.slice(start, start + limit)),
    } satisfies ConversationReader
}

describe('reading a chat', () => {
    it('reads from the newest message in pages, each message once, and the first message last', async () => {
        const source = reader(Array.from({ length: 1_000 }, (_, index) => message(`text ${index}`, `m${index}`)), 'hello')
        const texts = new ConversationTexts(source)
        await Promise.all([texts.more(), texts.more()])
        expect(texts.messages[0]).toMatchObject({ index: 999, chatId: 'm999', data: 'text 999' })
        expect(texts.messages.length).toBeLessThan(1_000)
        while (!texts.complete) await texts.more()
        expect(texts.messages.map(({ index }) => index)).toEqual(Array.from({ length: 1_001 }, (_, order) => 999 - order))
        expect(texts.messages.at(-1)).toMatchObject({ index: -1, data: 'hello' })
        expect(source.read.mock.calls.reduce((sum, [, limit]) => sum + limit, 0)).toBe(1_000)
    })

    it('has only the first message of a chat without messages', () => {
        const texts = new ConversationTexts(reader([], 'hello'))
        expect([texts.complete, texts.messages.length]).toEqual([true, 1])
    })

    it('fails when the chat got shorter while it was read', async () => {
        const source = { ...reader([message('a')]), totalMessages: 2 }
        await expect(new ConversationTexts(source).more()).rejects.toMatchObject({ name: 'AbortError' })
    })
})

describe('writing message texts', () => {
    const chat = (messages: Message[]): Chat => ({ id: 'chat', message: messages, note: '', name: '', localLore: [] })
    const edit = (index: number, before: string, after: string, chatId?: string) => ({ index, chatId, before, after })

    it('writes distant messages of a session as one change that can be saved', () => {
        const onMutation = vi.fn()
        const conversation = chat([message('a', '0'), message('b', '1'), message('c', '2'), message('d', '3')])
        const session = new ActiveConversationSession({
            characterId: 'char', conversationId: 'chat', conversation, storeRevision: 1, onMutation,
        })
        expect(applyMessageTextEdits('char', conversation, session, [edit(3, 'd', 'D', '3'), edit(0, 'a', 'A', '0')])).toEqual([3, 0])
        expect(conversation.message.map(({ data }) => data)).toEqual(['A', 'b', 'c', 'D'])
        expect(onMutation).toHaveBeenCalledOnce()
    })

    it('follows a moved message and leaves out one that is gone or changed', () => {
        const conversation = chat([message('new', 'n'), message('a', '0'), message('changed', '1')])
        const places = applyMessageTextEdits('char', conversation, null, [edit(0, 'a', 'A', '0'), edit(1, 'b', 'B', '1'), edit(2, 'c', 'C', '2')])
        expect(places).toEqual([1, null, null])
        expect(conversation.message.map(({ data }) => data)).toEqual(['new', 'A', 'changed'])
    })

    it('tells messages without an ID apart by place only', () => {
        const conversation = chat([message('same'), message('other')])
        expect(applyMessageTextEdits('char', conversation, null, [edit(1, 'same', 'x')])).toEqual([null])
        expect(applyMessageTextEdits('char', conversation, null, [edit(0, 'same', 'x')])).toEqual([0])
        expect(conversation.message[0].data).toBe('x')
    })

    it('keeps the stored copy of the shown response in step, as an edit by hand does', () => {
        const candidate = (id: string, data: string) => ({ id, messages: [{ role: 'char' as const, data }] })
        const conversation = chat([{
            ...message('two', 'r'),
            responseVariants: { groupId: 'r', selectedId: 'second', candidates: [candidate('first', 'one'), candidate('second', 'two')] },
        }])
        applyMessageTextEdits('char', conversation, null, [edit(0, 'two', 'TWO', 'r')])
        expect(conversation.message[0].data).toBe('TWO')
        expect(conversation.message[0].responseVariants?.candidates.map(({ messages }) => messages[0].data)).toEqual(['one', 'TWO'])
    })
})
