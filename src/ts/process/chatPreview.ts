import { get } from 'svelte/store'
import { alertMd, alertStore } from '../alertQueue'
import { risuUnescape } from '../parser/parser.svelte'
import { getPersistentNavigationGeneration } from '../storage/persistentDataRuntime.svelte'
import { DBState, selectedCharID } from '../stores.svelte'
import { doingChat, previewBody, previewFormated, sendChat, type OpenAIChat } from './index.svelte'

export async function showChatPreview(formatPrompt?: (messages: OpenAIChat[]) => string) {
    if (get(doingChat)) return
    const selected = DBState.db?.characters?.[get(selectedCharID)]
    const conversation = selected?.chats?.[selected.chatPage]
    if (!conversation) return
    const navigation = getPersistentNavigationGeneration()
    const wait = { type: 'wait', msg: 'Loading...' } as const
    if (!alertStore.hasDialogs()) alertStore.set(wait)
    try {
        const ready = await sendChat(formatPrompt ? { preview: true } : { previewPrompt: true })
        if (!ready || navigation !== getPersistentNavigationGeneration()) return
        const current = DBState.db.characters[get(selectedCharID)]
        if (current?.chaId !== selected.chaId || current?.chats[current.chatPage]?.id !== conversation.id) return
        if (formatPrompt) {
            alertMd(formatPrompt(safeStructuredClone(previewFormated)))
        } else {
            let format = ''
            let body = current.escapeOutput ? risuUnescape(previewBody) : previewBody
            try {
                body = JSON.stringify(JSON.parse(body), null, 2)
                format = 'json'
            } catch {
                // Echo returns its message as plain text.
            }
            alertMd('### Prompt\n```' + format + '\n' + body.replaceAll('```', '\\`\\`\\`') + '\n```\n')
        }
    } catch {
        doingChat.set(false)
    } finally {
        if (get(alertStore) === wait) alertStore.clearStatus()
    }
}
