import { splitChatML } from '../parser/chatMLSplit'
import { expandTexts } from './expandTexts'

/** `parseChatML` through the text service: the messages of a ChatML text, or null for any other text. */
export async function parseChatMLText(data: string): Promise<ReturnType<typeof splitChatML>> {
    const messages = splitChatML(data)
    if (!messages) return null
    const contents = await expandTexts(messages.map(({ content }) => content))
    return messages.map((message, index) => ({ ...message, content: contents[index] }))
}
