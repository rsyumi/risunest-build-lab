import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { mount, tick, unmount } from 'svelte'
import { writable } from 'svelte/store'

const mocks = vi.hoisted(() => ({
    changeChatTo: vi.fn<typeof import('src/ts/globalApi.svelte').changeChatTo>(),
    toast: vi.fn(),
    acquire: vi.fn(),
}))

vi.mock('src/ts/stores.svelte', async () => {
    const { createMetadataOnlySelectedConversation } = await import('src/ts/storage/selectedConversationLifecycle')
    const chat = (id: string, name: string) => ({ id, name, note: '', localLore: [] })
    return {
        DBState: { db: { theme: 'classic', characters: [{
            chaId: 'synthetic', chatPage: 0, viewScreen: 'none',
            chats: [createMetadataOnlySelectedConversation(chat('open', 'Open chat')), { ...chat('other', 'Other chat'), message: [] }],
        }] } },
        CharEmotion: writable('plain'),
        selectedCharID: writable(0),
    }
})
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: () => ({
        captureSelectedConversationTarget: () => ({ characterId: 'synthetic', conversationId: 'open' }),
        captureSelectedConversationAuthority: () => ({ overlay: {} }),
        acquireCompleteConversation: mocks.acquire,
        getActiveConversationSession: () => null,
        subscribeActiveConversationViewportSource: () => () => {},
    }),
}))
vi.mock('src/ts/globalApi.svelte', () => ({ changeChatTo: mocks.changeChatTo }))
vi.mock('src/ts/characters', () => ({ addNewChat: vi.fn(), exportChat: vi.fn(), importChat: vi.fn(), removeChat: vi.fn() }))
vi.mock('src/ts/alert', () => ({ alertConfirm: vi.fn(), alertError: vi.fn(), alertToast: mocks.toast }))
vi.mock('src/ts/util', () => ({ getCustomBackground: vi.fn(async () => ''), getEmotion: vi.fn(() => '') }))
vi.mock('./ResizeBox.svelte', () => ({ default: () => {} }))
vi.mock('./DefaultChatScreen.svelte', async () => ({
    default: (await import('./test-fixtures/NavigationChatContentStub.svelte')).default,
}))
vi.mock('./TransitionImage.svelte', () => ({ default: () => {} }))
vi.mock('./BackgroundDom.svelte', () => ({ default: () => {} }))
vi.mock('../UI/GUI/SideBarArrow.svelte', () => ({ default: () => {} }))

import ChatScreen from './ChatScreen.svelte'
import { language } from '../../lang'
import { allowNativeGenerationNavigation, reserveGeneration, type GenerationReservation } from 'src/ts/process/generationState'

let screen: ReturnType<typeof mount> | undefined
let reply: GenerationReservation

beforeEach(async () => {
    vi.clearAllMocks()
    mocks.changeChatTo.mockResolvedValue(true)
    reply = reserveGeneration()!
    screen = mount(ChatScreen, { target: document.body })
    document.querySelector<HTMLButtonElement>('[data-old-chat-control]')!.click()
    await tick()
})
afterEach(async () => {
    reply.release()
    if (screen) await unmount(screen)
    screen = undefined
    document.body.replaceChildren()
})

const dialog = () => document.querySelector('[role="dialog"]')
const row = (name: string) => [...dialog()!.querySelectorAll('button')].find((button) => button.textContent?.trim() === name)

it('switches chats from the popup while the app core makes a reply', async () => {
    allowNativeGenerationNavigation(reply)
    await tick()
    row('Other chat')!.click()
    await vi.waitFor(() => expect(dialog()).toBeNull())
    expect(mocks.changeChatTo).toHaveBeenCalledWith('other')
    expect(mocks.toast).not.toHaveBeenCalled()
    expect(mocks.acquire).not.toHaveBeenCalled()
})

it('refuses to rename chats in the popup while the app core makes a reply', async () => {
    allowNativeGenerationNavigation(reply)
    await tick()
    const edit = [...dialog()!.querySelectorAll('button')].at(-1)!
    edit.click()
    await tick()
    expect(mocks.toast).toHaveBeenCalledWith(language.navigationBlockedWhileGenerating)
    expect(dialog()!.querySelector('input')).toBeNull()

    reply.release()
    await tick()
    edit.click()
    await tick()
    expect(dialog()!.querySelectorAll('input')).toHaveLength(2)
})

it('keeps the popup closed to a reply that the page makes itself', async () => {
    expect(row('Other chat')).toBeUndefined()
    expect(dialog()!.textContent).toContain(language.navigationBlockedWhileGenerating)
    reply.release()
    await vi.waitFor(() => expect(row('Other chat')).toBeDefined())
})
