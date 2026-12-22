import type { NativeDisplayRunner } from '../parser/nativeDisplayRender'
import { ConversationSessionInactiveError, type ActiveConversationSession } from '../storage/activeConversationSession'
import type { Chat, Database, Message } from '../storage/database.svelte'
import { getPersistentDataRuntime } from '../storage/persistentDataRuntime.svelte'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import type { ConversationCommitObserver } from './conversationOperationContext'
import { isNativeSendReserved, nativeSendReleased } from './generationState'
import { findActiveHistoryWindow, getHistoryMessage } from './historyWindowIndex'
import { writeHistoryWindowMessage } from './historyWindowWrite'
import { createScriptConversationAccess } from './scriptConversationAccess'

// The text an `@@inject` rule of a display pass leaves for the row it shows. Writing it displays the row again.

export interface DisplayOwner {
    chat: Chat
    database: Database
    session: ActiveConversationSession | null
    selectedCharacterId: string
}

type RowText = Pick<Message, 'chatId' | 'data'>
/** The row a pass displays, with the ID and text it had then. */
export type DisplayedRow = Pick<NativeDisplayRunner, 'characterId' | 'conversationId' | 'index'> & { message?: RowText }

/** How many passes in a row may change one message. A rule whose text differs on every pass would never come to rest. */
const REWRITES = 10
const REMEMBERED_ROWS = 256
/** The rows whose text a pass wrote, with the number of passes that led to it. */
const rewritten = new Map<string, { text: string, passes: number }>()
/** Per conversation, the last write of each row that waits for the end of a native send. */
const waiting = new Map<string, Map<string, () => Promise<unknown>>>()

const inNativeSend = ({ characterId, conversationId }: DisplayedRow) => isNativeSendReserved(characterId, conversationId)
    || getPersistentDataRuntime().getNativeGenerationGuards().some(entry =>
        entry.characterId === characterId && entry.conversationId === conversationId)

const conversationKey = ({ characterId, conversationId }: DisplayedRow) => JSON.stringify([characterId, conversationId])
const rowKey = (row: DisplayedRow) => JSON.stringify([row.characterId, row.conversationId, row.message?.chatId ?? row.index])

/** A message edit ends a native send of its conversation, so the edit of a pass waits for the send. */
function waitForNativeSend(owner: () => DisplayOwner, row: DisplayedRow, data: string): boolean {
    if (!inNativeSend(row)) return false
    const conversation = conversationKey(row)
    let rows = waiting.get(conversation)
    if (!rows) {
        waiting.set(conversation, rows = new Map())
        void writeAfterNativeSend(row, conversation)
    }
    rows.set(rowKey(row), () => editDisplayRow(owner, row, data))
    return true
}

async function writeAfterNativeSend(target: DisplayedRow, conversation: string): Promise<void> {
    let released = true
    while (released && inNativeSend(target)) {
        await nativeSendReleased(target.characterId, target.conversationId)
        // A fenced send loads the conversation anew, which displays its rows again.
        released = await getPersistentDataRuntime().waitForNativeGenerationTarget(target) === 'released'
    }
    const writes = released ? [...waiting.get(conversation)!.values()] : []
    waiting.delete(conversation)
    for (const write of writes) {
        try { await write() }
        catch (error) { if (!(error instanceof ConversationSessionInactiveError)) console.error(error) }
    }
}

/** Whether a pass may write `data` over the row it shows now. A write that has to wait runs later on its own. */
export function admitDisplayEdit(owner: () => DisplayOwner, row: DisplayedRow & { message: RowText }, data: string): boolean {
    const key = rowKey(row)
    waiting.get(conversationKey(row))?.delete(key)
    const last = rewritten.get(key)
    if (row.message.data === data) {
        rewritten.delete(key)
        return false
    }
    const passes = last?.text === row.message.data ? last.passes : 0
    if (passes >= REWRITES || waitForNativeSend(owner, row, data)) return false
    rewritten.delete(key)
    rewritten.set(key, { text: data, passes: passes + 1 })
    if (rewritten.size > REMEMBERED_ROWS) rewritten.delete(rewritten.keys().next().value!)
    return true
}

interface DisplayEditOptions { signal?: AbortSignal, onConversationCommit?: ConversationCommitObserver }

/**
 * Writes the text over the row, unless the row has changed since the pass began. The pass shows what its rules leave
 * even when the write fails, which returns false. Only a chat that was left ends it, which makes `owner` throw.
 */
export async function editDisplayRow(
    owner: () => DisplayOwner, target: DisplayedRow, data: string, options: DisplayEditOptions = {},
): Promise<boolean> {
    const opened = owner()
    try {
        await writeDisplayRow(owner, opened, target, data, options)
        return true
    } catch (error) {
        owner()
        console.error(error)
        return false
    }
}

async function writeDisplayRow(
    owner: () => DisplayOwner, { chat, database, session, selectedCharacterId }: DisplayOwner,
    target: DisplayedRow, data: string, { signal, onConversationCommit }: DisplayEditOptions,
): Promise<void> {
    const { index, message } = target
    const shown = (row: Readonly<Message> | undefined): row is Message =>
        !!row && (!message || (row.chatId === message.chatId && row.data === message.data))
    const displayed = ({ chatId, data }: Readonly<Message>) => ({
        characterId: target.characterId, conversationId: target.conversationId, index, message: { chatId, data },
    })
    const admits = (row: Readonly<Message>) => admitDisplayEdit(owner, displayed(row), data)
    if (session) {
        const row = getHistoryMessage(chat, index)
        if (!shown(row) || !admits(row)) return
        const access = createScriptConversationAccess(chat, database, { origin: 'display', onCommitted: onConversationCommit })
        if (!access) throw new ConversationSessionInactiveError()
        access.editMessage(index, (row) => { row.data = data })
        access.commit()
        return
    }
    const window = findActiveHistoryWindow(selectedCharacterId, chat.id)
    if (window && index >= window.absoluteStartIndex) {
        const row = window.chat.message[index - window.absoluteStartIndex]
        if (!shown(row) || !admits(row)) return
        if (!writeHistoryWindowMessage(window, index, (row) => ({ ...row, data }))) throw new ConversationSessionInactiveError()
        return
    }
    if (!isMetadataOnlySelectedConversation(chat)) {
        const row = getHistoryMessage(chat, index)
        if (shown(row) && admits(row)) row.data = data
        return
    }
    const runtime = getPersistentDataRuntime()
    const conversation = runtime.captureSelectedConversationTarget()
    const row = runtime.getActiveConversationViewportSource()?.snapshot().rowAt(index)?.message ?? message as Message | undefined
    if (!conversation || !shown(row) || !admits(row)) return
    const controller = await runtime.captureWindowedMessageMutation(conversation, index, row)
    try {
        // The row can change while it is read, and a send can begin.
        const held = controller?.chat.message[0]
        if (!held || held.data !== row.data || signal?.aborted || waitForNativeSend(owner, displayed(row), data)) return
        controller.bindTarget?.(0)?.replace({ ...held, data })
    } finally {
        controller?.release()
    }
}
