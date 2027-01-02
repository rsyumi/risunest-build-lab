import { holdPatchedRows } from '../plugins/conversationPatchAccess'
import { isTurnStart, planConversationPatch, prepareConversationPatchCommit } from '../plugins/conversationPatch'
import type { Message } from '../storage/database.svelte'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import { assertPinnedRevision } from '../storage/persistentRecordIterator'
import type { ScopedRevisionReader } from '../storage/storeSelectors'
import type { MessageTextEdit } from './messageTextEdits'

const PAGE = 32

type Runtime = Pick<PersistentDataRuntime, 'captureSelectedConversationAuthority' | 'commitPreparedUnitIntent'>

/** The rows of a stored chat at one revision, read in small pages as they are needed. */
function storedRows(reader: ScopedRevisionReader, characterId: string, conversationId: string, totalMessages: number) {
    const loaded = new Map<number, Message>()
    return {
        totalMessages,
        loaded: (index: number) => loaded.get(index)!,
        async at(index: number): Promise<Message | undefined> {
            if (index >= totalMessages || loaded.has(index)) return loaded.get(index)
            const page = await reader.readConversationWindow({ characterId, conversationId, startIndex: index - index % PAGE, limit: PAGE })
            if (!page) return undefined
            assertPinnedRevision(reader.revision, page.revision, 'Chat search rows')
            page.value.messages.forEach((message, offset) => loaded.set(page.value.startIndex + offset, message))
            return loaded.get(index)
        },
        async firstWithId(anchorMessageId: string): Promise<number | undefined> {
            const match = await reader.readConversationWindow({ characterId, conversationId, anchorMessageId, anchorOccurrence: 'first', before: 0, after: 0 })
            if (match) assertPinnedRevision(reader.revision, match.revision, 'Chat search message')
            return match?.value.startIndex
        },
    }
}

/** Where the message of each edit is now. Null for one that is gone, or holds another text. */
async function locate(rows: ReturnType<typeof storedRows>, edits: readonly MessageTextEdit[]): Promise<(number | null)[]> {
    const taken = new Set<number>()
    // Rows added or removed before the messages move all of them by as much.
    let moved = 0
    const places: (number | null)[] = []
    for (const edit of edits) {
        const holds = async (index: number) => {
            const message = index < 0 ? undefined : await rows.at(index)
            return !!message && (message.chatId ?? undefined) === (edit.chatId ?? undefined) && message.data === edit.before
        }
        let index: number | undefined = edit.index
        if (!await holds(index)) {
            index = !edit.chatId ? undefined : await holds(edit.index + moved) ? edit.index + moved : await rows.firstWithId(edit.chatId)
            if (index !== undefined && !await holds(index)) index = undefined
            if (index !== undefined) moved = index - edit.index
        }
        const place = index === undefined || taken.has(index) ? null : index
        if (place !== null) taken.add(place)
        places.push(place)
    }
    return places
}

/**
 * Writes the edits to the open chat in the store, as one change, when only a part of it is in memory. Returns the place
 * of the message each one was written to, or null for an edit left out because its message changed since.
 * Writes nothing and returns null when the chat changed meanwhile.
 */
export async function storeMessageTextEdits(
    runtime: Runtime,
    edits: readonly MessageTextEdit[],
    mayWrite: () => boolean,
): Promise<readonly (number | null)[] | null> {
    const open = runtime.captureSelectedConversationAuthority()
    if (!open?.overlay) return null
    const { characterId, conversationId, sessionToken } = open
    const held = holdPatchedRows(open.overlay)
    let places: (number | null)[] | null = null
    await runtime.commitPreparedUnitIntent('chat-search-replace', async reader => {
        held.release()
        places = null
        const current = () => {
            const now = runtime.captureSelectedConversationAuthority()
            return mayWrite() && now?.sessionToken === sessionToken && now.storeRevision === reader.revision &&
                now.sessionVersion === now.persistedSessionVersion ? now : null
        }
        const now = current()
        if (!now) return null
        const rows = storedRows(reader, characterId, conversationId, now.totalMessages)
        const located = await locate(rows, edits)
        let turnEnd = 0
        for (const index of located.filter(place => place !== null).sort((left, right) => left - right)) {
            if (index < turnEnd) continue
            for (turnEnd = index + 1; turnEnd < rows.totalMessages; turnEnd++) {
                const next = await rows.at(turnEnd)
                if (!next || isTurnStart(next)) break
            }
        }
        if (!current()) return null
        const request = {
            characterId, conversationId, mutationId: '', chatVariables: [],
            messages: edits.flatMap(({ after }, position) => {
                const index = located[position]
                return index === null ? [] : [{ index, messageId: rows.loaded(index).chatId || null, set: { data: after } }]
            }),
        }
        const planned = planConversationPatch(request, {
            totalMessages: rows.totalMessages, message: rows.loaded, uniqueMessageIndex: () => undefined, scriptstate: undefined,
        })
        places = located
        if (planned.kind === 'conflict' || !planned.runs.length) return null
        held.hold(planned.runs, rows.loaded)
        return prepareConversationPatchCommit(request, planned)
    }, undefined, held).finally(held.release)
    return places
}
