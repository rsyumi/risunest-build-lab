// @vitest-environment happy-dom
import { readFile } from 'node:fs/promises'
import { queryObjects, setFlagsFromString } from 'node:v8'
import { runInNewContext } from 'node:vm'
import { afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import type { CompleteConversationLease } from 'src/ts/storage/activeWorkingSet.svelte'
import type { Message } from 'src/ts/storage/database.svelte'
import type { PersistentRevisionLease } from 'src/ts/storage/persistentDataStore'
import { nativeReceiveEvidence, nativeReceiveIpc } from 'src/ts/storage/nativeReceive.testSupport'
import { imageFixture } from '../../../tests/support/imageFixtures'
import {
    bootChatInteractionApp, interactionCharacterId, interactionConversationId, interactionSiblingId,
} from './chatInteractionApp.testSupport'

let app: Awaited<ReturnType<typeof bootChatInteractionApp>> | undefined
let mounted: Record<string, any> | undefined
let target: HTMLDivElement
let disposeSaveObserver: (() => void) | undefined
let bindingLifecycle: Record<string, any> | undefined
let releaseComplete: (() => void) | undefined

// The UI starts sidebar and chat list edits without awaiting them, and each one is a
// store round trip. Recording every edit where it starts lets a test await that edit
// and then assert its result, instead of polling for the result against a clock.
const startedEdits: { name: string, done: Promise<unknown> }[] = []
let editWaiters: (() => void)[] = []
function recordEdit<T>(name: string, done: Promise<T>): Promise<T> {
    startedEdits.push({ name, done })
    for (const wake of editWaiters.splice(0)) wake()
    return done
}
async function finishedEdit(name: string) {
    for (;;) {
        const index = startedEdits.findIndex((edit) => edit.name === name)
        if (index !== -1) {
            await startedEdits.splice(index, 1)[0].done
            return
        }
        await new Promise<void>((resolve) => editWaiters.push(resolve))
    }
}
// Registered before every boot so each boot's module graph gets its own recorders.
function recordEditsOfNextBoot() {
    vi.doMock('src/ts/chatBindings.svelte', async (importOriginal) => {
        const actual = await importOriginal<typeof import('src/ts/chatBindings.svelte')>()
        return {
            ...actual,
            saveChatBinding: () => recordEdit('chat-binding', actual.saveChatBinding()),
        } satisfies typeof actual
    })
    vi.doMock('src/ts/characters', async (importOriginal) => {
        const actual = await importOriginal<typeof import('src/ts/characters')>()
        return {
            ...actual,
            editSelectedChatList: (...args: Parameters<typeof actual.editSelectedChatList>) =>
                recordEdit(args[1], actual.editSelectedChatList(...args)),
        }
    })
    vi.doMock('src/ts/sidebarToggles', async (importOriginal) => {
        const actual = await importOriginal<typeof import('src/ts/sidebarToggles')>()
        return {
            ...actual,
            setToggleValue: (...args: Parameters<typeof actual.setToggleValue>) =>
                recordEdit('toggle-value', actual.setToggleValue(...args)),
            removeLocalToggleValue: (...args: Parameters<typeof actual.removeLocalToggleValue>) =>
                recordEdit('remove-local-toggle-value', actual.removeLocalToggleValue(...args)),
            setLocalToggleMode: (...args: Parameters<typeof actual.setLocalToggleMode>) =>
                recordEdit('local-toggle-mode', actual.setLocalToggleMode(...args)),
            setCharacterMemory: (...args: Parameters<typeof actual.setCharacterMemory>) =>
                recordEdit('character-memory', actual.setCharacterMemory(...args)),
        }
    })
    vi.doMock('src/ts/moduleScopes', async (importOriginal) => {
        const actual = await importOriginal<typeof import('src/ts/moduleScopes')>()
        return {
            ...actual,
            setModuleScopes: (...args: Parameters<typeof actual.setModuleScopes>) =>
                recordEdit('module-scope', actual.setModuleScopes(...args)),
        } satisfies typeof actual
    })
}

// The first boot transforms the whole app graph. Paying that once here keeps it
// out of the first test's own time budget.
beforeAll(async () => {
    const warm = await bootChatInteractionApp()
    await import('./ChatInteractionSurfaces.test.svelte')
    warm.restore()
}, 180_000)

beforeEach(() => {
    const guardedFetch = globalThis.fetch
    const editorFetch: typeof fetch = (input, init) => {
        if (input !== '/token/gemma/gemma4.json' || init !== undefined) return guardedFetch(input, init)
        return readFile('public/token/gemma/gemma4.json').then(bytes => new Response(new Uint8Array(bytes)))
    }
    vi.stubGlobal('fetch', editorFetch)
    target = document.createElement('div')
    target.style.height = '800px'
    document.body.append(target)
    vi.stubGlobal('ResizeObserver', class {
        observe() {}
        unobserve() {}
        disconnect() {}
    })
})

afterEach(async () => {
    disposeSaveObserver?.()
    disposeSaveObserver = undefined
    if (bindingLifecycle && app) await app.svelte.unmount(bindingLifecycle)
    bindingLifecycle = undefined
    releaseComplete?.()
    releaseComplete = undefined
    if (mounted && app) await app.svelte.unmount(mounted)
    mounted = undefined
    app?.restore()
    app = undefined
    vi.doUnmock('src/ts/platform')
    vi.doUnmock('src/ts/parser/nativeDisplayRouting')
    vi.doUnmock('@tauri-apps/api/core')
    vi.doUnmock('src/ts/translator/translator')
    vi.restoreAllMocks()
    vi.useRealTimers()
    vi.unstubAllGlobals()
    document.body.replaceChildren()
    startedEdits.length = 0
    editWaiters = []
})

function deferred() {
    let resolve!: () => void
    const promise = new Promise<void>((done) => { resolve = done })
    return { promise, resolve }
}

type BeforeMount = (current: Awaited<ReturnType<typeof bootChatInteractionApp>>) => Promise<void>

async function mountSurface(
    surface: 'desktop' | 'mobile' | 'bookmark',
    options?: Parameters<typeof bootChatInteractionApp>[0],
    beforeMount?: BeforeMount,
) {
    recordEditsOfNextBoot()
    app = await bootChatInteractionApp(options)
    await beforeMount?.(app)
    expect(app.runtime.getSelectedConversationMode()).toBe('windowed')
    const { default: Harness } = await import('./ChatInteractionSurfaces.test.svelte')
    mounted = app.svelte.mount(Harness, { target, props: { surface } })
    await app.svelte.tick()
    return app
}

function chatRow(index: number) { return target.querySelector(`.default-chat-screen [data-index="${index}"]`) }
function rows() { return [...target.querySelectorAll<HTMLElement>('.default-chat-screen [data-chat-probe]')] }
async function waitForLatest(index = 4999) {
    await vi.waitFor(() => {
        expect(chatRow(index)).not.toBeNull()
        const containers = [...target.querySelectorAll<HTMLElement>('.default-chat-screen [data-chat-render-key]')]
        expect(containers.every((node) => node.children.length > 0)).toBe(true)
        expect(containers.some((node) => node.hasAttribute('data-chat-mount-pending'))).toBe(false)
    }, { timeout: 5000 })
    expect(rows().length).toBeLessThanOrEqual(64)
}
function folder(id: string) {
    const index = app!.selected().chatFolders!.findIndex((item) => item.id === id)
    const element = target.querySelector<HTMLElement>(`[data-risu-chat-folder-idx="${index}"]`)
    expect(element).not.toBeNull()
    return element!
}
function changeInput(input: HTMLInputElement | HTMLTextAreaElement, value: string) {
    input.value = value
    input.dispatchEvent(new Event('input', { bubbles: true }))
    input.dispatchEvent(new Event('change', { bubbles: true }))
}

async function editMessage(current: NonNullable<typeof app>, index: number, data: string) {
    await current.runtime.flushPendingData('before-message-edit')
    const stored = (await current.raw.readConversationWindow({
        characterId: interactionCharacterId, conversationId: interactionConversationId, startIndex: index, limit: 1,
    }))!.value.messages[0]
    const edit = await current.runtime.captureWindowedMessageMutation(
        current.runtime.captureSelectedConversationTarget()!, index, stored,
    )
    try {
        expect(edit?.applyRange(0, 1, [{ ...stored, data }], 'edit')).toBe(true)
    } finally { edit?.release() }
}

function expectHistoryNotLoaded(current: NonNullable<typeof app>) {
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
}

async function reopenWindowedChat(current: NonNullable<typeof app>, lastText = 'Synthetic interaction row 4999') {
    await current.runtime.flushPendingData('windowed-chat-metadata')
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).not.toContain(`${interactionCharacterId}/${interactionConversationId}`)

    const { createPersistentDataStore } = await import('src/ts/storage/persistentDataStoreFactory')
    const reopened = createPersistentDataStore()
    await reopened.open()
    const metadata = await reopened.readConversationMetadata(interactionCharacterId, interactionConversationId)
    expect(metadata?.value.totalMessages).toBe(5000)
    const row = async (startIndex: number) => (await reopened.readConversationWindow({
        characterId: interactionCharacterId, conversationId: interactionConversationId, startIndex, limit: 1,
    }))!.value.messages[0]
    expect(await row(0)).toMatchObject({ chatId: 'interaction-0', data: 'Synthetic interaction row 0' })
    expect(await row(4999)).toMatchObject({ chatId: 'interaction-4999', data: lastText })
    return { conversation: metadata!.value.conversation, reopened }
}

it('selects and saves an alternate greeting from the start of a windowed chat', async () => {
    const current = await mountSurface('bookmark', { realChat: true })
    await vi.waitFor(() => expect(target.querySelector('[data-chat-id="interaction-4999"]')).not.toBeNull(), { timeout: 5000 })
    const { mutateCharacterDetailFields } = await import('src/ts/storage/persistentDataRuntime.svelte')
    await mutateCharacterDetailFields(interactionCharacterId, 'seed-greetings', ({ character }) => {
        character.firstMessage = 'Original greeting'
        character.alternateGreetings = ['Alternate greeting']
    })
    const { language } = await import('src/lang')
    target.querySelector<HTMLButtonElement>('[data-chat-scroll-nav] button')!.click()
    const start = () => target.querySelector('[data-chat-conversation-start-content]')
    await vi.waitFor(() => expect(start()?.textContent).toContain('Original greeting'), { timeout: 5000 })
    const next = [...start()!.querySelectorAll('button')].find(button => button.title === language.nextResponseCandidate)
    next!.click()
    await vi.waitFor(() => expect(start()?.textContent).toContain('Alternate greeting'), { timeout: 5000 })
    expect((await reopenWindowedChat(current)).conversation.fmIndex).toBe(0)
}, 60_000)

it.each(['rename', 'reorder', 'tail edit', 'navigation away and back'] as const)(
    'saves only current suggestions from one request across a windowed chat %s',
    async (change) => {
        const current = await mountSurface('bookmark', change === 'navigation away and back' ? {
            extraCharacters: [{ characterId: 'other-owner', conversationId: 'other-chat' }],
        } : {})
        await waitForLatest()
        const siblingId = 'synthetic-suggestion-sibling'
        if (change === 'reorder') {
            expect(await current.characters.editSelectedChatList(interactionCharacterId, 'import-chat', owner => {
                owner.chats.push({
                    id: siblingId, name: 'Sibling', folderId: 'folder-a', note: '', localLore: [], message: [],
                    suggestMessages: ['Sibling option'],
                })
                return null
            })).toBe(true)
        }
        const { language } = await import('src/lang')
        const { pluginV2 } = await import('src/ts/plugins/plugins.svelte')
        const prompts: string[] = []
        let respond!: () => void
        const pending = new Promise<void>(resolve => { respond = resolve })
        pluginV2.providers.set('suggestion-provider', async ({ prompt_chat }) => {
            prompts.push(prompt_chat.map(message => message.content).join('\n'))
            await pending
            return { success: true, content: '- First option\n- Second option' }
        })
        try {
            Object.assign(current.database.getDatabase(), {
                subModel: 'custom', currentPluginProvider: 'suggestion-provider', useAutoSuggestions: true,
            })
            await vi.waitFor(() => expect(prompts[0]).toContain('Synthetic interaction row 4999'), { timeout: 5000 })
            expect(prompts[0]).toContain('Synthetic interaction row 4990')
            expect(prompts[0]).not.toContain('Synthetic interaction row 4989')
            expect(target.textContent).toContain(language.creatingSuggestions)
            if (change === 'rename') {
                const acquire = vi.mocked(current.runtime.store.acquireRevision)
                const original = acquire.getMockImplementation()!
                let repliedDuringRename = false
                acquire.mockImplementation(async revision => {
                    const authority = current.runtime.captureSelectedConversationAuthority()
                    if (!repliedDuringRename && authority?.overlay?.revision === revision && authority.storeRevision !== revision) {
                        repliedDuringRename = true
                        respond()
                        // Let the provider reply reach the UI before the new revision is installed.
                        await new Promise<void>(resolve => setImmediate(resolve))
                    }
                    return original(revision)
                })
                try {
                    expect(await current.characters.editSelectedChatList(interactionCharacterId, 'rename-chat', character => {
                        character.chats[0].name = 'Renamed during request'
                        return null
                    })).toBe(true)
                    expect(repliedDuringRename, 'provider replied while installing the rename').toBe(true)
                } finally {
                    acquire.mockImplementation(original)
                }
            } else if (change === 'reorder') {
                const { orderChatsByDroppedRows } = await import('../SideBars/sideChatListRows')
                expect(await current.characters.editSelectedChatList(interactionCharacterId, 'reorder-chats', owner => {
                    const chats = orderChatsByDroppedRows(owner.chats, [{ id: siblingId }, { id: interactionConversationId }])
                    if (!chats) return false
                    owner.chats = chats
                    return null
                })).toBe(true)
                await current.svelte.tick()
                expect(current.selected().chatPage).toBe(1)
                expect(current.selected().chats[1].id).toBe(interactionConversationId)
            } else if (change === 'tail edit') {
                await editMessage(current, 4999, 'Edited during request')
            } else {
                const selectedOwner = () => current.database.getDatabase().characters[get(current.stores.selectedCharID)]?.chaId
                expect(await current.characters.changeChar(1)).toBe(true)
                await current.svelte.tick()
                expect(selectedOwner()).toBe('other-owner')
                expect(target.textContent, 'previous character suggestion spinner').not.toContain(language.creatingSuggestions)
                expect(await current.characters.changeChar(0)).toBe(true)
                expect(selectedOwner()).toBe(interactionCharacterId)
            }
            respond()
            await vi.waitFor(() => expect(target.textContent).not.toContain(language.creatingSuggestions), { timeout: 5000 })
            const expected = change === 'rename' || change === 'reorder' ? ['First option', 'Second option'] : undefined
            expect(current.selected().chats[current.selected().chatPage].suggestMessages, 'suggestions after ' + change).toEqual(expected)
            const { conversation: saved } = await reopenWindowedChat(current, change === 'tail edit' ? 'Edited during request' : undefined)
            expect(saved.suggestMessages).toEqual(expected)
            if (change === 'reorder') {
                const sibling = await current.raw.readConversationMetadata(interactionCharacterId, siblingId)
                expect(sibling?.value.conversation.suggestMessages).toEqual(['Sibling option'])
            }
            if (change !== 'rename') {
                const lastText = change === 'tail edit' ? 'Edited during request' : 'Synthetic interaction row 4999'
                await vi.waitFor(() => expect(chatRow(4999)?.getAttribute('data-message')).toBe(lastText), { timeout: 5000 })
            }
            if (change === 'rename') expect(saved.name).toBe('Renamed during request')
            expect(prompts).toHaveLength(1)
        } finally {
            respond()
            pluginV2.providers.delete('suggestion-provider')
        }
    },
    60_000,
)

it('keeps translated suggestion buttons on the selected character when the previous translation finishes late', async () => {
    const current = await mountSurface('bookmark', {
        extraCharacters: [{ characterId: 'other-owner', conversationId: 'other-chat' }],
    })
    await waitForLatest()
    const seed = async (id: string, suggestion: string) => {
        expect(await current.characters.editSelectedChatList(id, 'seed-suggestion', character => {
            character.chats[character.chatPage].suggestMessages = [suggestion]
            return null
        })).toBe(true)
    }
    await seed(interactionCharacterId, 'First option')
    expect(await current.characters.changeChar(1)).toBe(true)
    await seed('other-owner', 'Other option')
    expect(await current.characters.changeChar(0)).toBe(true)

    const pending = new Map<string, (response: Response) => void>()
    const guardedFetch = globalThis.fetch
    vi.stubGlobal('fetch', (url: string, init: RequestInit) => {
        if (typeof url !== 'string' || !url.startsWith('https://translate.googleapis.com/translate_a/single?')) return guardedFetch(url, init)
        const text = new URLSearchParams(String(init.body)).get('q')!
        return new Promise<Response>(resolve => pending.set(text, resolve))
    })
    try {
        Object.assign(current.database.getDatabase(), {
            autoTranslate: true, translator: 'ko', translatorInputLanguage: 'en', translatorType: 'google', useAutoSuggestions: true,
        })
        await vi.waitFor(() => expect(pending.has('First option')).toBe(true), { timeout: 5000 })
        expect(await current.characters.changeChar(1)).toBe(true)
        await vi.waitFor(() => expect(pending.has('Other option')).toBe(true), { timeout: 5000 })
        pending.get('First option')!(new Response(JSON.stringify([[['첫 번째 선택']]])))
        await new Promise<void>(resolve => setImmediate(resolve))
        pending.get('Other option')!(new Response(JSON.stringify([[['다른 선택']]])))
        await vi.waitFor(() => {
            const buttons = [...target.querySelectorAll('button')].map(button => button.textContent.trim())
            expect(buttons, 'selected character suggestion translation').toContain('다른 선택')
            expect(buttons).not.toContain('첫 번째 선택')
        }, { timeout: 5000 })
    } finally {
        for (const release of pending.values()) release(new Response('[]'))
    }
}, 60_000)

it('dismisses the creator quote without loading the windowed history', async () => {
    const current = await mountSurface('bookmark')
    await waitForLatest()
    const { mutateCharacterDetailFields } = await import('src/ts/storage/persistentDataRuntime.svelte')
    await mutateCharacterDetailFields(interactionCharacterId, 'seed-creator-quote', ({ character }) => {
        character.creatorNotes = 'Synthetic creator notes'
        character.removedQuotes = false
    })
    target.querySelector<HTMLButtonElement>('[data-chat-scroll-nav] button')!.click()
    const dismiss = () => target.querySelector<HTMLButtonElement>('[data-chat-conversation-start-content] h1 button')
    await vi.waitFor(() => expect(dismiss()).not.toBeNull(), { timeout: 5000 })
    dismiss()!.click()
    await vi.waitFor(() => expect(current.selected().removedQuotes, 'creator quote dismissal').toBe(true), { timeout: 5000 })
    await vi.waitFor(() => expect(dismiss()).toBeNull())
    expect((await current.raw.readCharacter(interactionCharacterId))?.value).toMatchObject({
        creatorNotes: 'Synthetic creator notes', removedQuotes: true,
    })
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
}, 60_000)

it('navigates from a production persistent bookmark to its mounted distant viewport row', async () => {
    const current = await mountSurface('bookmark')
    await waitForLatest()
    expect(chatRow(123)).toBeNull()
    const capturedKinds: string[] = []
    const unsubscribe = current.stores.ScrollToMessageStore.subscribe((value) => {
        if (value) capturedKinds.push(value.kind)
    })
    const align = vi.spyOn(HTMLElement.prototype, 'scrollIntoView')
    try {
        current.stores.bookmarkListOpen.set(true)
        const navigationButton = () => target.querySelector<HTMLButtonElement>('[data-interaction-bookmarks] [role="button"] button[title]')
        await vi.waitFor(() => expect(navigationButton()).not.toBeNull())
        align.mockClear()
        navigationButton()!.click()
        await vi.waitFor(() => expect(chatRow(123)?.getAttribute('data-message'))
            .toBe('Synthetic interaction row 123'), { timeout: 5000 })
        await vi.waitFor(() => expect(align).toHaveBeenCalled())
        expect(align).toHaveBeenCalledWith({ behavior: 'instant', block: 'start' })
        expect(align.mock.contexts).toContain(chatRow(123)?.closest('[data-chat-render-key]'))
        expect(capturedKinds).toEqual(['persistent'])
        expect(get(current.stores.bookmarkListOpen)).toBe(false)
        expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
        expect(current.completeLeases).not.toHaveBeenCalled()
        expect(current.fullReads).toEqual([])
        expect(rows().length).toBeLessThanOrEqual(64)
    } finally { unsubscribe() }
}, 60_000)

/** Opens the bookmark list and the bookmarked message in it. */
async function openBookmark(current: NonNullable<typeof app>, text: string) {
    const find = <T extends HTMLElement>(selector: string) => target.querySelector<T>(`[data-interaction-bookmarks] ${selector}`)
    current.stores.bookmarkListOpen.set(true)
    await vi.waitFor(() => expect(find('[role="button"]')).not.toBeNull())
    find('[role="button"]')!.click()
    await vi.waitFor(() => expect(find('.chattext')?.textContent?.trim()).toBe(text), { timeout: 5000 })
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    return find
}

it('shows a bookmarked message of a chat that is not loaded whole, and stores its edit', async () => {
    const current = await mountSurface('bookmark', { realChat: true, root: { risunestChatEditPopup: false } })
    await vi.waitFor(() => expect(target.querySelector('[data-chat-id="interaction-4999"]')).not.toBeNull(), { timeout: 5000 })
    const find = await openBookmark(current, 'Synthetic interaction row 123')

    find('.button-icon-edit')!.click()
    await vi.waitFor(() => expect(find('.message-edit-area')).not.toBeNull())
    const editor = find<HTMLTextAreaElement>('.message-edit-area')!
    editor.value = 'Edited in the bookmark'
    editor.dispatchEvent(new Event('input', { bubbles: true }))
    find('.button-icon-edit')!.click()
    await vi.waitFor(async () => {
        await current.runtime.flushPendingData('bookmark-edit')
        const stored = (await current.raw.readConversationWindow({
            characterId: interactionCharacterId, conversationId: interactionConversationId, startIndex: 122, limit: 3,
        }))!.value.messages
        expect(stored.map((message) => message.data)).toEqual(['Synthetic interaction row 122', 'Edited in the bookmark', 'Synthetic interaction row 124'])
    }, { timeout: 5000 })
    await vi.waitFor(() => expect(find('.chattext')?.textContent?.trim()).toBe('Edited in the bookmark'), { timeout: 5000 })
}, 60_000)

/** A short chat whose sixth message is bookmarked. */
async function mountBookmarkedChat(popup: boolean) {
    const messages: Message[] = Array.from({ length: 10 }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', data: `open ${index}`, chatId: `interaction-${118 + index}`,
    }))
    const current = await mountSurface('bookmark', { realChat: true, messages, root: { risunestChatEditPopup: popup, askRemoval: false } })
    const removeButton = (chatId: string) => target.querySelector<HTMLElement>(`.default-chat-screen [data-chat-id="${chatId}"] .button-icon-remove`)
    await vi.waitFor(() => expect(removeButton('interaction-120')).not.toBeNull(), { timeout: 5000 })
    return {
        current, removeButton, texts: messages.map((message) => message.data),
        async stored(conversationId = interactionConversationId) {
            await current.runtime.flushPendingData('bookmark-edit')
            return (await current.raw.readConversation(interactionCharacterId, conversationId))!.value.message.map((message) => message.data)
        },
        async type(find: Awaited<ReturnType<typeof openBookmark>>, text: string) {
            find('.button-icon-edit')!.click()
            await vi.waitFor(() => expect(find('.message-edit-area')).not.toBeNull())
            const editor = find<HTMLTextAreaElement>('.message-edit-area')!
            editor.value = text
            editor.dispatchEvent(new Event('input', { bubbles: true }))
        },
    }
}

it('refuses to store the popup editor of a bookmark in a copy of its chat', async () => {
    const { current, texts, stored } = await mountBookmarkedChat(true)
    const { changeChatTo } = await import('src/ts/globalApi.svelte')
    const { textEditorPopup } = await import('src/ts/gui/textEditorPopup.svelte')
    const { language } = await import('src/lang')
    expect(await current.characters.duplicateChat(interactionCharacterId, interactionConversationId)).toBe(true)
    const copyId = current.selected().chats.find((chat) => chat.id !== interactionConversationId)!.id!
    expect(await changeChatTo(interactionConversationId)).toBe(true)
    const find = await openBookmark(current, 'open 5')
    find('.button-icon-edit')!.click()
    await vi.waitFor(() => expect(textEditorPopup.request).not.toBeNull())
    const popup = textEditorPopup.request!

    expect(await changeChatTo(copyId)).toBe(true)
    expect(await popup.save('typed text')).toBe(false)

    expect(get(current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.chatMessageActionFailed })
    expect(await stored(copyId)).toEqual(texts)
    expect(await stored()).toEqual(texts)
}, 60_000)

it('shows the edited text of a bookmark that reads another message', async () => {
    const { current, texts, stored, type } = await mountBookmarkedChat(false)
    const find = await openBookmark(current, 'open 5')
    const row = find('.chattext')!.closest('[data-chat-id]')!
    await type(find, 'then {{lastmessage}}')
    find('.button-icon-edit')!.click()

    await vi.waitFor(async () => expect(await stored()).toEqual(texts.with(5, 'then {{lastmessage}}')), { timeout: 5000 })
    await vi.waitFor(() => expect(find('.chattext')?.textContent?.trim()).toBe('then open 9'), { timeout: 5000 })
    // Not made anew, which would show the loading sign in its place.
    expect(row.isConnected).toBe(true)
}, 60_000)

it('keeps and stores the text of an open bookmark editor when another message is deleted', async () => {
    const { current, removeButton, texts, stored, type } = await mountBookmarkedChat(false)
    const find = await openBookmark(current, 'open 5')
    await type(find, 'typed text')

    removeButton('interaction-120')!.click()
    const kept = texts.filter((text) => text !== 'open 2')
    await vi.waitFor(async () => expect(await stored()).toEqual(kept), { timeout: 5000 })
    expect(find<HTMLTextAreaElement>('.message-edit-area')?.value).toBe('typed text')
    find('.button-icon-edit')!.click()

    await vi.waitFor(async () => expect(await stored()).toEqual(kept.with(4, 'typed text')), { timeout: 5000 })
}, 60_000)

it('lets go of every message a complete operation read once the chat is paged out again', async () => {
    // As in the app, where a row reads a chat held whole without keeping it whole.
    vi.doMock('src/ts/parser/nativeDisplayRouting', () => ({ routesDisplayNatively: () => true }))
    // Every message carries an object of a type that nothing else here uses, and a copy of a message carries one too.
    // Counting that type counts the messages, whatever else the page or an earlier test still loads or drops.
    const messages = Array.from({ length: 5000 }, (_, index) => ({
        role: index % 2 ? 'char' as const : 'user' as const, data: `Synthetic interaction row ${index}`, chatId: `interaction-${index}`,
        mark: new DataView(new ArrayBuffer(1)),
    }))
    const current = await mountSurface('desktop', { variables: { $probe: 'synthetic' }, messages })
    await waitForLatest()
    // Collects garbage first, so what it counts is still referenced somewhere. The spies, the row probe and the
    // simulated database keep a log.
    const { _databases: databases } = indexedDB as unknown as { _databases: Map<string, { transactions: { _state: string }[] }> }
    const heldMessages = () => {
        vi.clearAllMocks()
        for (const database of databases.values()) database.transactions = database.transactions.filter((entry) => entry._state !== 'finished')
        Object.assign(current.chatMountProbe, { mounts: [], unmounts: [], streamingUpdates: [], displayUpdates: [], viewportBindings: [] })
        return queryObjects(DataView, { format: 'count' })
    }
    const paged = heldMessages()

    // The second time must add nothing to the first.
    for (let repetition = 0; repetition < 2; repetition++) {
        let lease: CompleteConversationLease | undefined = await current.runtime.acquireCompleteConversation('synthetic-complete-operation')
        expect(current.selected().chats[0].message).toHaveLength(5000)
        // Opening and closing the settings mounts the chat list and the rows again, now over the complete chat.
        current.stores.settingsOpen.set(true)
        await vi.waitFor(() => expect(target.querySelector('[data-risu-chat-idx="0"]')).toBeNull())
        current.stores.settingsOpen.set(false)
        await vi.waitFor(() => expect(target.querySelector('[data-risu-chat-idx="0"]')).not.toBeNull())
        await waitForLatest()
        expect(heldMessages() - paged).toBeGreaterThan(4500)

        lease.release()
        lease = undefined
        await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('windowed'))
        // Counting blocks the page for about a second, so leave it time in between to finish drawing the rows, which
        // keep their own messages.
        await vi.waitFor(() => expect(heldMessages() - paged).toBeLessThan(500), { timeout: 20_000, interval: 1000 })
    }
}, 60_000)

it.each(['desktop', 'mobile'] as const)('browses and edits the mounted %s chat list without a full-history lease', async (surface) => {
    const current = await mountSurface(surface)
    await waitForLatest()
    const originalRows = rows()
    if (surface === 'mobile') current.stores.MobileSideBar.set(1)
    else mounted!.showMenu(true)
    await vi.waitFor(() => expect(target.querySelector('[data-risu-chat-folder-idx]')).not.toBeNull())
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')

    if (surface === 'mobile') current.stores.MobileSideBar.set(0)
    else mounted!.showMenu(false)
    await current.svelte.tick()
    await waitForLatest()
    const retained = rows().filter((node) => originalRows.includes(node)).length
    if (surface === 'desktop') expect(retained).toBe(originalRows.length)
    else expect(retained).toBe(0) // MobileBody intentionally replaces the chat surface while its menu is open.

    if (surface === 'mobile') current.stores.MobileSideBar.set(1)
    else mounted!.showMenu(true)
    await vi.waitFor(() => expect(target.querySelector('[data-risu-chat-folder-idx]')).not.toBeNull())

    // Enter the real shared folder/chat name editor and commit both metadata fields.
    folder('folder-a').querySelectorAll<HTMLElement>('[role="button"]')[1].click()
    await current.svelte.tick()
    changeInput(folder('folder-a').querySelector<HTMLInputElement>('input')!, 'Renamed folder')
    await finishedEdit('edit-chat-folder')
    expect(current.selected().chatFolders![0].name).toBe('Renamed folder')
    changeInput(target.querySelector<HTMLInputElement>('[data-risu-chat-idx="0"] input')!, 'Renamed conversation')
    await finishedEdit('rename-chat')
    expect(current.selected().chats[0].name).toBe('Renamed conversation')
    await current.runtime.flushPendingData('mounted-menu-edits')

    if (surface === 'mobile') current.stores.MobileSideBar.set(0)
    else mounted!.showMenu(false)
    await current.svelte.tick()
    await waitForLatest()
    const activeInstanceIds = current.chatMountProbe.mounts
        .filter(({ instanceId }) => !current.chatMountProbe.unmounts.includes(instanceId))
        .map(({ instanceId }) => instanceId).sort((left, right) => left - right)
    expect(activeInstanceIds).toEqual(rows().map((node) => Number(node.dataset.chatProbe)).sort((left, right) => left - right))
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
    expect(current.runtime.captureSelectedConversationAuthority()?.totalMessages).toBe(5000)
    const savedCharacter = await current.raw.readCharacter(interactionCharacterId)
    const savedConversation = await current.raw.readConversationMetadata(interactionCharacterId, interactionConversationId)
    expect(savedCharacter?.value.chatFolders?.[0].name).toBe('Renamed folder')
    expect(savedConversation?.value.conversation.name).toBe('Renamed conversation')
    expect(savedConversation?.value.totalMessages).toBe(5000)
}, 60_000)

async function observeEdits(current: Awaited<ReturnType<typeof mountSurface>>) {
    const { observePersistentSaveChanges } = await import('src/ts/storage/persistentSaveObserver.svelte')
    return observePersistentSaveChanges({
        readDatabase: () => current.database.getDatabase(),
        readSelectedCharacter: current.selected,
        markDirty: bytes => current.runtime.markPersistentDataDirty(bytes),
    })
}

type Surface = Awaited<ReturnType<typeof mountSurface>>
async function openBasicEditor(surface: 'desktop' | 'mobile', messageCount = 5000, beforeOpen?: (current: Surface) => Promise<void>) {
    const current = await mountSurface(surface, { messageCount })
    await waitForLatest(messageCount - 1)
    await beforeOpen?.(current)
    const { language } = await import('src/lang')
    disposeSaveObserver = await observeEdits(current)
    if (surface === 'mobile') {
        current.stores.MobileGUI.set(true)
        current.stores.MobileSideBar.set(1)
    }
    await current.svelte.tick()
    const menu = surface === 'desktop' ? target.querySelector<HTMLElement>('[data-interaction-menu]')! : target
    const button = (name: string) => [...menu.querySelectorAll('button')].find(node => node.textContent?.trim() === name)
    button(language.character)!.click()
    await vi.waitFor(() => expect(menu.querySelector('input[placeholder="Character Name"]')).not.toBeNull(), { timeout: 5000 })
    return { current, menu, button, language }
}

function selectCharacterView(menu: HTMLElement, value: string) {
    const option = menu.querySelector<HTMLOptionElement>(`option[value="${value}"]`)!
    const select = option.closest('select')!
    // Happy DOM only implements :checked for inputs, while Svelte also queries options.
    const querySelector = select.querySelector.bind(select)
    vi.spyOn(select, 'querySelector').mockImplementation(selector => selector === ':checked' ? option : querySelector(selector))
    select.value = value
    select.dispatchEvent(new Event('change', { bubbles: true }))
}

it.each(['desktop', 'mobile'] as const)('saves edits on the character editor tabs of the %s window without loading the history', async (surface) => {
    const { current, menu, button, language } = await openBasicEditor(surface)
    const desc = 'Synthetic character description'
    changeInput(menu.querySelector('textarea')!, desc)
    await current.svelte.tick()
    expect(current.selected().desc).toBe(desc)
    await current.runtime.flushPendingData('basic-character-edit')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value).toMatchObject({ desc })
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])

    const display = surface === 'mobile' ? button(language.characterDisplay) : menu.querySelector('.lucide-smile')!.closest('button')
    current.svelte.flushSync(() => display!.click())
    await vi.waitFor(() => expect(button(language.charIcon)).toBeDefined(), { timeout: 5000 })
    button(language.viewScreen)!.click()
    await current.svelte.tick()
    const selectView = async (value: string) => {
        selectCharacterView(menu, value)
        await current.svelte.tick()
    }
    const toggle = (name: string) => [...menu.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')]
        .find(input => input.alt === name)!.click()
    await selectView('emotion')
    const plainInstructions = current.selected().newGenData!.emotionInstructions
    toggle(language.inlayViewScreen)
    await current.svelte.tick()
    toggle(language.inlayViewScreen)
    await current.svelte.tick()
    expect(current.selected().additionalAssets).toBeUndefined()
    await selectView('imggen')
    toggle(language.inlayViewScreen)
    await current.svelte.tick()
    await selectView('emotion')
    expect(current.selected().newGenData!.emotionInstructions).not.toBe(plainInstructions)
    toggle(language.inlayViewScreen)
    await current.svelte.tick()
    expect(current.selected().newGenData!.emotionInstructions).toBe(plainInstructions)
    toggle(language.inlayViewScreen)
    await current.svelte.tick()
    const emotionInstructions = 'Synthetic emotion instructions'
    changeInput(menu.querySelector('textarea')!, emotionInstructions)
    await current.svelte.tick()

    const scripts = surface === 'mobile' ? button(language.scripts) : menu.querySelector('.lucide-braces')!.closest('button')
    scripts!.click()
    await vi.waitFor(() => expect(menu.textContent).toContain(language.backgroundHTML))
    const backgroundHTML = '<div>Windowed background</div>'
    changeInput(menu.querySelector('textarea')!, backgroundHTML)
    const importRegex = menu.querySelector('.lucide-hard-drive-upload')!.closest('button')!
    const addRegex = importRegex.parentElement!.querySelector('button')!
    // A Lua trigger would make the displayed messages themselves read the whole history.
    const addTrigger = () => [...menu.querySelectorAll('.lucide-plus')].at(-1)!.closest('button')!
    await vi.waitFor(() => expect(addTrigger()).not.toBe(addRegex), { timeout: 5000 })
    addTrigger().click()
    addRegex.click()
    toggle(language.onboardingEnable)
    await current.svelte.tick()
    const imported = { comment: 'Imported', type: 'editinput', in: 'blue', out: 'green' }
    vi.spyOn(await import('src/ts/storage/fileSelection'), 'selectDomFiles').mockResolvedValueOnce([
        new File([JSON.stringify({ type: 'regex', data: [imported] })], 'rules.json'),
    ])
    importRegex.click()
    await vi.waitFor(() => expect(button(imported.comment)).toBeDefined(), { timeout: 5000 })

    const advanced = surface === 'mobile' ? button(language.advanced) : menu.querySelector('.lucide-activity')!.closest('button')
    advanced!.click()
    await vi.waitFor(() => expect(menu.textContent).toContain(language.noBias), { timeout: 5000 })
    const systemPrompt = 'Synthetic system prompt'
    const label = [...menu.querySelectorAll('span')].find(node => node.textContent?.trim().startsWith(language.systemPrompt))!
    changeInput([...menu.querySelectorAll('textarea')].find(node =>
        label.compareDocumentPosition(node) & Node.DOCUMENT_POSITION_FOLLOWING)!, systemPrompt)
    toggle(language.hideChatIcon)
    await current.svelte.tick()

    const speech = surface === 'mobile' ? button('TTS') : menu.querySelector('.lucide-volume-2')!.closest('button')
    speech!.click()
    await vi.waitFor(() => expect(menu.querySelector('option[value="openai"]')).not.toBeNull(), { timeout: 5000 })
    await selectView('openai')
    await vi.waitFor(() => expect(current.selected().oaiTTSConfig).toBeDefined(), { timeout: 5000 })
    const { reopened } = await reopenWindowedChat(current)
    expect((await reopened.readCharacter(interactionCharacterId))?.value).toMatchObject({
        desc, viewScreen: 'emotion', inlayViewScreen: true, newGenData: { emotionInstructions },
        backgroundHTML, onboarding: { enabled: true },
        triggerscript: [{ type: 'start', effect: [] }],
        customscript: [{ comment: '', type: 'editinput', in: '', out: '' }, imported],
        systemPrompt, hideChatIcon: true, ttsMode: 'openai', oaiTTSConfig: { enabled: false },
    })
    expectHistoryNotLoaded(current)
}, 60_000)

it('keeps and exports portrait, emotion and gallery uploads with pending asset edits in a windowed chat', async () => {
    const { current, menu, button, language } = await openBasicEditor('desktop')
    const { configureBlobStoreStorageProvider, resolveBlobStore } = await import('src/ts/storage/platformBlobStore')
    const files = new Map<string, Uint8Array>()
    configureBlobStoreStorageProvider(async () => ({
        setItem: async (key, bytes) => files.set(key, bytes),
        getItem: async key => files.get(key) ?? null,
        removeItem: async key => files.delete(key),
        keys: async () => [...files.keys()],
    }))
    const picker = vi.spyOn(await import('src/ts/storage/fileSelection'), 'selectDomFiles')
    const portrait = imageFixture('gif')
    const emotion = imageFixture('webp')
    picker.mockResolvedValueOnce([new File([portrait], 'face.gif')])
        .mockResolvedValueOnce([new File([emotion], 'smile.webp')])
        .mockResolvedValueOnce([new File(['.first{}'], 'first.css')])
        .mockResolvedValueOnce([new File(['.second{}'], 'second.css')])
    menu.querySelector('.lucide-smile')!.closest('button')!.click()
    await vi.waitFor(() => expect(button(language.charIcon)).toBeDefined())
    menu.querySelector('.border-dashed .lucide-plus')!.closest('button')!.click()
    await vi.waitFor(() => expect(current.selected().image).toMatch(/\.gif$/), { timeout: 5000 })
    button(language.viewScreen)!.click()
    await current.svelte.tick()
    selectCharacterView(menu, 'emotion')
    await current.svelte.tick()
    menu.querySelector('.lucide-plus')!.closest('button')!.click()
    await vi.waitFor(() => expect(current.selected().emotionImages[0]?.[0]).toBe('smile'), { timeout: 5000 })
    button(language.additionalAssets)!.click()
    await current.svelte.tick()
    menu.querySelector<HTMLButtonElement>('table th button')!.click()
    await vi.waitFor(() => expect(menu.querySelector('table input')).not.toBeNull(), { timeout: 5000 })
    changeInput(menu.querySelector<HTMLInputElement>('table input')!, 'renamed')
    await current.svelte.tick()
    const { galleryText } = await import('src/ts/gallery/strings')
    const text = galleryText()
    button(text.gallery)!.click()
    await current.svelte.tick()
    button(text.add)!.click()
    await vi.waitFor(() => expect(current.selected().additionalAssets).toHaveLength(2), { timeout: 5000 })
    menu.querySelector<HTMLButtonElement>('.asset-close')!.click()
    await current.svelte.tick()
    const { reopened } = await reopenWindowedChat(current)
    const saved = (await reopened.readCharacter(interactionCharacterId))!.value
    expect(saved).toMatchObject({
        viewScreen: 'emotion', emotionImages: [['smile', expect.stringMatching(/\.webp$/)]],
        additionalAssets: [['renamed', expect.any(String), 'css'], ['second', expect.any(String), 'css']],
    })
    const blobs = await resolveBlobStore()
    expect(await blobs.read(saved.image!)).toEqual(portrait)
    expect(await blobs.read(saved.emotionImages[0][1])).toEqual(emotion)
    expect(await blobs.read(saved.additionalAssets![0][1])).toEqual(new TextEncoder().encode('.first{}'))
    expect(await blobs.read(saved.additionalAssets![1][1])).toEqual(new TextEncoder().encode('.second{}'))

    menu.querySelector('.lucide-share-2')!.closest('button')!.click()
    await vi.waitFor(() => expect(button(language.exportCharacter)).toBeDefined(), { timeout: 5000 })
    vi.spyOn(await import('src/ts/alert'), 'alertCardExport').mockResolvedValue({ type: '', type2: 'json' })
    const download = vi.spyOn(await import('src/ts/globalApi.svelte'), 'downloadFile').mockResolvedValue(true)
    button(language.exportCharacter)!.click()
    await vi.waitFor(() => expect(download).toHaveBeenCalled(), { timeout: 5000 })
    const card = JSON.parse(new TextDecoder().decode(download.mock.calls[0][1] as Uint8Array))
    expect(card.data.name).toBe(saved.name)
    expect(card.data.assets.map((asset: { name: string }) => asset.name)).toEqual(expect.arrayContaining(['smile', 'renamed', 'second']))
    expectHistoryNotLoaded(current)
}, 60_000)

async function openLoreEditor(surface: 'desktop' | 'mobile') {
    const { current, menu, button, language } = await openBasicEditor(surface)
    const lore = surface === 'mobile' ? button(language.loreBook) : menu.querySelector('.lucide-book')!.closest('button')
    lore!.click()
    await vi.waitFor(() => expect(menu.textContent).toContain(language.globalLoreInfo), { timeout: 5000 })
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')

    // The desktop sidebar has its own Chat button above the lore tabs.
    const chatTab = [...menu.querySelectorAll('button')].find(node =>
        node.textContent?.trim() === language.Chat && node.nextElementSibling?.textContent?.trim() === language.settings)!
    async function addEntry() {
        menu.querySelector('.lucide-plus')!.closest('button')!.click()
        await current.svelte.tick()
        const row = menu.querySelector<HTMLElement>('[data-risu-idgroup][data-risu-idx="0"]')!
        row.querySelector('button')!.click()
        await current.svelte.tick()
        return row.querySelector('textarea')!
    }
    return { current, menu, language, chatTab, addEntry }
}

it.each(['desktop', 'mobile'] as const)('saves character and chat lore independently in the %s window', async (surface) => {
    const { current, menu, language, chatTab, addEntry } = await openLoreEditor(surface)
    changeInput(await addEntry(), 'Character lore')
    await current.svelte.tick()
    chatTab.click()
    await current.svelte.tick()
    expect(menu.textContent).toContain(language.localLoreInfo)
    changeInput(await addEntry(), 'Conversation lore')
    await current.svelte.tick()

    current.database.getDatabase().useExperimental = true
    ;(chatTab.nextElementSibling as HTMLButtonElement).click()
    await current.svelte.tick()
    const toggle = (name: string) => [...menu.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')]
        .find(input => input.alt === name)!.click()
    toggle(language.useGlobalSettings)
    await current.svelte.tick()
    toggle(language.recursiveScanning)
    toggle(language.lorePlus)
    await current.svelte.tick()
    await current.runtime.flushPendingData('windowed-lore-edits')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value).toMatchObject({
        globalLore: [{ content: 'Character lore' }], loreSettings: { recursiveScanning: true }, lorePlus: true,
    })
    const chat = await current.raw.readConversationMetadata(interactionCharacterId, interactionConversationId)
    expect(chat?.value.conversation.localLore).toMatchObject([{ content: 'Conversation lore' }])
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
}, 60_000)

it('counts a lore prompt against the messages its macros need without loading the history', async () => {
    const { current, menu, language, chatTab, addEntry } = await openLoreEditor('desktop')
    chatTab.click()
    await current.svelte.tick()
    const { encodeCounts } = await import('src/ts/tokenizer')
    const [plain, expanded, rows] = await encodeCounts(['Latest:', 'Latest: Synthetic interaction row 4999', 'Rows: 5000'])
    const prompt = await addEntry()
    const count = () => menu.querySelector('[data-risu-idgroup] span.text-textcolor2.mt-2.mb-2')?.textContent?.trim()
    changeInput(prompt, 'Latest:')
    await vi.waitFor(() => expect(count()).toBe(`${plain} ${language.tokens}`))
    expect(current.fullReads).toEqual([])

    const [idle] = await encodeCounts(['Idle: 00:00:00'])
    changeInput(prompt, 'Idle: {{idle_duration}}')
    await vi.waitFor(() => expect(count()).toBe(`${idle} ${language.tokens}`))
    expect(current.fullReads).toEqual([])

    prompt.focus()
    const draft = 'Latest: {{lastmessage}}'
    changeInput(prompt, draft)
    await vi.waitFor(() => expect(count()).toBe(`${expanded} ${language.tokens}`), { timeout: 5000 })
    expect(document.activeElement).toBe(prompt)
    expect(prompt.value).toBe(draft)

    changeInput(prompt, 'Rows: {{arraylength::{{history::role}}}}')
    await vi.waitFor(() => expect(count()).toBe(`${rows} ${language.tokens}`), { timeout: 10_000 })
    changeInput(prompt, draft)
    await vi.waitFor(() => expect(count()).toBe(`${expanded} ${language.tokens}`), { timeout: 5000 })
    expectHistoryNotLoaded(current)
    await current.runtime.flushPendingData('lore-macro-edit')
    const chat = await current.raw.readConversationMetadata(interactionCharacterId, interactionConversationId)
    expect(chat?.value.conversation.localLore).toMatchObject([{ content: draft }])
}, 60_000)

it('recounts the previous character reply when edited behind a user message', async () => {
    const { current, menu, language } = await openBasicEditor('desktop', 5001)
    const { encodeCounts } = await import('src/ts/tokenizer')
    const [context, original, edited, indexed, restored] = await encodeCounts([
        'null 00:00:00 00:00:00 00:00:00 00:00:00',
        '00:00:00 Synthetic interaction row 4999',
        '00:00:00 OK',
        'OK',
        'Synthetic interaction row 4999',
    ])
    const description = menu.querySelector('textarea')!
    const count = () => menu.querySelector('span.text-textcolor2.mb-6')?.textContent?.trim()
    changeInput(description, '{{role}} {{messagetime}} {{messagedate}} {{messageidleduration}} {{idleduration}}{{lastusermessage}}')
    await vi.waitFor(() => expect(count()).toBe(`${context} ${language.tokens}`), { timeout: 5000 })
    expect(current.fullReads).toEqual([])
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')

    changeInput(description, '{{idleduration}} {{lastcharmessage}}')
    await vi.waitFor(() => expect(count()).toBe(`${original} ${language.tokens}`), { timeout: 5000 })
    await editMessage(current, 4999, 'OK')
    await vi.waitFor(() => expect(count()).toBe(`${edited} ${language.tokens}`), { timeout: 5000 })

    changeInput(description, '{{previouschatlog::4999}}')
    await vi.waitFor(() => expect(count()).toBe(`${indexed} ${language.tokens}`), { timeout: 5000 })
    await editMessage(current, 4999, 'Synthetic interaction row 4999')
    await vi.waitFor(() => expect(count()).toBe(`${restored} ${language.tokens}`), { timeout: 5000 })
    expectHistoryNotLoaded(current)
}, 60_000)

// The mobile editor replaces the message list, whose rows keep a loaded chat whole while they are on screen.
it.each(['before', 'after'] as const)('returns the chat to windowed under an editor opened %s another feature loaded the history', async (opened) => {
    let lease: CompleteConversationLease | undefined
    const load = async ({ runtime, svelte }: Surface) => {
        lease = await runtime.acquireCompleteConversation('synthetic-feature', runtime.captureSelectedConversationTarget()!)
        await svelte.tick()
        expect(runtime.getSelectedConversationMode()).toBe('complete')
    }
    const { current, menu } = await openBasicEditor('mobile', 200, opened === 'after' ? load : undefined)
    const { runtime } = current
    const description = menu.querySelector('textarea')!
    description.focus()
    if (opened === 'before') await load(current)
    changeInput(description, 'Typed while loaded')
    await current.svelte.tick()
    lease!.release()
    await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('windowed'), { timeout: 5000 })
    await current.svelte.tick()

    expect(menu.querySelector('textarea')).toBe(description)
    expect(description.closest('[inert]')).toBeNull()
    expect(document.activeElement).toBe(description)
    changeInput(description, 'Typed after release')
    await current.svelte.tick()
    await runtime.flushPendingData('editor-after-other-feature')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value).toMatchObject({ desc: 'Typed after release' })
    expect(runtime.getSelectedConversationMode()).toBe('windowed')
}, 60_000)

it('keeps typing in the description while its latest message is read and counts the expanded text', async () => {
    const { current, menu, language } = await openBasicEditor('desktop')
    const { encodeCounts } = await import('src/ts/tokenizer')
    const [plain, expanded] = await encodeCounts(['Latest:', 'Latest: Synthetic interaction row 4999!'])
    const description = menu.querySelector('textarea')!
    const count = () => menu.querySelector('span.text-textcolor2.mb-6')?.textContent?.trim()
    description.focus()
    changeInput(description, 'Latest:')
    await vi.waitFor(() => expect(count()).toBe(`${plain} ${language.tokens}`))
    expect(current.fullReads).toEqual([])

    const firstCount = () => menu.querySelectorAll('span.text-textcolor2.mb-6')[1]?.textContent?.trim()
    changeInput(menu.querySelectorAll('textarea')[1], '{{description}}')
    await vi.waitFor(() => expect(firstCount()).toBe(`${plain} ${language.tokens}`))
    const longer = 'Latest: Synthetic interaction row 4999!'
    changeInput(description, longer)
    await vi.waitFor(() => expect(firstCount()).toBe(`${expanded} ${language.tokens}`))
    expect(current.fullReads).toEqual([])

    const pending = new Promise<void>(resolve => { releaseComplete = resolve })
    let waiting = false
    const acquire = vi.mocked(current.runtime.store.acquireRevision)
    const acquireLease = acquire.getMockImplementation()!
    acquire.mockImplementation(async (revision) => {
        const lease = await acquireLease(revision)
        return Object.assign(Object.create(lease), {
            readConversationWindow: async (query: Parameters<typeof lease.readConversationWindow>[0]) => {
                if (query.startIndex === 4999 && query.limit === 1) {
                    waiting = true
                    await pending
                }
                return lease.readConversationWindow(query)
            },
        })
    })
    const macro = 'Latest: {{lastmessage}}'
    changeInput(description, macro)
    await vi.waitFor(() => expect(waiting).toBe(true), { timeout: 5000 })
    expect(count()).toBe('')
    expect(document.activeElement).toBe(description)
    const draft = macro + '!'
    changeInput(description, draft)
    await current.svelte.tick()
    expect(count()).toBe('')

    releaseComplete!()
    await vi.waitFor(() => expect(count()).toBe(`${expanded} ${language.tokens}`), { timeout: 5000 })
    expect(document.activeElement).toBe(description)
    expect(description.value).toBe(draft)
    expect(current.selected().desc).toBe(draft)
    const replacement = 'OK'
    const [edited] = await encodeCounts([`Latest: ${replacement}!`])
    await editMessage(current, 4999, replacement)
    await vi.waitFor(() => expect(count()).toBe(`${edited} ${language.tokens}`), { timeout: 5000 })
    expect(document.activeElement).toBe(description)
    expect(description.value).toBe(draft)
    await current.runtime.flushPendingData('save-typed-description')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value).toMatchObject({ desc: draft })
    expectHistoryNotLoaded(current)
}, 60_000)

it.each([
    ['Latest: {{lastmessage}}', 'Latest: Synthetic interaction row 4999'],
    ['Idle: {{idleduration}}', 'Idle: [Cannot get time, message was sent in older version]'],
])('previews and saves the mobile description draft %s', async (draft, expected) => {
    vi.doMock('src/ts/platform', async () =>
        (await import('src/ts/platform.testSupport')).platformModule({ runtime: 'web', os: 'android' }))
    const current = await mountSurface('mobile')
    await waitForLatest()
    const { language } = await import('src/lang')
    disposeSaveObserver = await observeEdits(current)
    current.stores.MobileGUI.set(true)
    current.stores.MobileSideBar.set(2)
    const strings = language.risuNest.textEditor
    const open = () => target.querySelector<HTMLButtonElement>(`button[aria-label="${strings.open}"]`)
    await vi.waitFor(() => expect(open()).not.toBeNull())
    open()!.click()
    await current.svelte.tick()
    const popup = target.querySelector<HTMLElement>('[data-text-editor-popup]')!
    const action = (label: string) => [...popup.querySelectorAll('button')].find(node => node.textContent?.trim() === label)!
    const preview = () => target.querySelector('[data-text-editor-preview]')?.textContent
    changeInput(popup.querySelector('textarea')!, 'Role: {{role}}{{previoususerchat}}')
    await current.svelte.tick()
    // The popup loads its preview when it is first opened, which is not what the wait below is for.
    await import('../Others/TextEditorPreview.svelte')
    action(language.preview).click()
    await vi.waitFor(() => expect(preview()).toBe('Role: null'))
    expect(current.fullReads).toEqual([])
    action(language.edit).click()
    await current.svelte.tick()

    changeInput(popup.querySelector('textarea')!, draft)
    await current.svelte.tick()
    expect(current.fullReads).toEqual([])
    action(language.preview).click()
    await vi.waitFor(() => expect(preview()).toBe(expected), { timeout: 5000 })
    expectHistoryNotLoaded(current)
    expect(current.selected().desc).toBe('')
    action(strings.save).click()
    await vi.waitFor(() => expect(target.querySelector('[data-text-editor-popup]')).toBeNull())
    await current.runtime.flushPendingData('save-previewed-description')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value).toMatchObject({ desc: draft })
}, 60_000)

it.each([
    ['openai', 'oaiTTSConfig', 'basic', { enabled: false, format: 'mp3' }],
    ['novelai', 'naittsConfig', 'basic', { customvoice: false, voice: 'Aini', version: 'v2' }],
    ['gptsovits', 'gptSoVitsConfig', 'lore', { ref_audio_data: { fileName: '', assetId: '' }, speed: 1, text_lang: 'auto' }],
    ['fishspeech', 'fishSpeechConfig', 'lore', { model: { _id: '' }, chunk_length: 200, normalize: false }],
] as const)('initializes and saves missing %s speech settings in the windowed character editor', async (mode, field, tab, defaults) => {
    const current = await mountSurface('desktop')
    await waitForLatest()
    const { mutateCharacterDetailFields } = await import('src/ts/storage/persistentDataRuntime.svelte')
    const saved = { enabled: true, format: 'opus' } as const
    await mutateCharacterDetailFields(interactionCharacterId, 'seed-legacy-tts', ({ character }) => {
        character.ttsMode = mode
        if (mode !== 'openai') character.oaiTTSConfig = saved
    })
    expect(current.selected()[field]).toBeUndefined()
    disposeSaveObserver = await observeEdits(current)
    await current.svelte.tick()
    current.stores.CharConfigSubMenu.set(tab === 'lore' ? 3 : 0)
    current.stores.botMakerMode.set(true)
    await vi.waitFor(() => expect(current.selected()[field]).toMatchObject(defaults), { timeout: 5000 })
    await current.runtime.flushPendingData('character-editor-speech-defaults')
    const stored = (await current.raw.readCharacter(interactionCharacterId))!.value
    expect(stored).toMatchObject({ ttsMode: mode, [field]: defaults })
    if (mode !== 'openai') expect(stored).toMatchObject({ oaiTTSConfig: saved })
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
}, 60_000)

it('saves rapid popup chat list renames on close without loading either history', async () => {
    const current = await mountSurface('mobile')
    await waitForLatest()
    current.database.getDatabase().showMenuChatList = true
    const siblingId = 'synthetic-popup-sibling'
    expect(await current.characters.editSelectedChatList(interactionCharacterId, 'import-chat', owner => {
        owner.chats.push({
            id: siblingId, name: 'Sibling', note: 'Unloaded note', localLore: [],
            message: [{ role: 'user', data: 'Sibling history' }],
        })
        return null
    })).toBe(true)
    const { createPersistentDataStore } = await import('src/ts/storage/persistentDataStoreFactory')
    const before = createPersistentDataStore()
    await before.open()
    const original = (await before.readConversation(interactionCharacterId, interactionConversationId))!.value
    const sibling = (await before.readConversation(interactionCharacterId, siblingId))!.value
    disposeSaveObserver = await observeEdits(current)
    await current.svelte.tick()
    await current.runtime.flushPendingDataLocally('popup-setup')

    const openEditor = async () => {
        target.querySelector('.default-chat-screen .lucide-menu')!.closest('button')!.click()
        await current.svelte.tick()
        target.querySelector('.lucide-database')!.parentElement!.click()
        await current.svelte.tick()
        expect(current.completeLeases, 'opening the popup promoted the selected chat').not.toHaveBeenCalled()
        await vi.waitFor(() => expect(target.querySelector('.lucide-square-pen')).not.toBeNull())
        const edit = target.querySelector('.lucide-square-pen')!.closest('button')!
        const popup = edit.closest('.break-any')!
        edit.click()
        await current.svelte.tick()
        const inputs = [...popup.querySelectorAll('input')]
        expect(inputs).toHaveLength(2)
        return { inputs, close: () => popup.querySelector('.lucide-x')!.closest('button')!.click() }
    }
    function typeName(input: HTMLInputElement, name: string) {
        input.value = name
        input.dispatchEvent(new Event('input', { bubbles: true }))
    }
    const first = await openEditor()
    expect(first.inputs.map(input => input.value)).toEqual([original.name, sibling.name])
    typeName(first.inputs[1], '')
    await current.svelte.tick()
    await current.runtime.flushPendingDataLocally('empty-popup-name')
    expect((await current.raw.readConversationMetadata(interactionCharacterId, siblingId))?.value.conversation.name,
        'clearing a sibling name in the popup').toBe('')
    typeName(first.inputs[0], 'Selected')
    typeName(first.inputs[1], 'Partial')
    typeName(first.inputs[1], 'Final')
    first.close()
    await current.svelte.tick()
    expect(target.querySelector('.lucide-square-pen')).toBeNull()
    await current.runtime.flushPendingDataLocally('popup-closed')

    const reopened = await openEditor()
    expect(reopened.inputs.map(input => input.value)).toEqual(['Selected', 'Final'])
    expect((await current.raw.readConversationMetadata(interactionCharacterId, siblingId))?.value.conversation.name).toBe('Final')

    // A received order moves the focused sibling above the selected chat.
    const focused = reopened.inputs[1]
    focused.focus()
    const { runtime } = current
    const key = JSON.stringify(['order', 'conversations', interactionCharacterId])
    const ids = [siblingId, interactionConversationId]
    const folders = (await current.raw.readCharacter(interactionCharacterId))!.value.chatFolders
    runtime.store.lwwStageReceive = async () => undefined
    runtime.store.lwwFinishReceive = async () => undefined
    runtime.store.lwwApplyReceive = async () => {
        const result = await current.raw.commit({
            expectedRevision: runtime.revision,
            unitMutations: [{ type: 'set', key, value: { ids, folders } }],
        })
        return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
    }
    await runtime.applyLwwReceive({
        bindingAuthority: '1', requestId: 'popup-order', changes: [],
        progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100',
    })
    await current.svelte.tick()
    expect(current.selected().chats.map(chat => chat.id)).toEqual(ids)
    expect(document.activeElement).toBe(focused)
    typeName(focused, 'After reorder')
    reopened.close()
    await current.svelte.tick()
    await runtime.flushPendingDataLocally('popup-reordered')
    expect(current.fullReads).toEqual([])
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')
    const reader = createPersistentDataStore()
    await reader.open()
    expect((await reader.readConversation(interactionCharacterId, siblingId))?.value,
        'typing after a received reorder renames the focused sibling').toEqual({ ...sibling, name: 'After reorder' })
    expect((await reader.readConversation(interactionCharacterId, interactionConversationId))?.value)
        .toEqual({ ...original, name: 'Selected' })
}, 60_000)

it.each([
    { surface: 'desktop', mode: 'windowed' },
    { surface: 'mobile', mode: 'windowed' },
    { surface: 'desktop', mode: 'complete' },
] as const)('saves the $surface chat list toggle edits of a $mode conversation', async ({ surface, mode }) => {
    const current = await mountSurface(surface)
    await waitForLatest()
    if (mode === 'complete') {
        const lease = await current.runtime.acquireCompleteConversation('synthetic-toggle-binding')
        releaseComplete = () => lease.release()
        expect(current.runtime.getSelectedConversationMode()).toBe('complete')
    }
    const { language } = await import('src/lang')
    const db = current.database.getDatabase()
    db.customPromptTemplateToggle = 'probe=Probe toggle'
    db.hypaV3 = true
    if (surface === 'mobile') current.stores.MobileSideBar.set(1)
    else mounted!.showMenu(true)
    const toggleSwitch = async (name: string) => {
        let input: HTMLInputElement | null = null
        await vi.waitFor(() => {
            const label = [...target.querySelectorAll('label')].find((node) => node.textContent?.trim() === name)
            input = label ? target.querySelector<HTMLInputElement>(`#${CSS.escape(label.getAttribute('for')!)}`) : null
            expect(input?.disabled).toBe(false)
        })
        input!.click()
    }
    const selectedChat = () => current.selected().chats[current.selected().chatPage]
    const savedChat = async () =>
        (await current.raw.readConversationMetadata(interactionCharacterId, interactionConversationId))?.value.conversation

    await toggleSwitch(language.localToggles)
    await finishedEdit('local-toggle-mode')
    expect(selectedChat().useLocallySetGlobalVariables).toBe(true)
    await toggleSwitch('Probe toggle')
    await finishedEdit('toggle-value')
    expect(selectedChat().GLGlobalVariables?.toggle_probe).toBe('1')
    await current.runtime.flushPendingData('sidebar-local-toggles')
    expect((await savedChat())?.useLocallySetGlobalVariables).toBe(true)
    expect((await savedChat())?.GLGlobalVariables?.toggle_probe).toBe('1')
    expect(db.globalChatVariables.toggle_probe).toBeUndefined()

    await toggleSwitch(language.localToggles)
    await finishedEdit('local-toggle-mode')
    expect(selectedChat().useLocallySetGlobalVariables).toBe(false)
    const pin = await vi.waitFor(() => {
        const button = [...target.querySelectorAll('button')].find((node) => node.textContent?.trim() === '📌')
        expect(button).toBeDefined()
        return button!
    })
    pin.click()
    await finishedEdit('remove-local-toggle-value')
    expect(selectedChat().GLGlobalVariables?.toggle_probe).toBeUndefined()
    await current.runtime.flushPendingData('sidebar-unpin-toggle')
    expect((await savedChat())?.useLocallySetGlobalVariables).toBe(false)
    expect((await savedChat())?.GLGlobalVariables?.toggle_probe).toBeUndefined()
    if (mode === 'windowed') expect(current.fullReads).toEqual([])

    const { default: BindingLifecycle } = await import('../SideBars/ChatBindingLifecycle.svelte')
    bindingLifecycle = current.svelte.mount(BindingLifecycle, { target })
    db.globalChatVariables.toggle_probe = '0'
    await current.svelte.tick()
    target.querySelector<HTMLButtonElement>(`button[title="${language.bindToggles}"]`)!.click()
    await finishedEdit('chat-binding')
    expect((await savedChat())?.savedToggleValues).toEqual({ toggle_probe: '0' })
    const save = () => target.querySelector<HTMLButtonElement>(`button[title="${language.saveToggleChanges}"]`)!
    await vi.waitFor(() => expect(save().disabled).toBe(true))
    await toggleSwitch('Probe toggle')
    await current.svelte.tick()
    expect(save().disabled).toBe(false)
    expect(save().textContent).toContain('(1)')
    expect(db.globalChatVariables.toggle_probe).toBe('0')

    disposeSaveObserver = await observeEdits(current)
    const nextJailbreak = !db.jailbreakToggle
    db.jailbreakToggle = nextJailbreak
    await current.svelte.tick()
    await vi.waitFor(async () => expect((await current.raw.readRoot()).value.jailbreakToggle).toBe(nextJailbreak), { timeout: 5000 })
    expect((await savedChat())?.savedToggleValues).toEqual({ toggle_probe: '0' })
    expect(db.globalChatVariables.toggle_probe).toBe('0')
    expect(save().disabled).toBe(false)
    save().click()
    await finishedEdit('chat-binding')
    expect((await savedChat())?.savedToggleValues).toEqual({ toggle_probe: '1' })
    await vi.waitFor(() => expect(db.globalChatVariables.toggle_probe).toBe('1'))
    await vi.waitFor(() => expect(save().disabled).toBe(true))
    disposeSaveObserver()
    disposeSaveObserver = undefined

    db.togglePresets = [{ name: 'Synthetic off', values: { toggle_probe: '0' }, promptPresetName: db.botPresets[db.botPresetsId]?.name }]
    const applyPreset = async () => {
        const presetsButton = await vi.waitFor(() => {
            const button = target.querySelector<HTMLButtonElement>(`button[title="${language.togglePresets}"]`)!
            expect(button.disabled).toBe(false)
            return button
        })
        presetsButton.click()
        await current.svelte.tick()
        target.querySelector<HTMLButtonElement>(`[role="dialog"] button[title="${language.apply}"]`)!.click()
        await vi.waitFor(() => expect(get(current.stores.alertStore).type).toBe('ask'))
        current.stores.alertStore.set({ type: 'none', msg: 'yes' })
        await vi.waitFor(() => expect(target.querySelector('[role="dialog"]')).toBeNull())
    }
    await applyPreset()
    expect(save().disabled).toBe(false)
    expect(db.globalChatVariables.toggle_probe).toBe('1')
    await current.runtime.flushPendingData('sidebar-preset-draft')
    expect((await savedChat())?.savedToggleValues).toEqual({ toggle_probe: '1' })
    save().click()
    await finishedEdit('chat-binding')
    expect((await savedChat())?.savedToggleValues).toEqual({ toggle_probe: '0' })
    await vi.waitFor(() => expect(db.globalChatVariables.toggle_probe).toBe('0'))
    await vi.waitFor(() => expect(save().disabled).toBe(true))

    await toggleSwitch(language.localToggles)
    await finishedEdit('local-toggle-mode')
    await toggleSwitch('Probe toggle')
    await finishedEdit('toggle-value')
    await toggleSwitch(language.localToggles)
    await finishedEdit('local-toggle-mode')
    await toggleSwitch('Probe toggle')
    await current.svelte.tick()
    expect(selectedChat().GLGlobalVariables?.toggle_probe).toBe('1')
    expect(save().disabled).toBe(false)
    save().click()
    await finishedEdit('chat-binding')
    expect((await savedChat())?.GLGlobalVariables?.toggle_probe).toBeUndefined()
    await vi.waitFor(() => expect(save().disabled).toBe(true))

    // Applying a preset replaces a local override the same way.
    await toggleSwitch(language.localToggles)
    await finishedEdit('local-toggle-mode')
    await toggleSwitch('Probe toggle')
    await finishedEdit('toggle-value')
    await toggleSwitch(language.localToggles)
    await finishedEdit('local-toggle-mode')
    expect(selectedChat().GLGlobalVariables?.toggle_probe).toBe('1')
    await applyPreset()
    expect(save().disabled).toBe(false)
    expect(selectedChat().GLGlobalVariables?.toggle_probe).toBe('1')
    save().click()
    await finishedEdit('chat-binding')
    expect((await savedChat())?.GLGlobalVariables?.toggle_probe).toBeUndefined()
    expect((await savedChat())?.savedToggleValues).toEqual({ toggle_probe: '0' })
    await vi.waitFor(() => expect(save().disabled).toBe(true))

    // The memory switch stores the character's own record without reading the conversation.
    const fullReadsBeforeMemory = [...current.fullReads]
    await toggleSwitch(language.ToggleHypaMemory)
    await finishedEdit('character-memory')
    expect(current.selected().supaMemory).toBe(true)
    await current.runtime.flushPendingData('sidebar-memory-toggle')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value.supaMemory).toBe(true)
    await toggleSwitch(language.ToggleHypaMemory)
    await finishedEdit('character-memory')
    expect(current.selected().supaMemory).toBe(false)
    await current.runtime.flushPendingData('sidebar-memory-toggle-off')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value.supaMemory).toBe(false)
    expect(current.fullReads).toEqual(fullReadsBeforeMemory)
    expect(current.runtime.getSelectedConversationMode()).toBe(mode)

    // The module menu opened from the chat list stores each scope without a complete conversation.
    db.moduleFolders = [{ id: 'tools', name: 'Tools' }]
    db.modules = [
        { id: 'synthetic-module-a', name: 'Synthetic module A', description: '', folderId: 'tools' },
        { id: 'synthetic-module-b', name: 'Synthetic module B', description: '', folderId: 'tools' },
    ]
    expect(selectedChat().modules).toBeUndefined()
    const fullReadsBeforeModules = [...current.fullReads]
    target.querySelector<HTMLButtonElement>('[data-module-scope-open]')!.click()
    const scopeButton = (moduleId: string, scope: string) => vi.waitFor(() => {
        const button = target.querySelector<HTMLButtonElement>(`[role="dialog"] [data-module-scope-row="${moduleId}"] [data-module-scope="${scope}"]`)
        expect(button?.disabled).toBe(false)
        return button!
    })
    const chatA = await scopeButton('synthetic-module-a', 'chat')
    // Two quick taps before either is stored keep both modules.
    chatA.click()
    ;(await scopeButton('synthetic-module-b', 'chat')).click()
    await finishedEdit('module-scope')
    await finishedEdit('module-scope')
    expect(selectedChat().modules).toEqual(['synthetic-module-a', 'synthetic-module-b'])
    expect((await savedChat())?.modules).toEqual(['synthetic-module-a', 'synthetic-module-b'])
    // Turning a scope off and on again before the first edit is stored keeps the last choice.
    const chatB = await scopeButton('synthetic-module-b', 'chat')
    chatB.click()
    chatB.click()
    await current.svelte.tick()
    expect(chatB.getAttribute('aria-pressed')).toBe('true')
    await finishedEdit('module-scope')
    await finishedEdit('module-scope')
    expect((await savedChat())?.modules).toEqual(['synthetic-module-a', 'synthetic-module-b'])
    // Opening the menu and every scope read no messages.
    const batch = target.querySelector<HTMLButtonElement>(`button[aria-label="Tools ${language.risuNest.moduleCatalog.batch}"]`)!
    batch.click()
    await current.svelte.tick()
    const group = target.querySelector(`[aria-label="Tools ${language.risuNest.moduleScope.chat}"]`)!
    const buttonNamed = (root: ParentNode, text: string) => [...root.querySelectorAll('button')].find(button => button.textContent.trim() === text)!
    const disable = buttonNamed(group, language.risuNest.moduleCatalog.disable)
    expect(disable.disabled).toBe(false)
    disable.click()
    await finishedEdit('module-scope')
    await current.svelte.tick()
    expect((await savedChat())?.modules).toEqual([])
    buttonNamed(target, language.risuNest.moduleCatalog.undo).click()
    await finishedEdit('module-scope')
    expect((await savedChat())?.modules).toEqual(['synthetic-module-a', 'synthetic-module-b'])
    expect(current.fullReads).toEqual(fullReadsBeforeModules)
    ;(await scopeButton('synthetic-module-a', 'character')).click()
    await finishedEdit('module-scope')
    expect(current.fullReads).toEqual(fullReadsBeforeModules)
    ;(await scopeButton('synthetic-module-b', 'global')).click()
    await finishedEdit('module-scope')
    await current.svelte.tick()
    expect(chatA.getAttribute('aria-pressed')).toBe('true')
    expect((await scopeButton('synthetic-module-a', 'global')).getAttribute('aria-pressed')).toBe('false')
    chatA.click()
    await finishedEdit('module-scope')
    expect((await savedChat())?.modules).toEqual(['synthetic-module-b'])
    expect((await current.raw.readCharacter(interactionCharacterId))?.value.modules).toEqual(['synthetic-module-a'])
    expect(db.enabledModules).toEqual(['synthetic-module-b'])
    expect(current.fullReads).toEqual(fullReadsBeforeModules)
    target.querySelector<HTMLButtonElement>(`[role="dialog"] button[aria-label="${language.close}"]`)!.click()
    await vi.waitFor(() => expect(target.querySelector('[role="dialog"]')).toBeNull())

    // Later edits of the same chat still save.
    expect(await current.characters.editSelectedChatList(interactionCharacterId, 'after-sidebar-toggles', (owner) => {
        owner.chats[owner.chatPage].name = 'Renamed after toggles'
        return null
    })).toBe(true)
    expect((await savedChat())?.name).toBe('Renamed after toggles')
}, 60_000)

it('applies delayed folder color and deletion by identity after persisted folder order changes', async () => {
    const current = await mountSurface('desktop')
    await waitForLatest()
    folder('folder-a').querySelectorAll<HTMLElement>('[role="button"]')[0].click()
    await vi.waitFor(() => expect(get(current.stores.alertStore).type).toBe('select'))
    current.stores.alertStore.set({ type: 'none', msg: '0' })
    await vi.waitFor(() => expect(get(current.stores.alertStore).type).toBe('select'))
    expect(await current.characters.editSelectedChatList(interactionCharacterId, 'synthetic-color-dialog-reorder', (owner) => {
        owner.chatFolders = [owner.chatFolders![1], owner.chatFolders![0]]
        return null
    })).toBe(true)
    current.stores.alertStore.set({ type: 'none', msg: '1' })
    await finishedEdit('edit-chat-folder')
    expect(current.selected().chatFolders!.find((item) => item.id === 'folder-a')?.color).toBe('green')
    expect(current.selected().chatFolders!.find((item) => item.id === 'folder-b')?.color).not.toBe('green')
    await current.runtime.flushPendingData('mounted-folder-color')
    expect((await current.raw.readCharacter(interactionCharacterId))?.value.chatFolders?.find((item) => item.id === 'folder-a')?.color).toBe('green')

    folder('folder-a').querySelectorAll<HTMLElement>('[role="button"]')[2].click()
    await vi.waitFor(() => expect(get(current.stores.alertStore).type).toBe('ask'))
    expect(await current.characters.editSelectedChatList(interactionCharacterId, 'synthetic-concurrent-folder-order', (owner) => {
        owner.chatFolders = [owner.chatFolders![1], owner.chatFolders![0]]
        return null
    })).toBe(true)
    current.stores.alertStore.set({ type: 'none', msg: 'yes' })
    await finishedEdit('remove-chat-folder')
    expect(current.selected().chatFolders!.map((item) => item.id)).toEqual(['folder-b'])
    await current.runtime.flushPendingData('mounted-folder-delete')
    expect(current.selected().chats[0].folderId).toBeNull()
    expect((await current.raw.readCharacter(interactionCharacterId))?.value.chatFolders?.map((item) => item.id)).toEqual(['folder-b'])
    expect((await current.raw.readConversationMetadata(interactionCharacterId, interactionConversationId))?.value.conversation.folderId).toBeNull()
    expect(current.completeLeases).not.toHaveBeenCalled()
    expect(current.fullReads).toEqual([])
}, 60_000)

/** The real message rows of a short chat whose store revision the test moves. */
async function mountMovingChat(withoutId?: number, { thoughtsAt, surface = 'bookmark' }: { thoughtsAt?: number; surface?: 'desktop' | 'bookmark' } = {}) {
    const messages = (prefix: string, length: number): Message[] => Array.from({ length }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', data: `${index === thoughtsAt ? drawnThoughts : ''}${prefix} ${index}`, ...(index !== withoutId && { chatId: `${prefix}-${index}` }),
    }))
    const { runtime, raw } = await mountSurface(surface, {
        realChat: true, messages: messages('open', 10), sibling: messages('other', 2),
        root: { risunestChatEditPopup: false, askRemoval: false },
    })
    const store = runtime.store
    const rowAt = (index: number) => target.querySelector(`.default-chat-screen [data-chat-index="${index}"]`)?.closest('[data-chat-render-key]')
    const row = () => target.querySelector('.default-chat-screen [data-chat-id="open-5"]')?.closest('[data-chat-render-key]')
    await vi.waitFor(() => expect(rowAt(2)?.querySelector('.button-icon-edit') && rowAt(5)?.querySelector('.button-icon-edit')).toBeTruthy(), { timeout: 5000 })
    const add = async (conversationId: string, beforeCommit?: () => Promise<void>) => {
        await beforeCommit?.()
        const { revision } = await raw.readRoot()
        return raw.commit({ expectedRevision: revision, conversations: [{
            type: 'replace-range', characterId: interactionCharacterId, conversationId, start: 0, deleteCount: 0,
            messages: [{ role: 'user', data: 'added', chatId: crypto.randomUUID() }],
        }] })
    }
    const useNativeReceive = () => {
        const ipc = nativeReceiveIpc({
            revision: async () => (await raw.readRoot()).revision, apply: () => store.lwwApplyReceive!({} as never),
        })
        const call = (command: string) => (request?: unknown, capability?: unknown) => ipc(command, { request, capability }) as never
        const nativeReceive: typeof store.nativeReceive = {
            stageStored: call('server_sync_lww_stage_receive'), recover: call('pds_native_receive_recover'), prepare: call('pds_native_receive_prepare'),
            begin: call('pds_native_receive_begin'), advance: call('pds_native_receive_advance'), readPage: call('pds_native_receive_read_page'),
            acknowledgeDelivery: call('pds_native_receive_acknowledge_delivery'), finish: call('pds_lww_finish_receive'),
            retire: call('pds_native_receive_retire'), release: call('pds_native_receive_release'), cleanup: call('pds_native_receive_cleanup'),
        }
        Object.assign(store, { nativeReceive })
        // The test receives rows of the other chat only.
        store.rebaseConversationHistory = async () => ({
            kind: 'mapped', originalCount: 10, currentCount: 10, spans: [{ originalStart: 0, currentStart: 0, count: 10 }],
        })
        store.readNativeReceiveEvidence = async (lease) => nativeReceiveEvidence(lease.revision, 'remote')
    }
    return {
        runtime, store, row, rowAt, useNativeReceive, messages: messages('open', 10),
        storageOnlyWrite: (beforeCommit?: () => Promise<void>) =>
            runtime.runStorageOnlyMutation(async () => (await add(interactionSiblingId, beforeCommit)).revision),
        async receive(conversationId: string, beforeCommit?: () => Promise<void>) {
            const key = JSON.stringify(['messages', interactionCharacterId, conversationId])
            store.lwwStageReceive = store.lwwFinishReceive = async () => undefined
            store.lwwApplyReceive = async () => ({ ...await add(conversationId, beforeCommit), affectedKeys: [key], heldKeys: [], deferredKeys: [] })
            await runtime.applyLwwReceive({
                bindingAuthority: 'remote', requestId: crypto.randomUUID(), progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100',
                changes: [{ key, stamp: { physicalMs: '1', logical: '0', writerId: 'remote' }, value: { kind: 'deleted' } }],
            })
        },
        // A row also leaves the screen while its list is rebuilt, so only the stored messages tell that an action has ended.
        storesMessages: (expected: string[]) => vi.waitFor(async () => {
            await runtime.flushPendingData('message-action')
            const { value } = (await raw.readConversation(interactionCharacterId, interactionConversationId))!
            expect(value.message.map((message) => message.data)).toEqual(expected)
        }, { timeout: 5000 }),
    }
}

/** The thoughts of a message as the app draws them. In this DOM each sanitizing takes the first element of a text out. */
const drawnThoughts = '<i></i><i></i><i></i><details data-risu-thought><summary>Thoughts</summary>a thought</details>'

/** As in the app, where a row reads a chat held whole without keeping it whole. */
function drawRowsNatively() {
    vi.doMock('src/ts/parser/nativeDisplayRouting', () => ({ routesDisplayNatively: () => true }))
    vi.doMock('@tauri-apps/api/core', () => ({ invoke: async (command: string, args?: { request: { text: string } }) => {
        if (command === 'render_display_epoch') return 1
        if (command === 'render_display_cancel') return null
        if (command !== 'render_display_start') throw new Error(`Unexpected command ${command}`)
        return { session: null, step: { kind: 'done', html: args!.request.text, registrations: [], trim: true, styleHistory: false } }
    } }))
}

setFlagsFromString('--expose-gc')
/** Counting objects collects several times over, which takes seconds on the heap that this file builds up. */
const collectGarbage = runInNewContext('gc') as () => void

function released(whole: WeakRef<object>, action?: string) {
    return vi.waitFor(() => {
        vi.clearAllMocks()
        collectGarbage()
        expect(whole.deref() === undefined, action).toBe(true)
    }, { timeout: 5000, interval: 200 })
}

/** What a sandboxed plugin's database calls reach. */
async function pluginAccess(runtime: Awaited<ReturnType<typeof mountMovingChat>>['runtime']) {
    const { createProductionPluginDatabaseAccess } = await import('src/ts/plugins/pluginDatabaseAccess')
    const { getDatabase } = await import('src/ts/storage/database.svelte')
    return createProductionPluginDatabaseAccess({
        owner: 'synthetic-plugin', getLiveRuntime: () => runtime, getPersistentRevision: () => runtime.revision,
        commitPersistentUnitIntent: runtime.commitPersistentUnitIntent, flushPendingData: runtime.flushPendingDataLocally,
        assertPersistentMutationAllowed: runtime.assertPersistentMutationAllowed, getStorageAuthorityEpoch: runtime.getStorageAuthorityEpoch,
        getCompatibilityDatabase: getDatabase, getSelectedCharacterId: () => interactionCharacterId,
        captureSelectedConversationTarget: runtime.captureSelectedConversationTarget,
        acquireCompleteConversation: runtime.acquireCompleteConversation,
        refreshSelectedConversationAfterReplacement: runtime.refreshSelectedConversationAfterReplacement,
        invalidateActiveConversationSession: runtime.invalidateActiveConversationSession,
        reportIdentityReplacementRejected: vi.fn(), getNavigationGeneration: runtime.getNavigationGeneration,
        readPluginStorageSnapshot: async () => ({}), snapshot: <T>(value: T) => JSON.parse(JSON.stringify(value)) as T,
    })
}

it('asks at the end of a reply for every row that still shows its original, and for two rows of a chat just opened', async () => {
    drawRowsNatively()
    const asked: string[] = []
    let answer!: () => void
    const answered = new Promise<void>((resolve) => { answer = resolve })
    let reply!: () => void
    const replied = new Promise<void>((resolve) => { reply = resolve })
    const messages = Array.from({ length: 10 }, (_, index): Message => ({ role: index % 2 ? 'char' : 'user', data: `waiting ${index}`, chatId: `waiting-${index}` }))
    await mountSurface('bookmark', { realChat: true, messages }, async ({ database }) => {
        const { pluginV2 } = await import('src/ts/plugins/plugins.svelte')
        pluginV2.providers.set('synthetic-provider', async ({ prompt_chat }) => {
            const text = prompt_chat.at(-1)!.content
            if (!prompt_chat[0].content.includes('SYNTHETIC-TRANSLATION')) {
                await replied
                return { success: true, content: 'the reply' }
            }
            asked.push(text.replace(/<[^>]*>/g, '').trim())
            await answered
            return { success: true, content: `<p>translated ${text.replace(/<[^>]*>/g, '').trim()}</p>` }
        })
        Object.assign(database.getDatabase(), {
            translator: 'ko', autoTranslate: true, translatorType: 'llm', aiModel: 'custom', subModel: 'custom', currentPluginProvider: 'synthetic-provider',
            useStreaming: false, translatorPresets: [{ name: 'plain', prompt: 'SYNTHETIC-TRANSLATION', maxResponse: 100 }], translatorPresetId: 0,
        })
    })
    const { doingChat } = await import('src/ts/process/generationState')
    const texts = () => [...target.querySelectorAll('.default-chat-screen .chattext')].map((row) => row.textContent!.trim()).filter(Boolean)
    const originals = [...messages.map((message) => message.data), 'the question']
    await vi.waitFor(() => expect(asked).toHaveLength(2), { timeout: 5000 })
    await new Promise((resolve) => setTimeout(resolve, 200))
    expect(asked).toHaveLength(2)

    changeInput(target.querySelector<HTMLTextAreaElement>('textarea.input-text')!, 'the question')
    target.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
    await vi.waitFor(() => expect(texts().sort()).toEqual([...originals].sort()), { timeout: 5000 })
    expect(asked).toHaveLength(2)
    reply()
    await vi.waitFor(() => expect(get(doingChat)).toBe(false), { timeout: 5000 })
    await vi.waitFor(() => expect([...asked].sort()).toEqual([...originals, 'the reply'].sort()), { timeout: 5000 })
    answer()
    await vi.waitFor(() => expect(texts().sort()).toEqual([...originals, 'the reply'].map((text) => `translated ${text}`).sort()), { timeout: 5000 })
    expect(asked).toHaveLength(originals.length + 1)
}, 60_000)

it('keeps the row of each message that a command or a plugin leaves in its place, and only those', async () => {
    const translations: string[] = []
    vi.doMock('src/ts/translator/translator', async (original) => ({
        ...await original<typeof import('src/ts/translator/translator')>(),
        translateHTML: async (html: string) => {
            translations.push(html.replace(/<[^>]*>/g, '').trim())
            return html
        },
    }))
    drawRowsNatively()
    const { runtime, rowAt, storesMessages, messages } = await mountMovingChat()
    const { processMultiCommand } = await import('src/ts/process/command')
    const { DBState } = await import('src/ts/stores.svelte')
    const { getActiveConversationSession } = await import('src/ts/storage/persistentDataRuntime.svelte')
    Object.assign(DBState.db, { translator: 'ko', translatorType: 'llm' })
    const plugin = await pluginAccess(runtime)
    const texts = messages.map((message) => message.data)
    // What a person opened, selected or translated in a message lives in its text and in its component.
    const drawn = (stored: readonly string[]) => stored.map((text, index) => {
        const row = rowAt(index)
        const shown = [...row?.querySelector('.chattext')?.childNodes ?? []].find((node) => node.textContent?.trim() === text)
        return shown && [shown, row!.querySelector('.button-icon-edit')]
    })
    const settled = async (stored: readonly string[]) => {
        await vi.waitFor(() => expect(drawn(stored)).not.toContain(undefined), { timeout: 5000 })
        expect(rowAt(stored.length)).toBeUndefined()
        return drawn(stored).flat()
    }
    let before = await settled(texts)

    const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
    for (const [command, stored, keeps] of [
        ['/send added', [...texts, 'added'], true],
        ['/sendas reply', [...texts, 'added', 'reply'], true],
        ['/cut 0-11', [...texts, 'added'], true],
        // Every message moves to the place of another one with the same role.
        ['/del 9', [...texts.slice(2), 'added'], false],
        ['/cut 0-8', texts.slice(2), true],
        ['/cut 2-8', texts.slice(4), false],
        ['plugin', [...texts.slice(4), 'from the plugin'], true],
        ['/del 5', [...texts.slice(6), 'from the plugin'], false],
    ] as const) {
        let asked: string[] = []
        const staysWhole = command === '/del 5'
        if (staysWhole) {
            const view = await runtime.acquireCompleteConversation('synthetic-view')
            releaseComplete = () => view.release()
            await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'), { timeout: 5000 })
            // The same messages, written again under other IDs.
            const same = getActiveConversationSession()!.readRange(0, 7).messages.map((message, index) => ({ ...message, chatId: `again-${index}` }))
            getActiveConversationSession()!.transaction((transaction) => transaction.replaceTail(transaction.positionAt(0), same))
            await vi.waitFor(() => expect(target.querySelectorAll('.default-chat-screen [data-chat-id^="again-"]')).toHaveLength(7), { timeout: 5000 })
            expect((await settled(same.map((message) => message.data))).map((node, index) => node === before[index])).toEqual(before.map(() => true))
        }
        if (!keeps) {
            translations.length = 0
            for (const index of [0, stored.length - 2, stored.length - 1]) rowAt(index)!.querySelector<HTMLElement>('.button-icon-translate')!.click()
            await vi.waitFor(() => {
                expect(new Set(translations).size).toBe(3)
                expect(target.querySelector('.default-chat-screen .translating')).toBeNull()
            }, { timeout: 5000 })
            asked = [...translations]
        }
        if (command === 'plugin') {
            const chat = (await plugin.getChatFromIndex(0, 0, context))!
            chat.message.push({ role: 'char', data: 'from the plugin', chatId: 'from-the-plugin' })
            await plugin.setChatToIndex(0, 0, chat, context)
        } else {
            const lease = await runtime.acquireCompleteConversation('synthetic-command')
            await processMultiCommand(command)
            lease.release()
        }
        await storesMessages([...stored])
        await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe(staysWhole ? 'complete' : 'windowed'), { timeout: 5000 })
        const after = await settled(stored)
        if (keeps) expect(after.map((node, index) => index >= before.length || node === before[index])).toEqual(after.map(() => true))
        else {
            expect(after.filter((node) => before.includes(node))).toEqual([])
            expect(target.querySelector('.default-chat-screen .button-icon-translate.text-blue-400')).toBeNull()
            // A message that nobody translated would be a paid request.
            expect(translations.filter((text) => !asked.includes(text))).toEqual([])
        }
        before = after
    }
}, 60_000)

it('lets go of a chat that was loaded whole although its rows stay on the screen', async () => {
    drawRowsNatively()
    const { runtime, rowAt, storesMessages, messages } = await mountMovingChat(undefined, { thoughtsAt: 5 })
    const { processMultiCommand } = await import('src/ts/process/command')
    const { ReloadGUIPointer } = await import('src/ts/stores.svelte')
    const plugin = await pluginAccess(runtime)
    const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
    const settled = (stored: readonly string[]) => vi.waitFor(() => {
        expect(rowAt(stored.length)).toBeUndefined()
        expect(stored.map((_, index) => rowAt(index)?.querySelector('.chattext')?.textContent?.trim()))
            .toEqual(stored.map((data) => data.replace(/<[^>]+>/g, '')))
    }, { timeout: 5000 })
    const texts = messages.map((message) => message.data)
    await settled(texts)

    for (const [action, stored] of [
        ['draw', texts],
        ['greeting', texts],
        // Nothing asks for the display again while no text needs the conversation.
        ['display', texts],
        ['/send added', [...texts, 'added']],
        // Every row is drawn again while the chat is whole, and stays when it is paged out.
        ['/cut 1-11', [...texts.slice(1), 'added']],
        ['plugin', [...texts.slice(1), 'added', 'from the plugin']],
    ] as const) {
        target.querySelector<HTMLDetailsElement>('.default-chat-screen details[data-risu-thought]')!.open = true
        const loadedWhole = async () => {
            const lease = await runtime.acquireCompleteConversation('synthetic-command')
            if (action === 'draw') {
                await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'))
                ReloadGUIPointer.update((pointer) => pointer + 1)
            } else if (action === 'greeting') {
                await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'))
                app!.selected().firstMessage = 'another greeting'
                await vi.waitFor(() => expect(rowAt(-1)?.querySelector('.chattext')?.textContent?.trim()).toBe('another greeting'), { timeout: 5000 })
            } else if (action === 'display') {
                await vi.waitFor(() => expect(runtime.peekDisplayRecordRevision(interactionCharacterId, interactionConversationId)).not.toBeNull())
            } else if (action === 'plugin') {
                const chat = (await plugin.getChatFromIndex(0, 0, context))!
                chat.message.push({ role: 'char', data: 'from the plugin', chatId: 'from-the-plugin' })
                await plugin.setChatToIndex(0, 0, chat, context)
            } else await processMultiCommand(action)
            // Before the rows follow: a plugin replaces the session that the lease keeps whole.
            expect(runtime.getSelectedConversationMode()).toBe('complete')
            const { message } = app!.selected().chats[0]
            expect(message).toHaveLength(stored.length)
            const whole = new WeakRef(message)
            await settled(stored)
            lease.release()
            return whole
        }
        const whole = await loadedWhole()
        await storesMessages([...stored])
        await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('windowed'), { timeout: 5000 })
        await settled(stored)
        await released(whole, action)
    }
}, 60_000)

it.each(['stored', 'left'] as const)('lets go of a chat that was loaded whole while the text of a bookmark was edited and %s', async (end) => {
    drawRowsNatively()
    const { current, texts, stored, type } = await mountBookmarkedChat(false)
    const find = await openBookmark(current, 'open 5')
    const edit = async () => {
        await type(find, 'edited')
        const editor = find('.message-edit-area')!
        const lease = end === 'left' ? await current.runtime.acquireCompleteConversation('synthetic-view') : null
        if (!lease) find('.button-icon-edit')!.click()
        await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('complete'), { interval: 1 })
        const whole = new WeakRef(current.selected().chats[0].message)
        if (!lease) await vi.waitFor(() => expect(find('.chattext')?.textContent?.trim()).toBe('edited'), { interval: 1, timeout: 5000 })
        else await new Promise((resolve) => setTimeout(resolve, 100))
        expect(current.runtime.getSelectedConversationMode()).toBe('complete')
        current.stores.bookmarkListOpen.set(false)
        await vi.waitFor(() => expect(editor.isConnected).toBe(false))
        lease?.release()
        return { editor, whole }
    }
    // The browser keeps the field that was typed in last.
    const { editor, whole } = await edit()
    await vi.waitFor(async () => expect(await stored()).toEqual(end === 'stored' ? texts.with(5, 'edited') : texts), { timeout: 5000 })
    await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('windowed'), { timeout: 5000 })
    await released(whole)
    expect(editor.isConnected).toBe(false)
}, 60_000)

it('lets go of a chat that was loaded whole while the pictures of the character are shown', async () => {
    drawRowsNatively()
    const { runtime, messages, storesMessages } = await mountMovingChat(undefined, { surface: 'desktop' })
    const { language } = await import('src/lang')
    const { CharConfigSubMenu } = await import('src/ts/stores.svelte')
    const { processMultiCommand } = await import('src/ts/process/command')
    const menu = target.querySelector<HTMLElement>('[data-interaction-menu]')!
    Object.assign(app!.selected(), { image: 'portrait.png', ccAssets: [{ uri: 'other.png' }] })
    const tab = () => [...menu.querySelectorAll('button')].find((node) => node.textContent?.trim() === language.character)
    await vi.waitFor(() => expect(tab()).toBeDefined())
    tab()!.click()
    CharConfigSubMenu.set(1)
    const pictures = () => menu.querySelectorAll('.h-24.w-24').length
    await vi.waitFor(() => expect(pictures()).toBe(3), { timeout: 5000 })

    const loadedWhole = async () => {
        const lease = await runtime.acquireCompleteConversation('synthetic-command')
        const whole = new WeakRef(app!.selected().chats[0].message)
        await processMultiCommand('/send added')
        lease.release()
        return whole
    }
    const whole = await loadedWhole()
    await storesMessages([...messages.map((message) => message.data), 'added'])
    await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('windowed'), { timeout: 5000 })
    expect(pictures()).toBe(3)
    await released(whole)
}, 60_000)

it('deletes the pressed message when a received message is added above it', async () => {
    const { row, receive, messages, storesMessages } = await mountMovingChat()

    const receiving = receive(interactionConversationId)
    row()!.querySelector<HTMLButtonElement>('.button-icon-remove')!.click()
    await receiving

    await storesMessages(['added', ...messages.map((message) => message.data).filter((data) => data !== 'open 5')])
    await vi.waitFor(() => expect(row()).toBeUndefined())
}, 60_000)

it.each([['with an ID', undefined], ['without an ID', 5]] as const)('stores the text of an open editor of a message %s after another message was deleted', async (_case, withoutId) => {
    const { rowAt, messages, storesMessages } = await mountMovingChat(withoutId)
    const editor = (index: number) => rowAt(index)?.querySelector<HTMLTextAreaElement>('.message-edit-area') ?? null
    rowAt(5)!.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
    await vi.waitFor(() => expect(editor(5)).not.toBeNull())
    editor(5)!.value = 'typed text'
    editor(5)!.dispatchEvent(new Event('input', { bubbles: true }))

    rowAt(2)!.querySelector<HTMLButtonElement>('.button-icon-remove')!.click()
    const texts = messages.map((message) => message.data).filter((data) => data !== 'open 2')
    await storesMessages(texts)
    await vi.waitFor(() => expect(editor(4)?.value).toBe('typed text'))
    rowAt(4)!.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()

    await storesMessages(texts.map((data) => data === 'open 5' ? 'typed text' : data))
}, 60_000)

it.each(['another chat opens', 'its character closes'] as const)('keeps the place in a chat that is pressed again while %s, also once the whole chat is loaded', async (leaving) => {
    const current = await mountSurface('bookmark', { sibling: [{ role: 'user', data: 'Synthetic sibling row', chatId: 'sibling-0' }] })
    const { changeChatTo } = await import('src/ts/globalApi.svelte')
    const { clearCharacterSelection } = await import('../workingSetNavigation')
    await waitForLatest()
    current.stores.bookmarkListOpen.set(true)
    const navigationButton = () => target.querySelector<HTMLButtonElement>('[data-interaction-bookmarks] [role="button"] button[title]')
    await vi.waitFor(() => expect(navigationButton()).not.toBeNull())
    navigationButton()!.click()
    await vi.waitFor(() => expect(chatRow(123)?.getAttribute('data-message')).toBe('Synthetic interaction row 123'), { timeout: 5000 })
    await vi.waitFor(() => expect(chatRow(4990)).toBeNull())

    const older = leaving === 'another chat opens' ? changeChatTo(interactionSiblingId) : clearCharacterSelection()
    expect(await changeChatTo(interactionConversationId)).toBe(true)
    expect(await older).toBe(false)
    expect(chatRow(123)).not.toBeNull()

    const source = current.runtime.getActiveConversationViewportSource()
    const lease = await current.runtime.acquireCompleteConversation('synthetic-panel')
    releaseComplete = () => lease.release()
    expect(current.runtime.getActiveConversationViewportSource()).not.toBe(source)
    await current.svelte.tick()
    expect(chatRow(123)).not.toBeNull()
    expect(chatRow(4990)).toBeNull()
}, 60_000)

it.each([
    ['with an ID', 'as it is'], ['with an ID', 'after the whole chat was loaded'], ['with an ID', 'after the screen was left and shown again'],
    ['without an ID', 'as it is'], ['without an ID', 'after the whole chat was loaded'], ['without an ID', 'after the screen was left and shown again'],
] as const)('stores the text of an open editor of a message %s once its chat was pressed again while another chat opened, %s', async (id, saved) => {
    const { runtime, rowAt, messages, storesMessages } = await mountMovingChat(id === 'without an ID' ? 5 : undefined)
    const { changeChatTo } = await import('src/ts/globalApi.svelte')
    const preparations = vi.spyOn(runtime, 'captureWindowedMessageMutation')
    const editor = () => rowAt(5)?.querySelector<HTMLTextAreaElement>('.message-edit-area') ?? null
    rowAt(5)!.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
    await vi.waitFor(() => expect(editor()).not.toBeNull())
    editor()!.value = 'typed text'
    editor()!.dispatchEvent(new Event('input', { bubbles: true }))
    expect(await preparations.mock.results[0].value).not.toBeNull()

    const other = changeChatTo(interactionSiblingId)
    expect(await changeChatTo(interactionConversationId)).toBe(true)
    expect(await other).toBe(false)

    if (saved === 'after the whole chat was loaded') {
        const lease = await runtime.acquireCompleteConversation('synthetic-panel')
        releaseComplete = () => lease.release()
    } else if (saved === 'after the screen was left and shown again') {
        mounted!.showChat(false)
        await vi.waitFor(() => expect(rowAt(5)).toBeUndefined())
        mounted!.showChat(true)
    }
    await vi.waitFor(() => expect(editor()?.value).toBe('typed text'), { timeout: 5000 })
    rowAt(5)!.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
    await storesMessages(messages.map((message, index) => index === 5 ? 'typed text' : message.data))
}, 60_000)

it.each([
    ['{{previous_char_chat}}', 'open 3'], ['{{lastmessage}}', 'open 9'], ['{{previouschatlog::1}}', 'open 1'],
])('closes the editor of a message saved as %s and shows what it reads', async (macro, read) => {
    const { row, rowAt, messages, storesMessages } = await mountMovingChat()
    const editor = () => row()?.querySelector<HTMLTextAreaElement>('.message-edit-area') ?? null
    const shown = () => row()?.querySelector('.chattext')?.textContent?.trim()
    row()!.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
    await vi.waitFor(() => expect(editor()).not.toBeNull())
    editor()!.value = `Read ${macro}`
    editor()!.dispatchEvent(new Event('input', { bubbles: true }))
    row()!.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()

    const texts = messages.map((message, index) => index === 5 ? `Read ${macro}` : message.data)
    await storesMessages(texts)
    await vi.waitFor(() => expect(editor()).toBeNull())
    await vi.waitFor(() => expect(shown()).toBe(`Read ${read}`))

    // The row moves up before the history of its new place is prepared.
    rowAt(0)!.querySelector<HTMLButtonElement>('.button-icon-remove')!.click()
    await storesMessages(texts.slice(1))
    await vi.waitFor(() => expect(rowAt(4)).toBe(row()))
    await vi.waitFor(() => expect(shown()).toBe(`Read ${macro === '{{previouschatlog::1}}' ? 'open 2' : read}`))
}, 60_000)

it.each([
    ['a receive', 'before the next one'], ['a receive', 'during the next one'], ['a receive', 'after the next one'],
    ['a storage-only write', 'before the next one'], ['a storage-only write', 'during the next one'], ['a storage-only write', 'after the next one'],
    ['a native receive', 'after the next storage-only write'],
] as const)('stores the text of a message editor opened while %s is installed and saved %s', async (change, saved) => {
    const { runtime, store, row, storageOnlyWrite, receive, useNativeReceive, messages, storesMessages } = await mountMovingChat()
    if (change === 'a native receive') useNativeReceive()
    const editor = () => row()?.querySelector<HTMLTextAreaElement>('.message-edit-area') ?? null
    const editButton = () => row()?.querySelector<HTMLButtonElement>('.button-icon-edit') ?? null
    const move = (beforeCommit?: () => Promise<void>) =>
        change === 'a storage-only write' ? storageOnlyWrite(beforeCommit) : receive(interactionSiblingId, beforeCommit)

    // The editor looks its row up before the first change is installed and hears of it afterwards,
    // and the installation gives its lease back only after the editor is ready.
    const { overlay } = runtime.captureSelectedConversationAuthority()!
    const installed = deferred()
    const finish = deferred()
    const { acquireRevision, acquireCurrentRevision } = store
    let opening = false
    const holding = async (acquired: Promise<PersistentRevisionLease>) => {
        const forEditor = opening
        const before = overlay!.revision
        const lease = await acquired
        const { revision } = lease
        const newer = before < revision
        let reads = 0
        return Object.assign(Object.create(lease), {
            async readConversationWindow(query: Parameters<typeof lease.readConversationWindow>[0]) {
                const window = await lease.readConversationWindow(query)
                if (forEditor && ++reads === 2) await installed.promise
                return window
            },
            async release() {
                if (newer && overlay!.revision === revision) {
                    installed.resolve()
                    await finish.promise
                }
                return lease.release()
            },
        })
    }
    store.acquireRevision = (revision) => holding(acquireRevision(revision))
    store.acquireCurrentRevision = () => holding(acquireCurrentRevision())
    const preparations = vi.spyOn(runtime, 'captureWindowedMessageMutation')
    opening = true
    editButton()!.click()
    opening = false
    const moving = move()
    await preparations.mock.results[0].value.catch(() => null)
    finish.resolve()
    await moving
    Object.assign(store, { acquireRevision, acquireCurrentRevision })

    await vi.waitFor(() => expect(editor()).not.toBeNull())
    editor()!.value = 'typed text'
    editor()!.dispatchEvent(new Event('input', { bubbles: true }))
    const save = async () => {
        editButton()!.click()
        await vi.waitFor(() => expect(editor()).toBeNull())
    }
    if (saved === 'before the next one') await save()
    if (saved === 'after the next storage-only write') await storageOnlyWrite()
    else await move(saved === 'during the next one' ? save : undefined)
    if (saved.startsWith('after')) {
        await vi.waitFor(() => expect(editor()?.value).toBe('typed text'))
        await save()
    }

    await storesMessages(messages.map((message, index) => index === 5 ? 'typed text' : message.data))
    await vi.waitFor(() => expect(row()?.querySelector('.chattext')?.textContent?.trim()).toBe('typed text'))
}, 60_000)
