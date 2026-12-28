import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { createRawSnippet, mount, tick, unmount } from 'svelte'
import { get, writable } from 'svelte/store'
import { languageEnglish } from '../../lang/en'
import { DBState, selectedCharID } from 'src/ts/stores.svelte'
import { createMetadataOnlySelectedConversation } from 'src/ts/storage/selectedConversationLifecycle'
import { SelectedConversationPromotionStaleError } from 'src/ts/storage/activeWorkingSet.svelte'
import { beginNavigationActivity, navigationActivity } from 'src/ts/ui/navigationActivity'
import SelectedConversationEditor from './SelectedConversationEditor.svelte'
import { doingChat } from 'src/ts/process/generationState'

const mocks = vi.hoisted(() => ({
    acquire: vi.fn(),
    capture: vi.fn(),
    session: vi.fn(),
    changed: () => {},
    unsubscribe: vi.fn(),
}))
vi.mock('src/ts/stores.svelte', () => {
    const DBState = $state({ db: {} })
    return { DBState, selectedCharID: writable(0) }
})
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: () => ({
        captureSelectedConversationTarget: mocks.capture,
        captureSelectedConversationAuthority: () => ({ overlay: {} }),
        acquireCompleteConversation: mocks.acquire,
        getActiveConversationSession: mocks.session,
        subscribeActiveConversationViewportSource: (listener: () => void) => {
            mocks.changed = listener
            return mocks.unsubscribe
        },
    }),
}))

let editor: ReturnType<typeof mount> | undefined
const mounted = vi.fn()
function show(active = true, close?: () => void, markup = '<input aria-label="name" />') {
    editor = mount(SelectedConversationEditor, {
        target: document.body,
        props: {
            active,
            close,
            children: createRawSnippet(() => ({
                render: () => markup,
                setup: mounted,
            })),
        },
    })
}
function deferred() {
    let resolve!: (value: { release: () => void }) => void
    let reject!: (error: Error) => void
    const promise = new Promise<{ release: () => void }>((done, fail) => {
        resolve = done
        reject = fail
    })
    return { promise, resolve, reject }
}
// Records every failed branch the editor paints, even one replaced before the next check.
function recordAlerts() {
    const painted: string[] = []
    const collect = (records: MutationRecord[]) => {
        for (const record of records) {
            for (const node of record.addedNodes) {
                if (!(node instanceof Element)) continue
                const alert = node.matches('[role="alert"]')
                    ? node
                    : node.querySelector('[role="alert"]')
                if (alert) painted.push(alert.textContent ?? '')
            }
        }
    }
    const observer = new MutationObserver(collect)
    observer.observe(document.body, { childList: true, subtree: true })
    return {
        painted,
        stop: () => {
            collect(observer.takeRecords())
            observer.disconnect()
        },
    }
}

beforeEach(() => {
    doingChat.set(false)
    vi.clearAllMocks()
    DBState.db = {
        characters: [
            {
                chaId: 'char-a',
                chatPage: 0,
                chats: [{ id: 'chat-a', message: [] }],
            },
        ],
    } as any
    mocks.capture.mockReturnValue({
        characterId: 'char-a',
        conversationId: 'chat-a',
    })
    mocks.acquire.mockReset()
    mocks.session.mockReturnValue(null)
})
afterEach(async () => {
    doingChat.set(false)
    navigationActivity.set(null)
    vi.restoreAllMocks()
    if (editor) await unmount(editor)
    editor = undefined
    selectedCharID.set(0)
    document.body.replaceChildren()
})

it('does not mount bound inputs or mount-time defaults before promotion completes', async () => {
    const pending = deferred()
    const release = vi.fn()
    mocks.acquire.mockReturnValue(pending.promise)
    show()
    await tick()
    expect(mounted).not.toHaveBeenCalled()
    expect(document.querySelector('input')).toBeNull()
    pending.resolve({ release })
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    expect(release).not.toHaveBeenCalled()
    await unmount(editor!)
    editor = undefined
    expect(release).toHaveBeenCalledOnce()
    expect(mocks.unsubscribe).toHaveBeenCalledOnce()
})

it('does not load history for a hidden desktop sidebar', async () => {
    show(false)
    await tick()
    expect(mocks.acquire).not.toHaveBeenCalled()
    expect(mounted).not.toHaveBeenCalled()
})

it('waits for a windowed response to finish before promoting a newly opened editor', async () => {
    DBState.db.characters[0].chats[0] = createMetadataOnlySelectedConversation({
        id: 'chat-a', name: '', note: '', localLore: [],
    })
    doingChat.set(true)
    const close = vi.fn()
    mocks.acquire.mockResolvedValue({ release: vi.fn() })
    show(true, close)
    await tick()
    expect(mocks.acquire).not.toHaveBeenCalled()
    expect(mounted).not.toHaveBeenCalled()
    expect(document.body.textContent).toContain(languageEnglish.navigationBlockedWhileGenerating)
    expect(document.querySelector('button')?.textContent).toContain(languageEnglish.cancel)
    doingChat.set(false)
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    expect(mocks.acquire).toHaveBeenCalledOnce()
})

it('keeps a complete editor mounted when generation starts and finishes', async () => {
    const session = {}
    const release = vi.fn()
    mocks.session.mockReturnValue(session)
    mocks.acquire.mockResolvedValue({ session, release })
    show()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    const input = document.querySelector('input')!
    doingChat.set(true)
    await tick()
    doingChat.set(false)
    await tick()
    expect(document.querySelector('input')).toBe(input)
    expect(mocks.acquire).toHaveBeenCalledOnce()
    expect(release).not.toHaveBeenCalled()
})

it('keeps the mounted editor and its lease across saves of the same session', async () => {
    const session = {}
    const release = vi.fn()
    mocks.session.mockReturnValue(session)
    mocks.acquire.mockResolvedValue({ session, release })
    show()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    const input = document.querySelector('input')!
    input.focus()
    mocks.changed()
    await tick()
    await tick()
    expect(mocks.acquire).toHaveBeenCalledOnce()
    expect(release).not.toHaveBeenCalled()
    expect(mounted).toHaveBeenCalledOnce()
    expect(document.activeElement).toBe(input)
})

it.each(['complete', 'metadata-only'])('keeps the mounted editor inert while another %s chat of the same character loads', async (destination) => {
    const first = { session: {}, release: vi.fn() }
    const second = deferred()
    mocks.session.mockReturnValue(first.session)
    mocks.acquire
        .mockResolvedValueOnce(first)
        .mockReturnValueOnce(second.promise)
        .mockResolvedValue({ release: vi.fn() })
    const character = DBState.db.characters[0]
    const complete = { id: 'chat-b', name: '', note: '', localLore: [], message: [] }
    character.chats.push(destination === 'metadata-only'
        ? createMetadataOnlySelectedConversation({ id: 'chat-b', name: '', note: '', localLore: [] })
        : complete)
    show(true, undefined, '<select><option>Display</option><option>Additional Assets</option></select>')
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    const tab = document.querySelector('select')!
    tab.value = 'Additional Assets'
    expect(tab.closest('[inert]')).toBeNull()

    character.chatPage = 1
    mocks.capture.mockReturnValue({
        characterId: 'char-a',
        conversationId: 'chat-b',
    })
    mocks.session.mockReturnValue({})
    mocks.changed()
    await tick()
    expect(mocks.acquire).toHaveBeenCalledTimes(2)
    expect(first.release).toHaveBeenCalledOnce()
    expect(document.querySelector('select')).toBe(tab)
    expect(tab.value).toBe('Additional Assets')
    expect(tab.closest('[inert]')).not.toBeNull()
    expect(document.querySelector('[role="alert"]')).toBeNull()

    if (destination === 'metadata-only') character.chats[1] = complete
    second.resolve({ release: vi.fn() })
    await vi.waitFor(() => expect(tab.closest('[inert]')).toBeNull())
    expect(document.querySelector('select')).toBe(tab)
    expect(tab.value).toBe('Additional Assets')
    expect(mounted).toHaveBeenCalledOnce()
})

it('keeps the editor and its lease when the selection is republished with the same ids', async () => {
    const session = {}
    const release = vi.fn()
    mocks.session.mockReturnValue(session)
    mocks.acquire.mockResolvedValue({ session, release })
    show()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    const input = document.querySelector('input')!
    input.focus()
    DBState.db.characters[0] = {
        chaId: 'char-a',
        chatPage: 0,
        chats: [{ id: 'chat-a', message: [] }],
    } as any
    await tick()
    await tick()
    expect(mocks.acquire).toHaveBeenCalledOnce()
    expect(release).not.toHaveBeenCalled()
    expect(mounted).toHaveBeenCalledOnce()
    expect(document.activeElement).toBe(input)
})

it('remounts the editor when the selected character changes', async () => {
    const second = deferred()
    mocks.session.mockReturnValue({})
    mocks.acquire
        .mockResolvedValueOnce({ session: {}, release: vi.fn() })
        .mockReturnValueOnce(second.promise)
    show()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    DBState.db.characters[0] = {
        chaId: 'char-b',
        chatPage: 0,
        chats: [{ id: 'chat-c', message: [] }],
    } as any
    mocks.capture.mockReturnValue({
        characterId: 'char-b',
        conversationId: 'chat-c',
    })
    mocks.changed()
    await tick()
    expect(document.querySelector('input')).toBeNull()
    second.resolve({ release: vi.fn() })
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledTimes(2))
})

it('discards the previous draft and binds edits to the new windowed character', async () => {
    const first = DBState.db.characters[0]
    first.name = 'Alpha'
    first.chats[0] = createMetadataOnlySelectedConversation({
        id: 'chat-a', name: '', note: '', localLore: [],
    })
    DBState.db.characters.push({
        ...first,
        chaId: 'char-b',
        name: 'Beta',
        chats: [createMetadataOnlySelectedConversation({
            id: 'chat-b', name: '', note: '', localLore: [],
        })],
    })
    editor = mount(SelectedConversationEditor, {
        target: document.body,
        props: {
            allowWindowed: true,
            children: createRawSnippet(() => ({
                render: () => '<input aria-label="name" />',
                setup(element) {
                    const owner = DBState.db.characters[get(selectedCharID)]
                    const input = element as HTMLInputElement
                    input.value = owner.name
                    input.oninput = () => { owner.name = input.value }
                },
            })),
        },
    })
    await tick()
    const draft = document.querySelector('input')!
    expect(draft.value).toBe('Alpha')
    draft.value = 'Alpha draft'
    draft.dispatchEvent(new Event('input'))

    mocks.capture.mockReturnValue({ characterId: 'char-b', conversationId: 'chat-b' })
    selectedCharID.set(1)
    mocks.changed()
    await tick()
    const current = document.querySelector('input')!
    expect(current.value).toBe('Beta')
    expect(current.closest('[inert]')).toBeNull()
    current.value = 'Beta edit'
    current.dispatchEvent(new Event('input'))
    expect(DBState.db.characters.map(character => character.name)).toEqual(['Alpha draft', 'Beta edit'])
    expect(mocks.acquire).not.toHaveBeenCalled()
})

it('releases promotion that finishes after the panel closes', async () => {
    const pending = deferred()
    const release = vi.fn()
    mocks.acquire.mockReturnValue(pending.promise)
    show()
    await tick()
    await unmount(editor!)
    editor = undefined
    pending.resolve({ release })
    await vi.waitFor(() => expect(release).toHaveBeenCalledOnce())
    expect(mounted).not.toHaveBeenCalled()
})

it('keeps the popup close action available during promotion', async () => {
    mocks.acquire.mockReturnValue(deferred().promise)
    const close = vi.fn()
    show(true, close)
    await tick()
    document.querySelector<HTMLButtonElement>('button')!.click()
    expect(close).toHaveBeenCalledOnce()
    expect(mounted).not.toHaveBeenCalled()
})

it('discards stale selection and only mounts the newly acquired editor', async () => {
    const first = deferred()
    const second = deferred()
    const firstRelease = vi.fn()
    const secondRelease = vi.fn()
    mocks.acquire
        .mockReturnValueOnce(first.promise)
        .mockReturnValueOnce(second.promise)
    show()
    await tick()
    DBState.db.characters[0].chats[0].id = 'chat-b'
    mocks.capture.mockReturnValue({
        characterId: 'char-a',
        conversationId: 'chat-b',
    })
    mocks.changed()
    await tick()
    first.resolve({ release: firstRelease })
    await vi.waitFor(() => expect(firstRelease).toHaveBeenCalledOnce())
    expect(mounted).not.toHaveBeenCalled()
    second.resolve({ release: secondRelease })
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
})

it('keeps failed promotion uneditable, logs it and allows retry', async () => {
    const failure = new Error('synthetic read failure')
    const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
    mocks.acquire.mockRejectedValueOnce(failure)
    show()
    await vi.waitFor(() =>
        expect(document.querySelector('[role="alert"]')).not.toBeNull(),
    )
    expect(mounted).not.toHaveBeenCalled()
    expect(mocks.acquire).toHaveBeenCalledOnce()
    expect(logged).toHaveBeenCalledExactlyOnceWith(expect.any(String), failure)
    mocks.acquire.mockResolvedValueOnce({ release: vi.fn() })
    document.querySelector<HTMLButtonElement>('button')!.click()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
})

it('stays loading when another character is selected during its promotion', async () => {
    const first = deferred()
    const second = deferred()
    mocks.acquire
        .mockReturnValueOnce(first.promise)
        .mockReturnValueOnce(second.promise)
    const alerts = recordAlerts()
    show()
    await tick()
    // The tap fences the promotion, and the next character publishes later.
    const navigation = beginNavigationActivity('character')
    first.reject(new SelectedConversationPromotionStaleError())
    for (let index = 0; index < 6; index++) await tick()
    expect(document.querySelector('[role="alert"]')).toBeNull()
    expect(document.body.textContent).toContain(languageEnglish.loadingChatData)
    expect(mocks.acquire).toHaveBeenCalledOnce()

    DBState.db.characters[0] = {
        chaId: 'char-b',
        chatPage: 0,
        chats: [{ id: 'chat-c', message: [] }],
    } as any
    mocks.capture.mockReturnValue({
        characterId: 'char-b',
        conversationId: 'chat-c',
    })
    mocks.changed()
    await tick()
    navigation.finish()
    second.resolve({ release: vi.fn() })
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    expect(mocks.acquire).toHaveBeenCalledTimes(2)
    expect(mocks.acquire).toHaveBeenLastCalledWith('bound-editor', {
        characterId: 'char-b',
        conversationId: 'chat-c',
    })
    alerts.stop()
    expect(alerts.painted).toEqual([])
})

it('loads again once a navigation that ended its promotion leaves the selection in place', async () => {
    const release = vi.fn()
    const navigation = beginNavigationActivity('character')
    mocks.acquire
        .mockRejectedValueOnce(new SelectedConversationPromotionStaleError())
        .mockResolvedValueOnce({ release })
    const alerts = recordAlerts()
    show()
    for (let index = 0; index < 6; index++) await tick()
    expect(mocks.acquire).toHaveBeenCalledOnce()
    expect(document.body.textContent).toContain(languageEnglish.loadingChatData)

    navigation.finish()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    expect(mocks.acquire).toHaveBeenCalledTimes(2)
    alerts.stop()
    expect(alerts.painted).toEqual([])
})

it('retries a stale promotion while the selection still matches the editor', async () => {
    const release = vi.fn()
    mocks.acquire
        .mockRejectedValueOnce(new SelectedConversationPromotionStaleError())
        .mockResolvedValueOnce({ release })
    const alerts = recordAlerts()
    show()
    await vi.waitFor(() => expect(mounted).toHaveBeenCalledOnce())
    expect(mocks.acquire).toHaveBeenCalledTimes(2)
    expect(mocks.acquire).toHaveBeenLastCalledWith('bound-editor', {
        characterId: 'char-a',
        conversationId: 'chat-a',
    })
    alerts.stop()
    expect(alerts.painted).toEqual([])
})

it('shows and logs the failure once stale retries of the same selection run out', async () => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
    mocks.acquire.mockImplementation(async () => {
        throw new SelectedConversationPromotionStaleError()
    })
    show()
    await vi.waitFor(() =>
        expect(document.querySelector('[role="alert"]')).not.toBeNull(),
    )
    expect(mocks.acquire).toHaveBeenCalledTimes(3)
    expect(mounted).not.toHaveBeenCalled()
    expect(logged).toHaveBeenCalledExactlyOnceWith(
        expect.any(String),
        expect.any(SelectedConversationPromotionStaleError),
    )
})

it('allows a complete nonpersistent playground but blocks an unowned partial shell', async () => {
    mocks.capture.mockReturnValue(null)
    show()
    await tick()
    expect(mounted).toHaveBeenCalledOnce()
    await unmount(editor!)
    editor = undefined
    mounted.mockClear()
    DBState.db.characters[0].chats[0] = createMetadataOnlySelectedConversation({
        id: 'chat-a',
        name: '',
        note: '',
        localLore: [],
    })
    show()
    await tick()
    expect(mounted).not.toHaveBeenCalled()
    expect(document.querySelector('[role="alert"]')).not.toBeNull()
    expect(mocks.acquire).not.toHaveBeenCalled()
})
