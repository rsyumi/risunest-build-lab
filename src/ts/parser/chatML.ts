import { splitChatML } from './chatMLSplit'
import { risuChatParser } from './parser.svelte'

export function parseChatML(data: string): OpenAIChat[] | null {
  return splitChatML(data)?.map((message) => ({ ...message, content: risuChatParser(message.content) })) ?? null
}
