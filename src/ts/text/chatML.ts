import type { OpenAIChat } from '../process/index.svelte'
import { expandTexts } from './expandTexts'

/** `parseChatML` through the text service: the messages of a ChatML text, or null for any other text. */
export async function parseChatMLText(data: string): Promise<OpenAIChat[] | null> {
    const text = data.trim()
    if (!text.startsWith('<|im_start|>')) return null
    const messages = text.split('<|im_start|>').filter((block) => block !== '').map((block) => {
        const opening = block.match(/^(user|system|assistant)(?:<\|im_sep\|>|[ \n])/)
        const role = (opening?.[1] ?? 'user') as 'user' | 'system' | 'assistant'
        const thoughts: string[] = []
        const content = block.slice(opening?.[0].length ?? 0).trim().replace(/<\|im_end\|>$/, '')
            .replace(/<Thoughts>(.+)<\/Thoughts>/gms, (_, thought) => {
                thoughts.push(thought)
                return ''
            })
        return { role, content, thoughts }
    })
    const contents = await expandTexts(messages.map(({ content }) => content))
    return messages.map((message, index) => ({ ...message, content: contents[index] }))
}
