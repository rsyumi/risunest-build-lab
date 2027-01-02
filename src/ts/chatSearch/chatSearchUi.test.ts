import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ChatViewportHandle } from '../chatViewport'
import { alertStore } from '../stores.svelte'
import { backNavigationLayer, modalNavigation } from '../ui/modalNavigation'
import { chatSearchUi, openChatSearch, provideChatSearchPane, provideChatSearchViewport } from './chatSearchUi.svelte'

vi.mock('../stores.svelte', async () => ({
    alertStore: (await import('svelte/store')).writable({ type: 'none', msg: '' }),
}))

describe('opening the chat search', () => {
    const release: (() => void)[] = []
    const add = (parent: Element) => parent.appendChild(document.createElement('div'))
    let pane: HTMLElement
    let covered = false
    const open = () => {
        chatSearchUi.open = false
        return [openChatSearch(), chatSearchUi.open]
    }

    beforeEach(() => {
        covered = false
        pane = add(document.body)
        release.push(provideChatSearchPane(pane, () => covered))
        release.push(provideChatSearchViewport({} as ChatViewportHandle))
    })
    afterEach(() => {
        for (const undo of release.splice(0).reverse()) undo()
        alertStore.set({ type: 'none', msg: '' })
        document.body.replaceChildren()
    })

    it('opens for a chat on screen, asks for the focus again, and closes with its screen', () => {
        const { focus } = chatSearchUi
        expect(chatSearchUi.available).toBe(true)
        expect(open()).toEqual([true, true])
        expect(chatSearchUi.focus).toBe(focus + 1)
        for (const undo of release.splice(0)) undo()
        expect([chatSearchUi.available, chatSearchUi.open]).toEqual([false, false])
        expect(open()).toEqual([false, false])
    })

    it('stays closed without a chat, under something in the chat screen, and under a dialog', () => {
        covered = true
        expect(open()).toEqual([false, false])
        covered = false
        const dialog = modalNavigation(add(document.body), { close() {} })
        expect(open()).toEqual([false, false])
        dialog.destroy()
        alertStore.set({ type: 'ask', msg: '' })
        expect(open()).toEqual([false, false])
        alertStore.set({ type: 'none', msg: '' })
        release.pop()!()
        expect(open()).toEqual([false, false])
    })

    it('opens again over a layer within the chat screen, as the search itself is', () => {
        const layer = backNavigationLayer(add(pane), { close() {} })
        expect(open()).toEqual([true, true])
        layer.destroy()
    })
})
