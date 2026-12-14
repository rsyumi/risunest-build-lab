import { get } from 'svelte/store'
import { alertMd, alertStore } from '../alertQueue'
import { doingChat, previewBody, sendChat } from './index.svelte'

export async function showChatPreview(formatPrompt?: () => string) {
    const wait = { type: 'wait', msg: 'Loading...' } as const
    if (!alertStore.hasDialogs()) alertStore.set(wait)
    try {
        const ready = await sendChat(formatPrompt ? { preview: true } : { previewPrompt: true })
        if (!ready) return
        if (formatPrompt) {
            alertMd(formatPrompt())
        } else {
            const json = JSON.stringify(JSON.parse(previewBody), null, 2).replaceAll('```', '\\`\\`\\`')
            alertMd('### Prompt\n```json\n' + json + '\n```\n')
        }
    } catch {
        doingChat.set(false)
    } finally {
        if (get(alertStore) === wait) alertStore.clearStatus()
    }
}
