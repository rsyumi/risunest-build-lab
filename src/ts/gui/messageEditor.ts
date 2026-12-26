import { on } from 'svelte/events'
import type { Attachment } from 'svelte/attachments'

/**
 * Listens to the text field in which a message is edited, and leaves nothing on it once it is closed. The browser keeps
 * the field that was typed in last, and with a listener or a parent left on it the message row and all that the row has
 * read. `bind:value` and `on...` leave theirs.
 * Make it once, in the script of the component: an `{@attach}` that makes a new one takes an open field away.
 */
export function messageEditor(typed: (text: string) => void, keydown?: (event: KeyboardEvent) => void): Attachment<HTMLTextAreaElement> {
    return (node) => {
        const ends = [on(node, 'input', () => typed(node.value))]
        if (keydown) ends.push(on(node, 'keydown', keydown))
        return () => {
            for (const end of ends) end()
            node.remove()
        }
    }
}
