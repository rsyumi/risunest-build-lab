// @vitest-environment happy-dom
import { readFile } from 'node:fs/promises'
import { queryObjects } from 'node:v8'
import { afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import type { CompleteConversationLease } from 'src/ts/storage/activeWorkingSet.svelte'
import type { Message } from 'src/ts/storage/database.svelte'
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
            setModuleScope: (...args: Parameters<typeof actual.setModuleScope>) =>
                recordEdit('module-scope', actual.setModuleScope(...args)),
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

async function mountSurface(
    surface: 'desktop' | 'mobile' | 'bookmark',
    options?: Parameters<typeof bootChatInteractionApp>[0],
) {
    recordEditsOfNextBoot()
    app = await bootChatInteractionApp(options)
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

it('lets go of every message a complete operation read once the chat is paged out again', async () => {
    // As in the app, where a row reads a chat held whole without keeping it whole.
    vi.doMock('src/ts/parser/nativeDisplayRouting', () => ({ routesDisplayNatively: () => true }))
    const current = await mountSurface('desktop', { variables: { $probe: 'synthetic' } })
    await waitForLatest()
    // Collects garbage first, so what it counts is still referenced somewhere. The spies and the row probe keep a log.
    const heldObjects = () => {
        vi.clearAllMocks()
        Object.assign(current.chatMountProbe, { mounts: [], unmounts: [], streamingUpdates: [], displayUpdates: [], viewportBindings: [] })
        return queryObjects(Object, { format: 'count' })
    }
    const paged = heldObjects()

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
        expect(heldObjects() - paged).toBeGreaterThan(5000)

        lease.release()
        lease = undefined
        await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('windowed'))
        // Counting blocks the page for about a second, so leave it time in between to finish drawing the rows.
        await vi.waitFor(() => expect(heldObjects() - paged).toBeLessThan(2500), { timeout: 20_000, interval: 1000 })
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
    db.modules = [
        { id: 'synthetic-module-a', name: 'Synthetic module A', description: '' },
        { id: 'synthetic-module-b', name: 'Synthetic module B', description: '' },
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
async function mountMovingChat(withoutId?: number, probe?: string) {
    const messages = (prefix: string, length: number): Message[] => Array.from({ length }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', data: `${prefix} ${index}`, ...(index !== withoutId && { chatId: `${prefix}-${index}` }),
        ...(probe === 'requestInfo' && index % 2 && { generationInfo: { model: 'Synthetic', generationId: `generation-${index}` } }),
        ...(probe === 'thoughts' && index % 2 && { data: `<Thoughts>\n${index === 5 ? LONG_THOUGHT : 'short'}\n</Thoughts>\n${prefix} ${index}` }),
    }))
    const { runtime, raw } = await mountSurface(probe === 'characterTab' || probe === 'sidebar' ? 'desktop' : 'bookmark', {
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
    const { runtime, rowAt, storesMessages, messages } = await mountMovingChat()
    const { processMultiCommand } = await import('src/ts/process/command')
    const { ReloadGUIPointer } = await import('src/ts/stores.svelte')
    const plugin = await pluginAccess(runtime)
    const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
    const settled = (stored: readonly string[]) => vi.waitFor(() => {
        expect(rowAt(stored.length)).toBeUndefined()
        expect(stored.map((_, index) => rowAt(index)?.querySelector('.chattext')?.textContent?.trim())).toEqual(stored)
    }, { timeout: 5000 })
    const texts = messages.map((message) => message.data)
    await settled(texts)

    for (const [action, stored] of [
        ['draw', texts],
        ['greeting', texts],
        ['/send added', [...texts, 'added']],
        // Every row is drawn again while the chat is whole, and stays when it is paged out.
        ['/cut 1-11', [...texts.slice(1), 'added']],
        ['plugin', [...texts.slice(1), 'added', 'from the plugin']],
    ] as const) {
        const loadedWhole = async () => {
            const lease = await runtime.acquireCompleteConversation('synthetic-command')
            if (action === 'draw') {
                await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'))
                ReloadGUIPointer.update((pointer) => pointer + 1)
            } else if (action === 'greeting') {
                await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'))
                app!.selected().firstMessage = 'another greeting'
                await vi.waitFor(() => expect(rowAt(-1)?.querySelector('.chattext')?.textContent?.trim()).toBe('another greeting'), { timeout: 5000 })
            } else if (action === 'plugin') {
                const chat = (await plugin.getChatFromIndex(0, 0, context))!
                chat.message.push({ role: 'char', data: 'from the plugin', chatId: 'from-the-plugin' })
                await plugin.setChatToIndex(0, 0, chat, context)
            } else await processMultiCommand(action)
            await settled(stored)
            await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'))
            const whole = new WeakRef(app!.selected().chats[0].message)
            lease.release()
            return whole
        }
        const whole = await loadedWhole()
        await storesMessages([...stored])
        await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('windowed'), { timeout: 5000 })
        await settled(stored)
        await vi.waitFor(() => {
            vi.clearAllMocks()
            // Collects garbage first.
            queryObjects(Object, { format: 'count' })
            expect(whole.deref() === undefined, action).toBe(true)
        }, { timeout: 5000, interval: 200 })
    }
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
    // The fixture spies on this method already, and a second spy would replace the first.
    const acquire = store.acquireRevision
    let opening = false
    store.acquireRevision = async (revision) => {
        const forEditor = opening
        const newer = overlay!.revision < revision
        const lease = await acquire.call(store, revision)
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
    const preparations = vi.spyOn(runtime, 'captureWindowedMessageMutation')
    opening = true
    editButton()!.click()
    opening = false
    const moving = move()
    await preparations.mock.results[0].value.catch(() => null)
    finish.resolve()
    await moving
    store.acquireRevision = acquire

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

// ---- probes ----
async function rawOf<T extends object>(value: T): Promise<T> {
    const { createRequire } = await import('node:module')
    const { realpathSync } = await import('node:fs')
    const { dirname, join } = await import('node:path')
    const folder = realpathSync(dirname(createRequire(import.meta.url).resolve('svelte/package.json')))
    const path = join(folder, 'src/internal/client/constants.js')
    const { STATE_SYMBOL } = await import(/* @vite-ignore */ path)
    const raw = (value as Record<symbol, unknown>)[STATE_SYMBOL] as T
    expect(raw).toBeDefined()
    expect(raw).not.toBe(value)
    return raw
}

const LONG_THOUGHT = 'a thought '.repeat(20_000)
interface ProbeState { close?: () => Promise<void>; check?: () => void; surface?: 'desktop' | 'bookmark'; }
type Moving = Awaited<ReturnType<typeof mountMovingChat>>

const preludes: Record<string, (moving: Moving) => Promise<ProbeState>> = {
    none: async () => ({}),
    editor: async ({ rowAt }) => {
        rowAt(5)!.querySelector<HTMLElement>('.button-icon-edit')!.click()
        await vi.waitFor(() => expect(rowAt(5)!.querySelector('textarea.message-edit-area')).not.toBeNull())
        const area = target.querySelector<HTMLTextAreaElement>('textarea.message-edit-area')!
        area.value = 'a draft'
        area.dispatchEvent(new Event('input', { bubbles: true }))
        return {
            check: () => expect(target.querySelector<HTMLTextAreaElement>('textarea.message-edit-area')?.value).toBe('a draft'),
            close: async () => {
                target.querySelector('textarea.message-edit-area')!.closest('[data-chat-render-key]')!.querySelector<HTMLElement>('.button-icon-edit')!.click()
                await vi.waitFor(() => expect(target.querySelector('textarea.message-edit-area')).toBeNull(), { timeout: 5000 })
            },
        }
    },
    popupEditor: async ({ rowAt }) => {
        const { DBState } = await import('src/ts/stores.svelte')
        DBState.db.risunestChatEditPopup = true
        await app!.svelte.tick()
        rowAt(5)!.querySelector<HTMLElement>('.button-icon-edit')!.click()
        const { textEditorPopup } = await import('src/ts/gui/textEditorPopup.svelte')
        await vi.waitFor(() => expect(textEditorPopup.request).toBeTruthy())
        return {
            check: () => expect(textEditorPopup.request).toBeTruthy(),
            close: async () => {
                const { cancelTextEditorPopup } = await import('src/ts/gui/textEditorPopup.svelte')
                cancelTextEditorPopup(textEditorPopup.request!)
                await app!.svelte.tick()
                expect(textEditorPopup.request).toBeNull()
                await new Promise((resolve) => setTimeout(resolve, 300))
            },
        }
    },
    thoughts: async ({ rowAt }) => {
        const details = () => [...target.querySelectorAll<HTMLDetailsElement>('.default-chat-screen details')]
        await new Promise((resolve) => setTimeout(resolve, 1000))
        if (!details().length) console.log('PROBE html', rowAt(5)?.querySelector('.chattext')?.innerHTML.slice(0, 200))
        await vi.waitFor(() => expect(details().length).toBeGreaterThan(0), { timeout: 5000 })
        for (const one of details()) { one.open = true; one.dispatchEvent(new Event('toggle')) }
        await app!.svelte.tick()
        const opened = details().length
        return { check: () => { console.log('PROBE details', opened, details().filter((one) => one.open).length, details().length) } }
    },
    translated: async ({ rowAt }) => {
        for (const index of [2, 5, 9]) rowAt(index)!.querySelector<HTMLElement>('.button-icon-translate')!.click()
        await vi.waitFor(() => {
            expect(target.querySelectorAll('.default-chat-screen .button-icon-translate.text-blue-400').length).toBeGreaterThanOrEqual(3)
            expect(target.querySelector('.default-chat-screen .translating')).toBeNull()
        }, { timeout: 5000 })
        return { check: () => console.log('PROBE translated', target.querySelectorAll('.default-chat-screen .button-icon-translate.text-blue-400').length) }
    },
    requestInfo: async ({ rowAt }) => {
        const { DBState, alertStore } = await import('src/ts/stores.svelte')
        DBState.db.requestInfoInsideChat = true
        const { default: AlertComp } = await import('../Others/AlertComp.svelte')
        const host = document.createElement('div')
        document.body.append(host)
        const alertView = app!.svelte.mount(AlertComp, { target: host })
        await app!.svelte.tick()
        const button = [...rowAt(5)!.querySelectorAll('button')].find((one) => one.textContent?.includes('Synthetic') || one.className.includes('float-end'))!
        expect(button).toBeTruthy()
        button.click()
        await vi.waitFor(() => expect(get(alertStore).type).toBe('requestdata'))
        await app!.svelte.tick()
        for (const tab of [...host.querySelectorAll('button')].slice(0, 4)) { tab.click(); await app!.svelte.tick() }
        for (const tab of [...host.querySelectorAll('button')].slice(0, 2)) { tab.click(); await app!.svelte.tick() }
        return {
            check: () => expect(get(alertStore).type).toBe('requestdata'),
            close: async () => { alertStore.set({ type: 'none', msg: '' }); await app!.svelte.tick(); await app!.svelte.unmount(alertView); host.remove() },
        }
    },
    menu: async ({ rowAt }) => {
        const { popupStore } = await import('src/ts/stores.svelte')
        rowAt(5)!.querySelector<HTMLElement>('.button-icon-menu')!.click()
        await vi.waitFor(() => expect(popupStore.children).not.toBeNull())
        return { check: () => console.log('PROBE menu open', popupStore.children !== null) }
    },
    bookmarks: async () => {
        expect(await app!.characters.editSelectedChatList(interactionCharacterId, 'rename-chat', (owner) => { owner.chats[0].bookmarks = ['open-5', 'open-6']; return null })).toBe(true)
        const { bookmarkListOpen } = await import('src/ts/stores.svelte')
        bookmarkListOpen.set(true)
        const headers = () => [...target.querySelectorAll<HTMLElement>('[data-interaction-bookmarks] [role="button"]')]
        await vi.waitFor(() => expect(headers().length).toBe(2), { timeout: 5000 })
        headers()[0].click()
        await vi.waitFor(() => expect(target.querySelector('[data-interaction-bookmarks] .chattext')?.textContent?.trim()).toBe('open 5'), { timeout: 5000 })
        return {
            check: () => console.log('PROBE bookmark', target.querySelector('[data-interaction-bookmarks] .chattext')?.textContent?.trim(), headers().length),
            close: async () => { bookmarkListOpen.set(false); await app!.svelte.tick() },
        }
    },
    focus: async ({ rowAt }) => {
        const button = rowAt(5)!.querySelector<HTMLElement>('.button-icon-edit')!
        button.focus()
        button.dispatchEvent(new FocusEvent('focusin', { bubbles: true }))
        return {}
    },
    characterTab: async () => {
        const { language } = await import('src/lang')
        const menu = target.querySelector<HTMLElement>('[data-interaction-menu]')!
        app!.selected().image = 'synthetic.png'
        const button = (name: string) => [...menu.querySelectorAll('button')].find((node) => node.textContent?.trim() === name)
        button(language.character)!.click()
        await vi.waitFor(() => expect(menu.querySelector('input[placeholder="Character Name"]')).not.toBeNull(), { timeout: 5000 })
        const { CharConfigSubMenu } = await import('src/ts/stores.svelte')
        CharConfigSubMenu.set(1)
        const select = menu.querySelector<HTMLSelectElement>('select')
        console.log('PROBE options', [...menu.querySelectorAll('option')].map((one) => one.value).join(','))
        const option = menu.querySelector<HTMLOptionElement>('option[value="1"]')
        if (option) { const owner = option.closest('select')!; owner.value = '1'; owner.dispatchEvent(new Event('change', { bubbles: true })) }
        void select
        await app!.svelte.tick()
        await new Promise((resolve) => setTimeout(resolve, 300))
        return { check: () => console.log('PROBE portrait', menu.querySelectorAll('.h-24.w-24').length) }
    },
    sidebar: async () => {
        app!.selected().image = 'synthetic.png'
        await app!.svelte.tick()
        return {}
    },
}

it.each(['none', 'editor', 'popupEditor', 'thoughts', 'translated', 'bookmarks', 'characterTab', 'requestInfo'].flatMap((prelude) => (['/send added', '/cut 0-9', '/cut 3-8', '/cut 0-0', 'plugin'] as const).map((action) => [prelude, action] as const)))(
    'PROBEHOLD %s through %s', async (prelude, action) => {
        vi.doMock('src/ts/translator/translator', async (original) => ({
            ...await original<typeof import('src/ts/translator/translator')>(),
            translateHTML: async (html: string) => `${html}`,
        }))
        if (prelude !== 'thoughts') drawRowsNatively()
        if (prelude === 'popupEditor') vi.doMock('src/lib/Others/TextEditorMonaco.svelte', async () => ({ default: (await import('../Others/TextEditorMonacoStub.test.svelte')).default }))
        const moving = await mountMovingChat(undefined, prelude)
        const { runtime, rowAt, messages } = moving
        const { DBState, ReloadGUIPointer } = await import('src/ts/stores.svelte')
        Object.assign(DBState.db, { translator: 'ko', translatorType: 'llm' })
        const { processMultiCommand } = await import('src/ts/process/command')
        const plugin = await pluginAccess(runtime)
        const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
        await vi.waitFor(() => expect(rowAt(9)?.querySelector('.chattext')).toBeTruthy(), { timeout: 5000 })
        void messages
        const state = await preludes[prelude](moving)
        await app!.svelte.tick()

        const collect = () => { vi.clearAllMocks(); queryObjects(Object, { format: 'count' }) }
        const report = async (label: string, refs: Record<string, WeakRef<object>>) => {
            let held: string[] = []
            for (let round = 0; round < 15; round++) {
                await new Promise((resolve) => setTimeout(resolve, 200))
                collect()
                held = Object.keys(refs).filter((name) => refs[name].deref() !== undefined)
                if (!held.length) break
            }
            console.log(`PROBE RESULT ${prelude} | ${action} | ${label} | ${held.length ? 'HELD ' + held.join(',') : 'released'}`)
            return held
        }
        const run = async () => {
            const lease = await runtime.acquireCompleteConversation('synthetic-command')
            await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('complete'))
            const loaded = { loadedProxy: new WeakRef(app!.selected().chats[0].message), loadedRaw: new WeakRef(await rawOf(app!.selected().chats[0].message)) }
            if ((action as string) === 'draw') ReloadGUIPointer.update((pointer) => pointer + 1)
            else if (action === 'plugin') {
                const chat = (await plugin.getChatFromIndex(0, 0, context))!
                chat.message.push({ role: 'char', data: 'from the plugin', chatId: 'from-the-plugin' })
                await plugin.setChatToIndex(0, 0, chat, context)
            } else await processMultiCommand(action)
            await new Promise((resolve) => setTimeout(resolve, 400))
            expect(runtime.getSelectedConversationMode()).toBe('complete')
            const chat = app!.selected().chats[0]
            const raw = await rawOf(chat.message)
            const refs = { ...loaded, proxy: new WeakRef(chat.message), raw: new WeakRef(raw) }
            lease.release()
            return refs
        }
        const refs = await run()
        await runtime.flushPendingData('probe')
        if (prelude === 'editor' || prelude === 'popupEditor') {
            await new Promise((resolve) => setTimeout(resolve, 500))
            console.log(`PROBE editor ${prelude} | ${action} | mode with the editor open: ${runtime.getSelectedConversationMode()}`)
            await state.close!().catch((error) => console.log('PROBE editor was closed already', prelude, action, String(error).slice(0, 80)))
            state.close = undefined
            state.check = undefined
        }
        await vi.waitFor(() => expect(runtime.getSelectedConversationMode()).toBe('windowed'), { timeout: 5000 })
        await new Promise((resolve) => setTimeout(resolve, 500))
        state.check?.()
        const held = await report('while', refs)
        if (state.close) {
            await state.close()
            const after = await report('closed', refs)
            expect([held, after]).toEqual([[], []])
        } else expect(held).toEqual([])
    }, 60_000)

it.each((['windowed', 'complete'] as const).flatMap((mode) => (['top', 'top-bottom-top'] as const).flatMap((path) =>
    (['firstMessage', 'next arrow', 'creatorNotes'] as const).map((change) => [mode, path, change] as const))))('PROBEGREET app %s %s %s', async (mode, path, change) => {
    const current = await mountSurface('bookmark', { messageCount: 400 })
    await waitForLatest(399)
    const { mutateCharacterDetailFields } = await import('src/ts/storage/persistentDataRuntime.svelte')
    await mutateCharacterDetailFields(interactionCharacterId, 'seed-greetings', ({ character }) => {
        character.firstMessage = 'Original greeting'
        character.alternateGreetings = ['Alternate greeting']
    })
    if (mode === 'complete') {
        const lease = await current.runtime.acquireCompleteConversation('synthetic-view')
        releaseComplete = () => lease.release()
        await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('complete'), { timeout: 5000 })
        await waitForLatest(399)
    }
    const nav = (at: number) => target.querySelectorAll<HTMLButtonElement>('[data-chat-scroll-nav] button')[at]!.click()
    const start = () => target.querySelector('[data-chat-conversation-start-content]')
    const text = () => start()?.querySelector('[data-chat-probe]')?.getAttribute('data-message')
    const quiet = () => new Promise((resolve) => setTimeout(resolve, 400))
    nav(0)
    await vi.waitFor(() => expect(text()).toBe('Original greeting'), { timeout: 5000 })
    await quiet()
    if (path === 'top-bottom-top') {
        nav(3)
        await vi.waitFor(() => expect(start()).toBeNull(), { timeout: 5000 })
        await waitForLatest(399)
        await quiet()
        nav(0)
        await vi.waitFor(() => expect(text()).toBe('Original greeting'), { timeout: 5000 })
        await quiet()
    }
    if (change === 'firstMessage') current.selected().firstMessage = 'Edited greeting'
    else if (change === 'creatorNotes') current.selected().creatorNotes = 'A quote of the creator'
    else {
        const { selectedCharID } = current.stores
        void selectedCharID
        const chat = current.selected().chats[0]
        chat.fmIndex = 0
    }
    let shown = false
    for (let round = 0; round < 40 && !shown; round++) {
        await new Promise((resolve) => setTimeout(resolve, 50))
        shown = change === 'firstMessage' ? text() === 'Edited greeting' : change === 'creatorNotes' ? !!start()?.textContent?.includes('A quote of the creator') : text() === 'Alternate greeting'
    }
    console.log(`PROBE GREETING app ${mode} | ${path} | ${change} | ${shown ? 'updated' : 'STALE'} | ${text()}`)
    expect(shown).toBe(true)
}, 60_000)

it.each((['windowed', 'complete'] as const).flatMap((mode) => ([30, 60] as const).flatMap((count) => (['jump', 'wheel'] as const).flatMap((way) =>
    (['firstMessage', 'fmIndex', 'creatorNotes', 'arrow', 'committed firstMessage'] as const).map((change) => [mode, count, way, change] as const)))))('PROBEGREET2 app %s %s %s %s', async (mode, count, way, change) => {
    const current = await mountSurface('bookmark', { messageCount: count })
    await waitForLatest(count - 1)
    const { mutateCharacterDetailFields } = await import('src/ts/storage/persistentDataRuntime.svelte')
    await mutateCharacterDetailFields(interactionCharacterId, 'seed-greetings', ({ character }) => {
        character.firstMessage = 'Original greeting'
        character.alternateGreetings = ['Alternate greeting']
    })
    if (mode === 'complete') {
        const lease = await current.runtime.acquireCompleteConversation('synthetic-view')
        releaseComplete = () => lease.release()
        await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('complete'), { timeout: 5000 })
        await waitForLatest(count - 1)
    }
    const { language } = await import('src/lang')
    const start = () => target.querySelector('[data-chat-conversation-start-content]')
    const text = () => start()?.querySelector('[data-chat-probe]')?.getAttribute('data-message')
        ?? (start()?.textContent?.includes('Edited greeting') ? 'Edited greeting' : start()?.textContent?.includes('Alternate greeting') ? 'Alternate greeting'
            : start()?.textContent?.includes('Original greeting') ? 'Original greeting' : undefined)
    const quiet = (ms = 400) => new Promise((resolve) => setTimeout(resolve, ms))
    await quiet()
    const early = start() !== null
    if (!early && way === 'jump') target.querySelectorAll<HTMLButtonElement>('[data-chat-scroll-nav] button')[0]!.click()
    if (!early && way === 'wheel') {
        const box = target.querySelector('[data-chat-id]')!.closest<HTMLElement>('.chat-message-container')!.parentElement!.parentElement!
        for (let step = 1; step <= 15 && !start(); step++) {
            box.dispatchEvent(new Event('wheel', { bubbles: true }))
            box.scrollTop = -100 * step
            box.dispatchEvent(new Event('scroll'))
            await quiet(100)
        }
    }
    await vi.waitFor(() => expect(text()).toBe('Original greeting'), { timeout: 5000 })
    await quiet()
    const began = performance.now()
    if (change === 'firstMessage') current.selected().firstMessage = 'Edited greeting'
    else if (change === 'creatorNotes') current.selected().creatorNotes = 'A quote of the creator'
    else if (change === 'fmIndex') current.selected().chats[0].fmIndex = 0
    else if (change === 'arrow') [...start()!.querySelectorAll('button')].find(button => button.title === language.nextResponseCandidate)!.click()
    else await mutateCharacterDetailFields(interactionCharacterId, 'edit-greeting', ({ character }) => { character.firstMessage = 'Edited greeting' })
    const updated = () => change === 'creatorNotes' ? !!start()?.textContent?.includes('A quote of the creator')
        : text() === (change === 'fmIndex' || change === 'arrow' ? 'Alternate greeting' : 'Edited greeting')
    while (performance.now() - began < 6000 && !updated()) await quiet(10)
    const shown = updated()
    console.log(`PROBE GREETING app ${mode} | ${count} | ${early ? 'drawn at once' : way} | ${change} | ${shown ? 'updated' : 'STALE'} after ${Math.round(performance.now() - began)} ms`)
    expect(shown).toBe(true)
}, 60_000)

it.each((['windowed', 'complete'] as const).flatMap((mode) => ([12, 40, 100] as const).flatMap((count) => (['jump', 'wheel'] as const).flatMap((way) =>
    (['firstMessage', 'creatorNotes', 'arrow', 'committed firstMessage', 'plugin'] as const).map((change) => [mode, count, way, change] as const)))))('PROBEGREET3 app %s %s %s %s', async (mode, count, way, change) => {
    vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockImplementation(function (this: HTMLElement) { return this.querySelector('[data-chat-render-key], .chat-viewport-gap') ? 500 : 0 })
    const current = await mountSurface('bookmark', { messageCount: count, realChat: true })
    const waitForLatest = (index: number) => vi.waitFor(() => expect(target.querySelector(`[data-chat-id="interaction-${index}"]`)).not.toBeNull(), { timeout: 5000 })
    await waitForLatest(count - 1)
    const { mutateCharacterDetailFields } = await import('src/ts/storage/persistentDataRuntime.svelte')
    await mutateCharacterDetailFields(interactionCharacterId, 'seed-greetings', ({ character }) => {
        character.firstMessage = 'Original greeting'
        character.alternateGreetings = ['Alternate greeting']
    })
    if (mode === 'complete') {
        const lease = await current.runtime.acquireCompleteConversation('synthetic-view')
        releaseComplete = () => lease.release()
        await vi.waitFor(() => expect(current.runtime.getSelectedConversationMode()).toBe('complete'), { timeout: 5000 })
        await waitForLatest(count - 1)
    }
    const { language } = await import('src/lang')
    const start = () => target.querySelector('[data-chat-conversation-start-content]')
    const text = () => start()?.querySelector('[data-chat-probe]')?.getAttribute('data-message')
        ?? (start()?.textContent?.includes('Edited greeting') ? 'Edited greeting' : start()?.textContent?.includes('Alternate greeting') ? 'Alternate greeting'
            : start()?.textContent?.includes('Original greeting') ? 'Original greeting' : undefined)
    const quiet = (ms = 400) => new Promise((resolve) => setTimeout(resolve, ms))
    await quiet()
    const early = start() !== null
    const drawnRows = target.querySelectorAll('.default-chat-screen [data-chat-index]').length
    if (!early && way === 'jump') target.querySelectorAll<HTMLButtonElement>('[data-chat-scroll-nav] button')[0]!.click()
    if (!early && way === 'wheel') {
        const box = target.querySelector('[data-chat-id]')!.closest<HTMLElement>('.chat-message-container')!.parentElement!.parentElement!
        for (let step = 1; step <= 130 && !start(); step++) {
            box.dispatchEvent(new Event('wheel', { bubbles: true }))
            box.scrollTop = -100 * step
            box.dispatchEvent(new Event('scroll'))
            await quiet(30)
        }
    }
    await vi.waitFor(() => expect(text()).toBe('Original greeting'), { timeout: 5000 })
    await quiet()
    const began = performance.now()
    if (change === 'firstMessage') current.selected().firstMessage = 'Edited greeting'
    else if (change === 'creatorNotes') current.selected().creatorNotes = 'A quote of the creator'
    else if ((change as string) === 'fmIndex') current.selected().chats[0].fmIndex = 0
    else if (change === 'arrow') {
        const arrow = [...start()!.querySelectorAll('button')].find(button => button.title === language.nextResponseCandidate)
            ?? [...start()!.querySelectorAll('button')].at(-1)
        console.log('PROBE arrow', [...start()!.querySelectorAll('button')].map(button => button.title || button.className).join(','))
        arrow!.click()
    } else if (change === 'plugin') {
        const plugin = await pluginAccess(current.runtime as never)
        const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
        const owner = await (plugin as any).getCharacterFromIndex(0, context)
        owner.firstMessage = 'Edited greeting'
        await (plugin as any).setCharacterToIndex(0, owner, context)
    }
    else await mutateCharacterDetailFields(interactionCharacterId, 'edit-greeting', ({ character }) => { character.firstMessage = 'Edited greeting' })
    const updated = () => change === 'creatorNotes' ? !!start()?.textContent?.includes('A quote of the creator')
        : text() === ((change as string) === 'fmIndex' || change === 'arrow' ? 'Alternate greeting' : 'Edited greeting')
    while (performance.now() - began < 8000 && !updated()) await quiet(10)
    const shown = updated()
    console.log(`PROBE GREETING app ${mode} | ${count} | ${early ? 'drawn at once' : way} | ${drawnRows} rows first | ${change} | ${shown ? 'updated' : 'STALE'} after ${Math.round(performance.now() - began)} ms`)
    expect(shown).toBe(true)
}, 60_000)

it('PROBEBOOK expands a bookmark of a windowed chat', async () => {
    const errors: string[] = []
    const seen = (event: ErrorEvent) => { errors.push(String(event.error ?? event.message).split('\n')[0]); event.preventDefault() }
    window.addEventListener('error', seen)
    const caught = (error: unknown) => { errors.push(String(error).split('\n')[0]) }
    process.on('uncaughtException', caught)
    try {
        const current = await mountSurface('bookmark', { realChat: true })
        await vi.waitFor(() => expect(target.querySelector('[data-chat-id="interaction-4999"]')).not.toBeNull(), { timeout: 5000 })
        current.stores.bookmarkListOpen.set(true)
        const header = () => target.querySelector<HTMLElement>('[data-interaction-bookmarks] [role="button"]')
        await vi.waitFor(() => expect(header()).not.toBeNull(), { timeout: 5000 })
        header()!.click()
        const shown = () => target.querySelector('[data-interaction-bookmarks] .chattext')?.textContent?.trim()
        for (let round = 0; round < 60 && !shown(); round++) await new Promise((resolve) => setTimeout(resolve, 50))
        console.log(`PROBE BOOKMARK mode ${current.runtime.getSelectedConversationMode()} | text ${shown()} | errors ${[...new Set(errors)].join(' ; ')}`)
    } finally {
        window.removeEventListener('error', seen)
        process.off('uncaughtException', caught)
    }
}, 60_000)
