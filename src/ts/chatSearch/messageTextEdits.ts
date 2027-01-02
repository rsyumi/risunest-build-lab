import { planLiveConversationPatch } from '../plugins/conversationPatch'
import { replaceArrayRange } from '../arrayRange'
import type { Chat, Message } from '../storage/database.svelte'
import { captureConversationMetadata, type ActiveConversationSession } from '../storage/activeConversationSession'

/** A new text for a message that holds `before`. */
export interface MessageTextEdit {
    readonly index: number
    readonly chatId?: string
    readonly before: string
    readonly after: string
}

/** Where the message of an edit is now. Null when it is gone, or holds another text. */
function locate(messages: readonly Message[], edit: MessageTextEdit): number | null {
    const holds = (index: number) => {
        const message = messages[index]
        return !!message && (message.chatId ?? undefined) === (edit.chatId ?? undefined) && message.data === edit.before
    }
    if (holds(edit.index)) return edit.index
    if (!edit.chatId) return null
    const moved = messages.findIndex(message => message.chatId === edit.chatId)
    return moved >= 0 && holds(moved) ? moved : null
}

/**
 * Writes the edits as one change, each as an edit by hand would be written. Returns the place of the message each one
 * was written to, or null for an edit left out because its message changed since.
 */
export function applyMessageTextEdits(
    characterId: string,
    conversation: Chat,
    session: ActiveConversationSession | null,
    edits: readonly MessageTextEdit[],
): (number | null)[] {
    const messages = session ? session.materializeCompatibilityArray() : conversation.message
    const taken = new Set<number>()
    const places = edits.map(edit => {
        const index = locate(messages, edit)
        if (index === null || taken.has(index)) return null
        taken.add(index)
        return index
    })
    if (!taken.size) return places
    const planned = planLiveConversationPatch({
        characterId,
        conversationId: conversation.id ?? '',
        mutationId: '',
        messages: edits.flatMap(({ after }, position) => {
            const index = places[position]
            return index === null ? [] : [{ index, messageId: messages[index].chatId || null, set: { data: after } }]
        }),
        chatVariables: [],
    }, messages, undefined)
    if (planned.kind === 'conflict') return edits.map(() => null)
    if (!session) {
        for (const run of planned.runs) replaceArrayRange(conversation.message, run.start, run.messages.length, run.messages)
        return places
    }
    const metadata = captureConversationMetadata(conversation)
    session.applyOperation({
        expectedVersion: session.version,
        expectedMetadata: metadata,
        metadata,
        ranges: planned.runs.map(run => ({
            position: session.positionAt(run.start),
            deleteCount: run.messages.length,
            messages: run.messages,
        })),
    })
    return places
}
