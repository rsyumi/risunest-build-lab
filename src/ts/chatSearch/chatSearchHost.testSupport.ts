import type { Chat, Message } from '../storage/database.svelte'
import type { ChatSearchHost } from './chatSearchHost'
import { applyMessageTextEdits } from './messageTextEdits'

export const message = (data: string, chatId: string, role: Message['role'] = 'char'): Message => ({ role, data, chatId })
export const chatOf = (id: string, texts: string[]): Chat =>
    ({ id, name: '', note: '', localLore: [], message: texts.map((data, index) => message(data, `${id}-${index}`)) })

/** A chat in memory, with the real reading order and the real writes. */
export class SyntheticHost implements ChatSearchHost {
    private version = 0
    private listener: (() => void) | null = null
    generating = false
    opening = false
    firstMessage: string | null = null
    beforeWrite: () => void | Promise<void> = () => {}

    constructor(public chat: Chat) {}

    chatIdentity = () => this.chat.id!
    openReader = () => this.opening ? null : {
        version: `${this.chat.id}/${this.version}`,
        totalMessages: this.chat.message.length,
        firstMessage: this.firstMessage,
        read: async (start: number, limit: number) => this.chat.message.slice(start, start + limit),
    }
    subscribe = (listener: () => void) => {
        this.listener = listener
        return () => { this.listener = null }
    }
    isGenerating = () => this.generating
    write = async (...[edits]: Parameters<ChatSearchHost['write']>) => {
        await this.beforeWrite()
        const places = applyMessageTextEdits('char', this.chat, null, edits)
        this.changed()
        return places
    }
    changed() {
        this.version++
        this.listener?.()
    }
    texts = () => this.chat.message.map(({ data }) => data)
}
