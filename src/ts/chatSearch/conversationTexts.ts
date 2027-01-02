import type { Message } from '../storage/database.svelte'
import { FIRST_MESSAGE_INDEX, type MessageText } from './matches'

/** The messages of the open chat as they are now, including changes that are not saved yet. */
export interface ConversationReader {
    /** Changes whenever a message may have changed. */
    readonly version: string
    readonly totalMessages: number
    readonly firstMessage: string | null
    read(startIndex: number, limit: number): Promise<readonly Readonly<Message>[]>
}

const FIRST_PAGE = 64
const LARGEST_PAGE = 512

/** The texts of a chat, read page by page from its newest message. Only what the search needs is kept. */
export class ConversationTexts {
    /** Newest first; the first message is last. */
    readonly messages: MessageText[] = []
    private next: number
    private page = FIRST_PAGE
    private done = false
    private flight: Promise<void> | null = null

    constructor(private readonly reader: ConversationReader) {
        this.next = reader.totalMessages
        if (this.next === 0) this.finish()
    }

    get version(): string {
        return this.reader.version
    }

    get complete(): boolean {
        return this.done
    }

    /** Reads the next page. Searches that run at the same time share it. */
    more(): Promise<void> {
        if (this.done) return Promise.resolve()
        return this.flight ??= this.load().finally(() => { this.flight = null })
    }

    private async load(): Promise<void> {
        const start = Math.max(0, this.next - this.page)
        const messages = await this.reader.read(start, this.next - start)
        if (messages.length !== this.next - start) throw new DOMException('The chat changed while it was read', 'AbortError')
        for (let offset = messages.length - 1; offset >= 0; offset--) {
            const { chatId, role, data } = messages[offset]
            this.messages.push({ index: start + offset, chatId, role, data: data ?? '' })
        }
        this.next = start
        this.page = Math.min(LARGEST_PAGE, this.page * 2)
        if (start === 0) this.finish()
    }

    private finish(): void {
        const { firstMessage } = this.reader
        if (firstMessage) this.messages.push({ index: FIRST_MESSAGE_INDEX, role: 'char', data: firstMessage })
        this.done = true
    }
}
