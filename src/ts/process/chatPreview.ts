import { get } from 'svelte/store'
import { language } from 'src/lang'
import { alertError } from '../alert'
import { alertMd, alertStore } from '../alertQueue'
import { risuUnescape } from '../parser/parser.svelte'
import { getPersistentNavigationGeneration } from '../storage/persistentDataRuntime.svelte'
import { PersistentMutationFencedError } from '../storage/saveCoordinator'
import { DBState, selectedCharID } from '../stores.svelte'
import { doingChat, previewBody, previewFormated, sendChat, type OpenAIChat } from './index.svelte'

export async function showChatPreview(formatPrompt?: (messages: OpenAIChat[]) => string | Promise<string>) {
    if (get(doingChat)) return
    const selected = DBState.db?.characters?.[get(selectedCharID)]
    const conversation = selected?.chats?.[selected.chatPage]
    if (!conversation) return
    const navigation = getPersistentNavigationGeneration()
    const wait = { type: 'wait', msg: language.loading } as const
    if (!alertStore.hasDialogs()) alertStore.set(wait)
    try {
        const ready = await sendChat(formatPrompt ? { preview: true } : { previewPrompt: true })
        if (!ready || navigation !== getPersistentNavigationGeneration()) return
        const current = DBState.db.characters[get(selectedCharID)]
        if (current?.chaId !== selected.chaId || current?.chats[current.chatPage]?.id !== conversation.id) return
        if (formatPrompt) {
            const formatted = await formatPrompt(safeStructuredClone(previewFormated))
            if (navigation === getPersistentNavigationGeneration()) alertMd(formatted)
        } else {
            let format = ''
            let body = current.escapeOutput ? risuUnescape(previewBody) : previewBody
            try {
                body = JSON.stringify(JSON.parse(body), null, 2)
                format = 'json'
            } catch {
                // Echo returns its message as plain text.
            }
            alertMd('### ' + language.prompt + '\n```' + format + '\n' + body.replaceAll('```', '\\`\\`\\`') + '\n```\n')
        }
    } catch (error) {
        doingChat.set(false)
        if (!(error instanceof PersistentMutationFencedError) && error?.name !== 'AbortError') alertError(error)
    } finally {
        if (get(alertStore) === wait) alertStore.clearStatus()
    }
}
