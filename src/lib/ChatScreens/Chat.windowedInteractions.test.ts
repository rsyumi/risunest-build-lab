// @vitest-environment happy-dom
import { afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import {
    bootChatInteractionApp, interactionCharacterId, interactionConversationId, interactionSiblingId,
} from './chatInteractionApp.testSupport'
import type { Message } from 'src/ts/storage/database.svelte'

let app: Awaited<ReturnType<typeof bootChatInteractionApp>> | undefined
let mounted: Record<string, any> | undefined
let target: HTMLDivElement
let disposeToggleObserver: (() => void) | undefined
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
    disposeToggleObserver?.()
    disposeToggleObserver = undefined
    if (bindingLifecycle && app) await app.svelte.unmount(bindingLifecycle)
    bindingLifecycle = undefined
    releaseComplete?.()
    releaseComplete = undefined
    if (mounted && app) await app.svelte.unmount(mounted)
    mounted = undefined
    app?.restore()
    app = undefined
    vi.restoreAllMocks()
    vi.useRealTimers()
    vi.unstubAllGlobals()
    vi.doUnmock('src/ts/translator/translator')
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
async function waitForLatest() {
    await vi.waitFor(() => {
        expect(chatRow(4999)).not.toBeNull()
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
function changeInput(input: HTMLInputElement, value: string) {
    input.value = value
    input.dispatchEvent(new Event('input', { bubbles: true }))
    input.dispatchEvent(new Event('change', { bubbles: true }))
}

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

it('shows a bookmarked message of a chat that is not loaded whole, and stores its edit', async () => {
    const current = await mountSurface('bookmark', { realChat: true, root: { risunestChatEditPopup: false } })
    await vi.waitFor(() => expect(target.querySelector('[data-chat-id="interaction-4999"]')).not.toBeNull(), { timeout: 5000 })
    current.stores.bookmarkListOpen.set(true)
    const find = <T extends HTMLElement>(selector: string) => target.querySelector<T>(`[data-interaction-bookmarks] ${selector}`)
    await vi.waitFor(() => expect(find('[role="button"]')).not.toBeNull())
    find('[role="button"]')!.click()
    await vi.waitFor(() => expect(find('.chattext')?.textContent?.trim()).toBe('Synthetic interaction row 123'), { timeout: 5000 })
    expect(current.runtime.getSelectedConversationMode()).toBe('windowed')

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

    const { observePersistentSaveChanges } = await import('src/ts/storage/persistentSaveObserver.svelte')
    disposeToggleObserver = observePersistentSaveChanges({
        readDatabase: () => current.database.getDatabase(),
        readSelectedCharacter: current.selected,
        markDirty: bytes => current.runtime.markPersistentDataDirty(bytes),
    })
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
    disposeToggleObserver()
    disposeToggleObserver = undefined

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
async function mountMovingChat(withoutId?: number, extra: Record<string, any> = {}) {
    const messages = (prefix: string, length: number): Message[] => Array.from({ length }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', data: `${prefix} ${index}`, ...(index !== withoutId && { chatId: `${prefix}-${index}` }),
    }))
    const { runtime, raw } = await mountSurface('bookmark', {
        realChat: true, messages: messages('open', 10), sibling: messages('other', 2), ...extra,
        root: { risunestChatEditPopup: false, askRemoval: false, ...extra.root },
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
    return {
        runtime, store, row, rowAt, messages: messages('open', 10),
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
        async receiveRanges(ranges: [number, number, Message[]][]) {
            const key = JSON.stringify(['messages', interactionCharacterId, interactionConversationId])
            store.lwwStageReceive = store.lwwFinishReceive = async () => undefined
            store.lwwApplyReceive = async () => {
                const { revision } = await raw.readRoot()
                return { ...await raw.commit({ expectedRevision: revision, conversations: ranges.map(([start, deleteCount, messages]) => ({
                    type: 'replace-range', characterId: interactionCharacterId, conversationId: interactionConversationId, start, deleteCount, messages })) }),
                    affectedKeys: [key], heldKeys: [], deferredKeys: [] }
            }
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

it('draws a row of a whole chat again when a command gives its place to another message, and only then', async () => {
    const translations: string[] = []
    vi.doMock('src/ts/translator/translator', async (original) => ({
        ...await original<typeof import('src/ts/translator/translator')>(),
        translateHTML: async (html: string) => {
            translations.push(html.replace(/<[^>]*>/g, '').trim())
            return html
        },
    }))
    const { runtime, rowAt, storesMessages, messages } = await mountMovingChat()
    const { processMultiCommand } = await import('src/ts/process/command')
    const { DBState } = await import('src/ts/stores.svelte')
    const { getActiveConversationSession } = await import('src/ts/storage/persistentDataRuntime.svelte')
    const texts = messages.map((message) => message.data)
    const buttons = (stored: readonly string[]) => stored.map((_, index) => rowAt(index)?.querySelector('.button-icon-edit'))
    const settled = async (stored: readonly string[]) => {
        await vi.waitFor(() => expect(stored.map((_, index) => rowAt(index)?.querySelector('.chattext')?.textContent?.trim())).toEqual(stored), { timeout: 5000 })
        expect(rowAt(stored.length)).toBeUndefined()
        return buttons(stored)
    }
    Object.assign(DBState.db, { translator: 'ko', translatorType: 'llm' })
    const windowed = await settled(texts)
    const lease = await runtime.acquireCompleteConversation('synthetic-command')
    releaseComplete = () => lease.release()
    // The rows are drawn once more when the whole chat arrives.
    await vi.waitFor(() => expect(buttons(texts).filter((button) => !button || windowed.includes(button))).toEqual([]), { timeout: 5000 })
    const before = await settled(texts)
    // Places that still hold a message after the command.
    for (const index of [0, 6, 7]) rowAt(index)!.querySelector<HTMLElement>('.button-icon-translate')!.click()
    await vi.waitFor(() => {
        expect(new Set(translations)).toEqual(new Set(['open 0', 'open 6', 'open 7']))
        expect(target.querySelector('.default-chat-screen .translating')).toBeNull()
    }, { timeout: 5000 })

    // The same messages, written again under other IDs.
    getActiveConversationSession()!.transaction((transaction) => transaction.replaceTail(transaction.positionAt(0),
        messages.map((message, index) => ({ ...message, chatId: `again-${index}` }))))
    await vi.waitFor(() => expect(target.querySelectorAll('.default-chat-screen [data-chat-id^="again-"]')).toHaveLength(10), { timeout: 5000 })
    expect((await settled(texts)).map((button) => before.indexOf(button))).toEqual(texts.map((_, index) => index))

    // The command keeps the last eight messages, and each takes the place of one with the same role.
    await processMultiCommand('/del 8')
    await storesMessages(texts.slice(2))
    const after = await settled(texts.slice(2))

    expect(after.map((button) => before.indexOf(button))).toEqual(after.map(() => -1))
    expect(target.querySelector('.default-chat-screen .button-icon-translate.text-blue-400')).toBeNull()
    // A message that nobody translated would be a paid request.
    expect(new Set(translations)).toEqual(new Set(['open 0', 'open 6', 'open 7']))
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
] as const)('stores the text of a message editor opened while %s is installed and saved %s', async (change, saved) => {
    const { runtime, store, row, storageOnlyWrite, receive, messages, storesMessages } = await mountMovingChat()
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
    await move(saved === 'during the next one' ? save : undefined)
    if (saved === 'after the next one') {
        await vi.waitFor(() => expect(editor()?.value).toBe('typed text'))
        await save()
    }

    await storesMessages(messages.map((message, index) => index === 5 ? 'typed text' : message.data))
    await vi.waitFor(() => expect(row()?.querySelector('.chattext')?.textContent?.trim()).toBe('typed text'))
}, 60_000)

// ---- probes ----
const said: string[] = []
process.on('unhandledRejection', (error) => { said.push(`REJECTED ${String((error as Error)?.message ?? error).slice(0, 90)}`) })
async function bookmarks(options: Record<string, any> = {}, parentRoot: Record<string, any> = {}) {
    said.length = 0
    const app5 = await mountMovingChat(undefined, { bookmarks: ['open-2', 'open-5', 'open-7'], ...options, root: { enableBookmark: true, ...parentRoot } })
    const { language } = await import('src/lang')
    app!.stores.alertStore.subscribe((value: any) => {
        if (value?.type && value.type !== 'none') said.push(`${value.type}:${value.msg === language.chatMessageActionFailed ? 'REFUSED' : String(value.msg).slice(0, 80)}`)
    })
    window.addEventListener('error', (event) => { said.push(`ERROR ${event.message?.slice(0, 90)}`) })
    app!.stores.bookmarkListOpen.set(true)
    const list = () => target.querySelector<HTMLElement>('[data-interaction-bookmarks]')
    const heads = () => [...list()?.querySelectorAll<HTMLElement>('[role="button"]') ?? []]
    const body = (id: string) => list()?.querySelector<HTMLElement>(`.risu-chat[data-chat-id="${id}"]`) ?? null
    const text = (id: string) => body(id)?.querySelector('.chattext')?.textContent?.trim() ?? null
    const mode = () => app!.runtime.getSelectedConversationMode()
    await vi.waitFor(() => expect(heads().length).toBeGreaterThan(0), { timeout: 5000 })
    const wait = (ms: number) => new Promise(resolve => setTimeout(resolve, ms))
    const until = async (done: () => unknown, ms = 4000) => {
        for (const end = Date.now() + ms; Date.now() < end; await wait(20)) { try { if (await done()) return true } catch {} }
        return false
    }
    const expand = async (index: number, id: string) => { heads()[index]?.click(); return until(() => text(id)) }
    const read = async (conversationId = interactionConversationId) => {
        await app!.runtime.flushPendingData('probe')
        const { value } = (await app!.raw.readConversation(interactionCharacterId, conversationId))!
        return value.message
    }
    const texts = async (conversationId?: string) => (await read(conversationId)).map((message) => message.data).join(' | ')
    const type = async (id: string, value: string) => {
        body(id)?.querySelector<HTMLElement>('.button-icon-edit')?.click()
        if (!await until(() => body(id)?.querySelector('.message-edit-area'))) return false
        const editor = body(id)!.querySelector<HTMLTextAreaElement>('.message-edit-area')!
        editor.value = value
        editor.dispatchEvent(new Event('input', { bubbles: true }))
        await wait(10)
        return true
    }
    const save = async (id: string) => {
        body(id)?.querySelector<HTMLElement>('.button-icon-edit')?.click()
        const closed = await until(() => body(id) && !body(id)!.querySelector('.message-edit-area'), 1500)
        return closed ? 'closed' : 'still open'
    }
    const windowed = () => until(() => mode() === 'windowed', 6000)
    const print = (name: string, facts: Record<string, unknown>) => {
        console.log(`PROBE5 ${name} :: ${Object.entries(facts).map(([key, value]) => `${key}=${value}`).join(' ; ')} ; said=${[...new Set(said)].join(',') || '-'}`)
        said.length = 0
    }
    return { ...app5, list, heads, body, text, mode, wait, until, expand, read, texts, type, save, windowed, print }
}
const id2 = 'open-2', id5 = 'open-5', id7 = 'open-7'

it('PROBE5 edit twice', async () => {
    const p = await bookmarks()
    p.print('expand', { shown: await p.expand(1, id5), mode: p.mode() })
    await p.type(id5, 'first edit')
    p.print('first', { save: await p.save(id5), shown: p.text(id5), mode: p.mode() })
    p.print('first stored', { texts: await p.texts(), back: await p.windowed(), shown: p.text(id5) })
    await p.wait(300)
    await p.type(id5, 'second edit')
    p.print('second after page-out', { save: await p.save(id5), texts: await p.texts(), shown: p.text(id5), back: await p.windowed() })
}, 60_000)

it('PROBE5 edit another before page-out', async () => {
    const p = await bookmarks()
    await p.expand(1, id5); await p.expand(2, id7)
    await p.type(id5, 'first edit')
    const saved = await p.save(id5)
    const modeAtOpen = p.mode()
    const opened = await p.type(id7, 'other edit')
    await p.texts()
    const back = await p.windowed()
    await p.wait(300)
    p.print('other editor over a page-out', { saved, modeAtOpen, opened, back, editorKept: !!p.body(id7)?.querySelector('.message-edit-area') })
    p.print('other saved', { save: await p.save(id7), texts: await p.texts(), again: await p.save(id7), draft: p.body(id7)?.querySelector<HTMLTextAreaElement>('.message-edit-area')?.value })
}, 60_000)

it('PROBE5 editor opened windowed, chat whole at the save', async () => {
    const p = await bookmarks()
    await p.expand(1, id5)
    await p.type(id5, 'edited')
    const lease = await p.runtime.acquireCompleteConversation('probe')
    await p.wait(300)
    const kept = !!p.body(id5)?.querySelector('.message-edit-area')
    p.print('save while whole', { kept, save: await p.save(id5), texts: await p.texts() })
    lease.release()
    p.print('released', { back: await p.windowed() })
}, 60_000)

it.each(['windowed', 'whole'] as const)('PROBE5 remove %s', async (how) => {
    const p = await bookmarks()
    const lease = how === 'whole' ? await p.runtime.acquireCompleteConversation('probe') : null
    await p.wait(200)
    await p.expand(1, id5); await p.expand(2, id7)
    p.body(id5)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.until(async () => !(await p.texts()).includes('open 5'), 3000)
    await p.wait(300)
    p.print(`remove ${how}`, { texts: await p.texts(), heads: p.heads().map(head => head.textContent?.trim()).join('/'), shown5: p.text(id5), shown7: p.text(id7), mode: p.mode() })
    p.body(id5)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.wait(500)
    p.print(`remove again ${how}`, { texts: await p.texts() })
    p.body(id7)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.until(async () => !(await p.texts()).includes('open 7'), 3000)
    lease?.release()
    p.print(`remove next ${how}`, { texts: await p.texts(), back: await p.windowed() })
}, 60_000)

const twins = () => Array.from({ length: 10 }, (_, index) => ({
    role: index % 2 ? 'char' : 'user', data: `open ${index}`, chatId: index === 8 ? 'open-2' : `open-${index}`,
})) as Message[]
it.each(['windowed', 'whole'] as const)('PROBE5 same id twice %s', async (how) => {
    const p = await bookmarks({ messages: twins(), bookmarks: [id2] })
    const lease = how === 'whole' ? await p.runtime.acquireCompleteConversation('probe') : null
    await p.wait(200)
    await p.expand(0, id2)
    const shown = p.text(id2)
    await p.type(id2, 'edited twin')
    p.print(`twin edit ${how}`, { shown, save: await p.save(id2), texts: await p.texts(), shownAfter: p.text(id2) })
    if (!lease) await p.windowed()
    await p.wait(300)
    p.body(id2)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.wait(1200)
    p.print(`twin remove ${how}`, { texts: await p.texts(), shownAfter: p.text(id2), mode: p.mode() })
    const now = p.text(id2)
    p.body(id2)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.wait(1200)
    lease?.release()
    p.print(`twin remove again ${how}`, { shownWhenPressed: now, texts: await p.texts() })
}, 60_000)

it.each(['text', 'removed', 'moved', 'received above'] as const)('PROBE5 changed elsewhere: %s', async (change) => {
    for (const action of ['edit', 'open editor', 'remove'] as const) {
        const p = await bookmarks()
        await p.expand(1, id5)
        const { createProductionPluginDatabaseAccess } = await import('src/ts/plugins/pluginDatabaseAccess')
        const { getDatabase } = await import('src/ts/storage/database.svelte')
        const runtime = p.runtime as any
        const plugin = createProductionPluginDatabaseAccess({
            owner: 'synthetic-plugin', getLiveRuntime: () => runtime, getPersistentRevision: () => runtime.revision,
            commitPersistentUnitIntent: runtime.commitPersistentUnitIntent, flushPendingData: runtime.flushPendingDataLocally,
            assertPersistentMutationAllowed: runtime.assertPersistentMutationAllowed, getStorageAuthorityEpoch: runtime.getStorageAuthorityEpoch,
            getCompatibilityDatabase: getDatabase, getSelectedCharacterId: () => interactionCharacterId,
            captureSelectedConversationTarget: runtime.captureSelectedConversationTarget,
            acquireCompleteConversation: runtime.acquireCompleteConversation,
            refreshSelectedConversationAfterReplacement: runtime.refreshSelectedConversationAfterReplacement,
            invalidateActiveConversationSession: runtime.invalidateActiveConversationSession,
            reportIdentityReplacementRejected: vi.fn(), getNavigationGeneration: runtime.getNavigationGeneration,
            readPluginStorageSnapshot: async () => ({}), snapshot: (value: any) => JSON.parse(JSON.stringify(value)),
        } as any)
        const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
        if (action === 'open editor') await p.type(id5, 'edited here')
        if (change === 'received above') await p.receive(interactionConversationId)
        else {
            const chat = (await plugin.getChatFromIndex(0, 0, context as any))! as any
            if (change === 'text') chat.message[5].data = 'plugin text'
            if (change === 'removed') chat.message.splice(5, 1)
            if (change === 'moved') chat.message.unshift(...chat.message.splice(5, 1))
            await plugin.setChatToIndex(0, 0, chat, context as any)
        }
        await p.wait(500)
        const mode = p.mode(), shown = p.text(id5), kept = !!p.body(id5)?.querySelector('.message-edit-area')
        let save = '-'
        if (action === 'edit') { await p.type(id5, 'edited here'); save = await p.save(id5) }
        else if (action === 'open editor') save = await p.save(id5)
        else p.body(id5)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
        await p.wait(800)
        p.print(`${change} / ${action}`, { mode, shown, kept, save, texts: await p.texts(), back: await p.windowed() })
        await app!.svelte.unmount(mounted!); mounted = undefined; app!.restore(); app = undefined; target.replaceChildren()
    }
}, 120_000)

it.each(['same id and text', 'other text'] as const)('PROBE5 popup editor over a switch to another chat: %s', async (copy) => {
    const p = await bookmarks({ sibling: Array.from({ length: 10 }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', data: copy === 'other text' && index === 5 ? 'sibling text' : `open ${index}`, chatId: `open-${index}`,
    })) }, { risunestChatEditPopup: true })
    await p.expand(1, id5)
    const { textEditorPopup } = await import('src/ts/gui/textEditorPopup.svelte')
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-edit')!.click()
    await p.until(() => textEditorPopup.request)
    const request = textEditorPopup.request!
    const { changeChatTo } = await import('src/ts/globalApi.svelte')
    const changed = await changeChatTo(interactionSiblingId)
    await p.wait(500)
    const open = textEditorPopup.request === request, listed = p.heads().length
    const saved = await request.save('written in the popup')
    await p.wait(500)
    p.print(`switch / ${copy}`, { changed, open, listed, saved, first: await p.texts(), sibling: await p.texts(interactionSiblingId) })
}, 60_000)

it('PROBE5 cancel, closed list, failed load', async () => {
    const p = await bookmarks({}, { askRemoval: true })
    await p.expand(1, id5)
    const remove = () => p.body(id5)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    remove()
    await p.until(() => get(app!.stores.alertStore as any) && (get(app!.stores.alertStore) as any).type === 'ask')
    const during = p.mode()
    app!.stores.alertStore.set({ type: 'none', msg: 'no' })
    p.print('cancelled remove', { during, texts: await p.texts(), back: await p.windowed(), shown: p.text(id5) })
    remove()
    app!.stores.bookmarkListOpen.set(false)
    await p.until(() => (get(app!.stores.alertStore) as any).type === 'ask', 1500)
    const asked = (get(app!.stores.alertStore) as any).type
    app!.stores.alertStore.set({ type: 'none', msg: 'no' })
    p.print('closed list while it loads', { asked, texts: await p.texts(), back: await p.windowed() })
    app!.stores.bookmarkListOpen.set(true)
    await p.until(() => p.heads().length)
    await p.expand(1, id5)
    const acquire = vi.spyOn(p.runtime.store, 'acquireRevision').mockRejectedValue(new Error('synthetic load failure'))
    await p.type(id5, 'kept draft')
    const save = await p.save(id5)
    const calls = acquire.mock.calls.length
    p.print('failed load', { calls, save, draft: p.body(id5)?.querySelector<HTMLTextAreaElement>('.message-edit-area')?.value, mode: p.mode() })
    acquire.mockRestore()
    p.print('after the failure', { save: await p.save(id5), texts: await p.texts(), back: await p.windowed() })
}, 60_000)

it('PROBE5 second bookmark opened while the first loads', async () => {
    const p = await bookmarks()
    await p.expand(1, id5)
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-remove')!.click()
    p.heads()[2].click()
    await p.wait(1500)
    const other = p.heads().find(head => head.textContent?.includes('open 7'))?.parentElement
    p.print('second while first loads', { shown: p.text(id7), alert: other?.querySelector('[role="alert"]')?.textContent?.trim(), texts: await p.texts(), back: await p.windowed(), later: p.text(id7) })
    p.heads()[0].click()
    p.body(id7)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.wait(1500)
    p.print('first opened while another loads', { shown: p.text(id2), alert: p.list()?.querySelector('[role="alert"]')?.textContent?.trim(), texts: await p.texts(), back: await p.windowed(), later: p.text(id2) })
}, 60_000)

it('PROBE5 buttons', async () => {
    vi.doMock('src/ts/translator/translator', async (original) => ({
        ...await original<typeof import('src/ts/translator/translator')>(),
        translateHTML: async (html: string) => html.replace('open', 'translated'),
    }))
    const messages = Array.from({ length: 10 }, (_, index) => ({ role: index % 2 ? 'char' : 'user', data: `open ${index}`, chatId: `open-${index}`,
        ...(index % 2 && { generationInfo: { model: 'gpt4o', generationId: `generation-${index}` } }) })) as Message[]
    const p = await bookmarks({ messages }, { useChatCopy: true, translator: 'en', requestInfoInsideChat: true })
    const copied: string[] = []
    Object.defineProperty(window.navigator, 'clipboard', { configurable: true, value: { writeText: async (value: string) => { copied.push(value) } } })
    const { additionalMessageButtons } = await import('src/ts/plugins/messageButtons.svelte')
    const pressed: unknown[] = []
    additionalMessageButtons.push({ id: 'probe', name: 'Probe', icon: '', iconType: 'none', callback: (value: unknown) => { pressed.push(value) } } as any)
    const { default: PopupList } = await import('../UI/PopupList.svelte')
    const popup = app!.svelte.mount(PopupList, { target })
    await p.expand(1, id5)
    const names = () => [...p.body(id5)?.querySelectorAll('button') ?? []].map(button => [...button.classList].find(name => name.startsWith('button-icon')) ?? button.textContent?.trim()).join(',')
    p.print('buttons', { names: names(), mode: p.mode() })
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-copy')!.click(); await p.wait(100)
    p.print('copy', { copied: copied.join('/'), mode: p.mode() })
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-translate')!.click(); await p.wait(400)
    p.print('translate', { shown: p.text(id5), mode: p.mode() })
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-translate')!.click(); await p.wait(300)
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-plugin')!.click(); await p.wait(300)
    p.print('plugin button', { pressed: JSON.stringify(pressed), mode: p.mode() })
    const info = [...p.body(id5)!.querySelectorAll('button')].find(button => !button.className.includes('button-icon-') && button.textContent?.trim())
    info?.click(); await p.wait(200)
    p.print('request info', { label: info?.textContent?.trim(), alert: (get(app!.stores.alertStore) as any).type, mode: p.mode() })
    app!.stores.alertStore.set({ type: 'none', msg: '' })
    const minor = async (name: string) => {
        p.body(id5)!.querySelector<HTMLElement>('.button-icon-menu')!.click()
        const found = await p.until(() => document.querySelector(`.button-icon-${name}`), 1500)
        const all = [...document.querySelectorAll<HTMLElement>(`.button-icon-${name}`)]
        all.at(-1)?.click()
        await p.wait(1000)
        return found
    }
    const disabled = async () => (await p.read()).map((message, index) => message.disabled ? `${index}:${message.disabled}` : '').filter(Boolean).join(',')
    p.print('disable', { found: await minor('disable'), disabled: await disabled(), back: await p.windowed(), shown: p.text(id5) })
    p.print('disable above', { found: await minor('disable-above'), disabled: await disabled(), back: await p.windowed() })
    p.print('bookmark off', { found: await minor('bookmark'), bookmarks: JSON.stringify(app!.selected().chats[0].bookmarks), heads: p.heads().length, back: await p.windowed() })
    const chats = app!.selected().chats.length
    await p.expand(0, id2)
    p.body(id2)!.querySelector<HTMLElement>('.button-icon-menu')!.click()
    await p.until(() => document.querySelector('.button-icon-branch'), 1500)
    ;[...document.querySelectorAll<HTMLElement>('.button-icon-branch')].at(-1)?.click()
    await p.until(() => app!.selected().chats.length > chats)
    await p.wait(1000)
    p.print('branch', { before: chats, after: app!.selected().chats.length, page: app!.selected().chats[app!.selected().chatPage].name, heads: p.heads().length, mode: p.mode() })
    await app!.svelte.unmount(popup)
}, 90_000)

it.each(['windowed', 'whole'] as const)('PROBE5 edit to a text that reads the history, %s', async (how) => {
    const p = await bookmarks()
    const lease = how === 'whole' ? await p.runtime.acquireCompleteConversation('probe') : null
    await p.wait(200)
    await p.expand(1, id5)
    await p.type(id5, 'then {{previouschatlog::3}} and {{lastmessage}}')
    p.print(`history text ${how}`, { save: await p.save(id5), texts: await p.texts(), shown: p.text(id5) })
    await p.wait(800)
    lease?.release()
    p.print(`history text later ${how}`, { shown: p.text(id5), back: await p.windowed(), later: p.text(id5) })
}, 60_000)

// ---- second set ----
async function pins() {
    const { getActiveConversationSession } = await import('src/ts/storage/persistentDataRuntime.svelte')
    const session = getActiveConversationSession()
    return session ? `[${session.activePinReasons.join('+')}] v${session.version}/${session.persistedVersion}` : 'none'
}
async function pageOut(p: Awaited<ReturnType<typeof bookmarks>>) {
    return p.until(async () => {
        await p.runtime.flushPendingData('probe')
        if (p.mode() === 'windowed') return true
        p.runtime.tryDemoteSelectedConversation()
        return p.mode() === 'windowed'
    }, 4000)
}
it.each(['list open', 'list closed', 'bookmark expanded', 'bookmark expanded and closed'] as const)('PROBE6 page-out alone: %s', async (how) => {
    const p = await bookmarks()
    if (how.startsWith('bookmark')) await p.expand(1, id5)
    if (how.endsWith('closed')) app!.stores.bookmarkListOpen.set(false)
    await p.wait(300)
    const lease = await p.runtime.acquireCompleteConversation('probe')
    await p.wait(300)
    lease.release()
    const alone = await p.until(() => p.mode() === 'windowed', 3000)
    const held = await pins()
    p.print(`page-out ${how}`, { alone, held, forced: await pageOut(p) })
}, 60_000)

it('PROBE6 page-out after a normal row and after a bookmark', async () => {
    const p = await bookmarks()
    p.rowAt(4)!.querySelector<HTMLButtonElement>('.button-icon-remove')!.click()
    await p.until(async () => !(await p.texts()).includes('open 4'))
    p.print('normal row', { alone: await p.until(() => p.mode() === 'windowed', 3000), held: await pins(), forced: await pageOut(p) })
    await p.expand(1, id5)
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-remove')!.click()
    await p.until(async () => !(await p.texts()).includes('open 5'))
    p.print('bookmark row', { texts: await p.texts(), alone: await p.until(() => p.mode() === 'windowed', 3000), held: await pins(), forced: await pageOut(p) })
}, 60_000)

it('PROBE6 edit twice over a page-out', async () => {
    const p = await bookmarks()
    await p.expand(1, id5)
    await p.type(id5, 'first edit'); await p.save(id5)
    const out = await pageOut(p)
    await p.wait(400)
    const shown = p.text(id5)
    await p.type(id5, 'second edit')
    p.print('twice', { out, shown, save: await p.save(id5), texts: await p.texts(), after: p.text(id5) })
}, 60_000)

it.each(['remove', 'disable'] as const)('PROBE6 open inline editor, another bookmark: %s', async (action) => {
    const p = await bookmarks()
    await p.expand(1, id5); await p.expand(2, id7)
    await p.type(id7, 'long draft')
    const editor = () => p.body(id7)?.querySelector<HTMLTextAreaElement>('.message-edit-area')?.value
    if (action === 'remove') p.body(id5)!.querySelector<HTMLElement>('.button-icon-remove')!.click()
    else {
        const { default: PopupList } = await import('../UI/PopupList.svelte')
        app!.svelte.mount(PopupList, { target })
        p.body(id5)!.querySelector<HTMLElement>('.button-icon-menu')!.click()
        await p.until(() => document.querySelector('.button-icon-disable'), 1500)
        ;[...document.querySelectorAll<HTMLElement>('.button-icon-disable')].at(-1)?.click()
    }
    await p.wait(1000)
    const whole = editor(), mode = p.mode()
    const out = await pageOut(p)
    await p.wait(400)
    p.print(`draft beside ${action}`, { mode, whole, out, paged: editor(), shown: p.text(id7), texts: await p.texts() })
}, 60_000)

it.each(['windowed to whole', 'whole to windowed'] as const)('PROBE6 popup and inline editor over: %s', async (how) => {
    for (const popup of [true, false]) {
        const p = await bookmarks({}, { risunestChatEditPopup: popup })
        const { textEditorPopup } = await import('src/ts/gui/textEditorPopup.svelte')
        let lease = how === 'whole to windowed' ? await p.runtime.acquireCompleteConversation('probe') : null
        await p.wait(300)
        await p.expand(1, id5)
        if (popup) { p.body(id5)!.querySelector<HTMLElement>('.button-icon-edit')!.click(); await p.until(() => textEditorPopup.request) }
        else await p.type(id5, 'typed text')
        const opened = p.mode()
        if (lease) { lease.release(); lease = null; await pageOut(p) } else lease = await p.runtime.acquireCompleteConversation('probe')
        await p.wait(400)
        const mode = p.mode(), kept = popup ? !!textEditorPopup.request : !!p.body(id5)?.querySelector('.message-edit-area')
        const save = popup ? await textEditorPopup.request?.save('typed text') : kept ? await p.save(id5) : '-'
        const again = popup ? '-' : p.body(id5)?.querySelector('.message-edit-area') ? await p.save(id5) : '-'
        await p.wait(400)
        lease?.release()
        p.print(`${how} / ${popup ? 'popup' : 'inline'}`, { opened, mode, kept, save, again, texts: await p.texts(), shown: p.text(id5) })
        await app!.svelte.unmount(mounted!); mounted = undefined; app!.restore(); app = undefined; target.replaceChildren()
    }
}, 90_000)

it.each(['text', 'removed', 'moved', 'other in its place'] as const)('PROBE6 changed elsewhere: %s', async (change) => {
    for (const action of ['edit', 'open editor', 'remove'] as const) {
        const p = await bookmarks()
        await p.expand(1, id5)
        if (action === 'open editor') await p.type(id5, 'edited here')
        const row = (data: string, chatId: string) => ({ role: 'char', data, chatId }) as Message
        if (change === 'text') await p.receiveRanges([[5, 1, [row('received text', id5)]]])
        if (change === 'removed') await p.receiveRanges([[5, 1, []]])
        if (change === 'moved') await p.receiveRanges([[5, 1, []], [0, 0, [row('open 5', id5)]]])
        if (change === 'other in its place') await p.receiveRanges([[5, 1, [row('open 5', 'another-id')]]])
        await p.wait(500)
        const mode = p.mode(), shown = p.text(id5), kept = !!p.body(id5)?.querySelector('.message-edit-area')
        let save = '-'
        if (action === 'edit') { await p.type(id5, 'edited here'); save = await p.save(id5) }
        else if (action === 'open editor') save = await p.save(id5)
        else p.body(id5)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
        await p.wait(800)
        p.print(`${change} / ${action}`, { mode, shown, kept, save, texts: await p.texts(), after: p.text(id5) })
        await app!.svelte.unmount(mounted!); mounted = undefined; app!.restore(); app = undefined; target.replaceChildren()
    }
}, 120_000)

it.each(['{{lastmessage}}', '{{lastcharmessage}}', '{{previouschatlog::3}}', '{{user}} and {{char}}'])('PROBE6 edit to %s', async (macro) => {
    for (const where of ['bookmark', 'normal row'] as const) {
        const p = await bookmarks()
        const row = () => p.rowAt(5)!
        if (where === 'bookmark') { await p.expand(1, id5); await p.type(id5, `x ${macro}`) } else {
            row().querySelector<HTMLElement>('.button-icon-edit')!.click()
            await p.until(() => row().querySelector('.message-edit-area'))
            const editor = row().querySelector<HTMLTextAreaElement>('.message-edit-area')!
            editor.value = `x ${macro}`; editor.dispatchEvent(new Event('input', { bubbles: true })); await p.wait(10)
        }
        if (where === 'bookmark') await p.save(id5); else row().querySelector<HTMLElement>('.button-icon-edit')!.click()
        await p.wait(1500)
        p.print(`macro ${macro} / ${where}`, { stored: (await p.read())[5].data, shown: where === 'bookmark' ? p.text(id5) : row()?.querySelector('.chattext')?.textContent?.trim(), editor: !!(where === 'bookmark' ? p.body(id5) : row())?.querySelector('.message-edit-area') })
        await app!.svelte.unmount(mounted!); mounted = undefined; app!.restore(); app = undefined; target.replaceChildren()
    }
}, 90_000)

// ---- third set ----
async function pins2() {
    const { getActiveConversationSession } = await import('src/ts/storage/persistentDataRuntime.svelte')
    const session = getActiveConversationSession() as any
    return session ? JSON.stringify([...session.pins]) : 'no session'
}
async function trackPins() {
    const { ActiveConversationSession } = await import('src/ts/storage/activeConversationSession')
    const prototype = ActiveConversationSession.prototype as any
    const original = prototype.trackPin
    const live = new Map<object, string>()
    prototype.trackPin = function (this: any, reason: string) {
        const tracked = original.call(this, reason)
        const by = (new Error().stack ?? '').split('\n').slice(2)
            .map((line) => /([A-Za-z_$.<>]+)? ?\(?[^() ]*\/src\/([^:?)]+)/.exec(line)).filter((match) => match && !/activeConversationSession\.ts$/.test(match[2]))
            .slice(0, 4).map((match) => `${match![1] ?? ''}@${match![2].split('/').pop()}`).join('<')
        const key = {}
        if (reason !== 'viewport') live.set(key, `${reason}:${by}`)
        return { reason, release: () => { live.delete(key); tracked.release() } }
    }
    return { live: () => { const counts = new Map<string, number>(); for (const by of live.values()) counts.set(by, (counts.get(by) ?? 0) + 1)
        return [...counts].map(([by, count]) => `${count}x ${by}`).join(' || ') || 'none' }, restore: () => { prototype.trackPin = original } }
}
it.each(['plain lease', 'normal row removed', 'bookmark edited', 'bookmark removed', 'bookmark removal cancelled', 'list closed while it loads', 'no action'] as const)('PROBE7 holders after: %s', async (how) => {
    const p = await bookmarks({}, { askRemoval: how.includes('cancelled') || how.includes('closed') })
    const pins = await trackPins()
    try {
        if (how.startsWith('bookmark') || how.startsWith('list')) await p.expand(1, id5)
        if (how === 'plain lease') {
            const lease = await p.runtime.acquireCompleteConversation('probe')
            console.log(`PROBE5 control, while a lease is held :: ${pins.live()} ; ${await pins2()}`)
            lease.release()
        }
        if (how === 'normal row removed') p.rowAt(5)!.querySelector<HTMLButtonElement>('.button-icon-remove')!.click()
        if (how === 'bookmark edited') { await p.type(id5, 'edited'); await p.save(id5) }
        if (how.startsWith('bookmark rem') || how.startsWith('list')) p.body(id5)!.querySelector<HTMLElement>('.button-icon-remove')!.click()
        if (how.startsWith('list')) app!.stores.bookmarkListOpen.set(false)
        if (how.includes('cancelled') || how.startsWith('list')) {
            await p.until(() => (get(app!.stores.alertStore) as any).type === 'ask', 2000)
            app!.stores.alertStore.set({ type: 'none', msg: 'no' })
        }
        await p.wait(1500)
        const open = pins.live(), mode = p.mode()
        app!.stores.bookmarkListOpen.set(false)
        await p.wait(1000)
        p.print(`holders ${how}`, { mode, open, session: await pins2(), afterClose: pins.live(), modeAfterClose: p.mode(), texts: await p.texts() })
    } finally { pins.restore() }
}, 60_000)

it.each(['edit', 'remove'] as const)('PROBE7 failed load: %s', async (action) => {
    const p = await bookmarks()
    await p.expand(1, id5)
    if (action === 'edit') await p.type(id5, 'kept draft')
    const acquire = vi.spyOn(p.runtime.store, 'acquireRevision').mockRejectedValue(new Error('synthetic load failure'))
    const read = vi.spyOn(p.runtime.store, 'readConversation').mockRejectedValue(new Error('synthetic load failure'))
    let save = '-'
    if (action === 'edit') save = await p.save(id5)
    else p.body(id5)!.querySelector<HTMLElement>('.button-icon-remove')!.click()
    await p.wait(800)
    p.print(`failed load ${action}`, { calls: acquire.mock.calls.length + read.mock.calls.length, save, mode: p.mode(), draft: p.body(id5)?.querySelector<HTMLTextAreaElement>('.message-edit-area')?.value, alert: p.list()?.querySelector('[role="alert"]')?.textContent?.trim() })
    acquire.mockRestore(); read.mockRestore()
    if (action === 'edit') save = await p.save(id5)
    else p.body(id5)?.querySelector<HTMLElement>('.button-icon-remove')?.click()
    await p.wait(800)
    p.print(`failed load ${action}, again`, { save, texts: await p.texts(), mode: p.mode() })
}, 60_000)

it('PROBE7 popup editor over a switch to a duplicated chat', async () => {
    const p = await bookmarks({}, { risunestChatEditPopup: true })
    const { duplicateChat } = await import('src/ts/characters')
    const { changeChatTo } = await import('src/ts/globalApi.svelte')
    const made = await duplicateChat(interactionCharacterId, interactionConversationId)
    await p.texts()
    const copy = app!.selected().chats.find((chat) => chat.id !== interactionConversationId && chat.id !== interactionSiblingId)!.id!
    await changeChatTo(interactionConversationId)
    await p.until(() => p.heads().length)
    await p.expand(1, id5)
    const { textEditorPopup } = await import('src/ts/gui/textEditorPopup.svelte')
    p.body(id5)!.querySelector<HTMLElement>('.button-icon-edit')!.click()
    await p.until(() => textEditorPopup.request)
    const request = textEditorPopup.request!
    const changed = await changeChatTo(copy)
    await p.wait(500)
    const saved = await request.save('written in the popup')
    await p.wait(500)
    p.print('switch to a duplicate', { made, changed, saved, first: await p.texts(), copy: await p.texts(copy) })
}, 60_000)
