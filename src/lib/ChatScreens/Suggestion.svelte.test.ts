// @vitest-environment happy-dom

import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { flushSync, mount, unmount } from 'svelte'
import { writable } from 'svelte/store'

const mocks = vi.hoisted(() => ({ requestChatData: vi.fn(), translate: vi.fn() }))
vi.mock('src/ts/platform', () => ({ isTauri: true }))
vi.mock('src/ts/process/request/request', () => ({ requestChatData: mocks.requestChatData }))
vi.mock('src/ts/process/index.svelte', () => ({ doingChat: writable(false) }))
vi.mock('src/ts/translator/translator', () => ({ translate: mocks.translate }))
vi.mock('src/ts/alert', () => ({ alertConfirm: vi.fn(), alertError: vi.fn() }))
vi.mock('../../ts/util', () => ({ getUserName: () => 'User', replacePlaceholders: (text: string) => text }))
vi.mock('src/ts/stores.svelte', async () => {
    const { writable } = await import('svelte/store')
    const DBState = $state({ db: {} as Record<string, any> })
    return { DBState, selectedCharID: writable(0) }
})
vi.mock('src/lib/UI/DeferredMarkdown.svelte', async () => ({ default: (await import('./SuggestionLabel.test.svelte')).default }))

import { language } from 'src/lang'
import { doingChat } from 'src/ts/process/index.svelte'
import { DBState, selectedCharID } from 'src/ts/stores.svelte'
import { deferred } from 'src/ts/storage/saveCoordinator.testSupport'
import Suggestion from './Suggestion.svelte'

let mounted: ReturnType<typeof mount>
const writeSuggestions = vi.fn(async (_suggestions: readonly string[]) => true)
const loading = () => document.body.textContent!.includes(language.creatingSuggestions)
const labels = () => [...document.querySelectorAll('[data-label]')].map(item => item.textContent)
const character = (id: string, suggestMessages?: string[]) => ({
    chaId: id, name: id, chatPage: 0, chats: [{ id: id + '-chat', message: [], suggestMessages }],
})

function open(...characters: ReturnType<typeof character>[]) {
    DBState.db = { characters, autoSuggestPrompt: '', subModel: 'synthetic', translator: 'google', autoTranslate: true } as never
    selectedCharID.set(0)
    mounted = mount(Suggestion, { target: document.body, props: {
        send: () => {}, messageInput: () => {}, getNavigationGeneration: () => 1,
        readSuggestionRequest: async () => ({ messages: [{ role: 'user', data: 'Tide?' }], writeSuggestions }),
    } })
    flushSync()
}

beforeEach(() => { mocks.translate.mockImplementation(async (text: string) => text) })
afterEach(async () => {
    await unmount(mounted)
    doingChat.set(false)
    vi.resetAllMocks()
})

test('drops a request for the character that is no longer open', async () => {
    const answer = deferred<{ type: string, result: string }>()
    mocks.requestChatData.mockReturnValue(answer.promise)
    open(character('first'), character('second'))
    await vi.waitFor(() => expect(mocks.requestChatData).toHaveBeenCalledOnce())
    expect(loading()).toBe(true)

    selectedCharID.set(1)
    flushSync()
    expect(loading()).toBe(false)
    answer.resolve({ type: 'success', result: '- Late' })
    await vi.waitFor(async () => { await answer.promise })
    flushSync()
    expect(writeSuggestions).not.toHaveBeenCalled()
    expect(labels()).toEqual([])
})

test.each([false, true])('asks for new suggestions after a reply unless another chat is open then (%s)', async left => {
    mocks.requestChatData.mockResolvedValue({ type: 'success', result: '- New' })
    open(character('first', ['old']), character('second', ['other']))
    doingChat.set(true)
    flushSync()
    if (left) selectedCharID.set(1)
    flushSync()
    doingChat.set(false)
    await vi.waitFor(() => { flushSync(); expect(labels()).toEqual([left ? 'other' : 'New']) })
    expect(mocks.requestChatData).toHaveBeenCalledTimes(left ? 0 : 1)
    expect(writeSuggestions.mock.calls.map(([suggestions]) => suggestions)).toEqual(left ? [] : [['New']])
})

test('asks for nothing when a chat with suggestions is opened during the reply of another', async () => {
    doingChat.set(true)
    open(character('first', ['old']))
    doingChat.set(false)
    await vi.waitFor(() => { flushSync(); expect(labels()).toEqual(['old']) })
    expect(mocks.requestChatData).not.toHaveBeenCalled()
})

test('keeps the translations of the suggestions now shown', async () => {
    const slow = deferred<string>()
    mocks.translate.mockImplementation((text: string) => text === 'one' ? slow.promise : Promise.resolve(text + ' fr'))
    open(character('first', ['one']), character('second', ['two']))
    selectedCharID.set(1)
    flushSync()
    await vi.waitFor(() => { flushSync(); expect(labels()).toEqual(['two fr']) })

    slow.resolve('one fr')
    await slow.promise
    await Promise.resolve()
    flushSync()
    expect(labels()).toEqual(['two fr'])
})
