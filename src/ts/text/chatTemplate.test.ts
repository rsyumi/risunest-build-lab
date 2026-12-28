// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest'

const app = vi.hoisted(() => {
    const app = { answer: (_command: string, _request: unknown): unknown => { throw new Error('no answer') } }
    const invoke = async (command: string, args: { request: unknown }) =>
        /^text_/.test(command) ? app.answer(command, structuredClone(args.request)) : new Promise(() => {})
    Object.assign(window, { __TAURI_INTERNALS__: { invoke, transformCallback: () => 0,
        metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main', windowLabel: 'main' } } } })
    return app
})
vi.mock('../storage/persistentDataRuntime.svelte', async (original) => ({
    ...await original<typeof import('../storage/persistentDataRuntime.svelte')>(),
    peekActiveConversationSession: () => null,
}))
// The effects of the app's modules start while their import cycle is still loading.
vi.mock('svelte/internal/client', async (original) => ({
    ...await original<typeof import('svelte/internal/client')>(), effect_root: () => () => {},
}))

import type { OpenAIChat } from '../process/index.svelte'
import { chatTemplates } from '../process/templates/chatTemplate'
import { setDatabaseLite, type Database } from '../storage/database.svelte'
import { selectedCharID } from '../stores.svelte'
import { chatTemplateNames, renderChatTemplate } from './chatTemplate'
import { TextServiceError } from './textService'

const messages: OpenAIChat[] = [
    { role: 'system', content: 'Rules' }, { role: 'function', content: 'Tool' }, { role: 'user', content: 'Hi', memo: 'last' },
]

beforeEach(() => {
    vi.useFakeTimers({ now: new Date(2024, 2, 5, 6, 7), toFake: ['Date'] })
    setDatabaseLite({ username: 'Mina', characters: [{ type: 'character', chaId: 'character', name: 'Aster', chats: [], chatPage: 0 }] } as unknown as Database)
    selectedCharID.set(0)
})
afterEach(() => { vi.useRealTimers() })

it('renders a preview in the app core with the names and the time of the page', async () => {
    const sent: unknown[] = []
    app.answer = (command, request) => {
        sent.push([command, request])
        return 'prompt'
    }
    expect(await renderChatTemplate(messages, { type: 'jinja', custom: '{{ messages }}' })).toBe('prompt')
    expect(sent).toEqual([['text_chat_template', {
        messages: [{ role: 'system', content: 'Rules' }, { role: 'user', content: 'Hi' }],
        template: 'jinja', custom: '{{ messages }}', charName: 'Aster', userName: 'Mina',
        now: { year: 2024, month: 3, day: 5, hour: 6, minute: 7 },
        monthNames: { short: expect.objectContaining({ length: 12 }), long: expect.objectContaining({ length: 12 }) },
    }]])
})

it('shows why a template was rejected', async () => {
    app.answer = () => { throw { code: 'rejected', name: 'System role not supported' } }
    await expect(renderChatTemplate(messages, { type: 'gemma', custom: '' })).rejects.toThrow('System role not supported')
    app.answer = () => { throw { code: 'unsupported', name: 'jinja-depth' } }
    await expect(renderChatTemplate(messages, { type: 'jinja', custom: '' })).rejects.toBeInstanceOf(TextServiceError)
})

it('lists every built-in template', () => {
    expect(chatTemplateNames).toEqual(Object.keys(chatTemplates))
})
