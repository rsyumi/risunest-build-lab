import type { ChatViewportHandle } from '../chatViewport'
import { receivesInput } from '../ui/modalNavigation'

/**
 * Whether the screen has a place for the search panel, and whether it is open. `focus` changes when the user asks for
 * the search again.
 */
export const chatSearchUi = $state({ available: false, open: false, focus: 0 })

let pane: { element: HTMLElement, covered: () => boolean } | null = null
let viewport: ChatViewportHandle | null = null

/** The chat screen the panel belongs to. `covered` tells whether something in the screen lies over its chat. */
export function provideChatSearchPane(element: HTMLElement, covered: () => boolean): () => void {
    const provided = pane = { element, covered }
    chatSearchUi.available = true
    return () => {
        if (pane !== provided) return
        pane = null
        chatSearchUi.available = false
        chatSearchUi.open = false
    }
}

export function provideChatSearchViewport(handle: ChatViewportHandle): () => void {
    viewport = handle
    return () => { if (viewport === handle) viewport = null }
}

export const chatSearchViewport = (): ChatViewportHandle | null => viewport

/** Returns false when no chat is on screen, or a dialog covers it. */
export function openChatSearch(): boolean {
    if (!pane || !viewport || pane.covered() || !receivesInput(pane.element)) return false
    chatSearchUi.open = true
    chatSearchUi.focus++
    return true
}
