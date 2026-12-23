import { isTauri } from '../platform'
import { read, wire, type WireText } from '../parser/nativeDisplayRender'
import type { OpenAIChat } from '../process/index.svelte'
import { templateMonthNames } from '../process/nativeHostCapture'
import { getCurrentCharacter } from '../storage/database.svelte'
import { getUserName } from '../util'
import { command, TextServiceError } from './textService'

/** The built-in instruct templates, in the order the preview lists them. */
export const chatTemplateNames = ['llama3', 'llama2', 'chatml', 'gpt2', 'gemma', 'mistral', 'vicuna', 'alpaca'] as const

/** `applyChatTemplate`. The type is a built-in name, or `jinja` for the `custom` source. */
export async function renderChatTemplate(messages: readonly OpenAIChat[], { type, custom }: { type: string, custom: string }): Promise<string> {
    if (!isTauri) return (await import('./webEngine')).renderChatTemplate(messages, { type, custom })
    const charName = getCurrentCharacter()?.name
    const now = new Date()
    try {
        return read(await command<WireText>('text_chat_template', {
            messages: messages.filter(({ role }) => role === 'user' || role === 'assistant' || role === 'system')
                .map(({ role, content }) => ({ role, content: wire(content) })),
            template: wire(type), custom: wire(custom), charName: charName == null ? null : wire(charName), userName: wire(getUserName()),
            now: { year: now.getFullYear(), month: now.getMonth() + 1, day: now.getDate(), hour: now.getHours(), minute: now.getMinutes() },
            monthNames: templateMonthNames(),
        }))
    } catch (error) {
        if (error instanceof TextServiceError && error.code === 'rejected' && error.detail) throw new Error(error.detail)
        throw error
    }
}
