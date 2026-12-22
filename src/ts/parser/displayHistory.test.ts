import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { CbsHistoryDependencies } from '../cbsHistoryAccess'
import { EditableViewportFixture } from '../conversationViewportSource.testSupport'
import { ActiveConversationSession } from '../storage/activeConversationSession'
import type { Chat, Message } from '../storage/database.svelte'
import type { WindowedConversationPersistenceAuthority } from '../storage/saveCoordinator'
import { openDisplayHistory, type DisplayHistoryStore } from './displayHistory'

const app = {
    authority: null as null | (() => WindowedConversationPersistenceAuthority),
    session: null as ActiveConversationSession | null,
    /** The revision whose records match the screen, or null while they are behind. */
    recordRevision: 4 as number | null,
    save: async () => {},
}
const store: DisplayHistoryStore = {
    flushPendingDataLocally: () => app.save(),
    getActiveConversationSession: () => app.session,
    captureSelectedConversationAuthority: () => app.authority?.() ?? null,
    peekDisplayRecordRevision: () => app.recordRevision,
}

const message = (index: number, data = `message-${index}`): Message => ({ role: index % 2 ? 'user' : 'char', data, chatId: `message-${index}` })
const stored = Array.from({ length: 6 }, (_, index) => message(index))

/** A conversation of which the page holds only some rows. */
async function openWindowed() {
    const source = new EditableViewportFixture({
        reader: { readConversationWindow: async ({ characterId, conversationId, startIndex, limit }) => {
            const messages = stored.slice(startIndex, startIndex + limit)
            return { revision: 4, value: { characterId, conversationId, startIndex, endIndex: startIndex + messages.length,
                totalMessages: stored.length, messages, hasMoreBefore: startIndex > 0, hasMoreAfter: startIndex + messages.length < stored.length } }
        } },
        characterId: 'character', conversationId: 'conversation', revision: 4, totalMessages: stored.length, rowBudget: 64,
    })
    await source.ensureRange({ startIndex: 0, limit: stored.length, reason: 'viewport' })
    app.authority = () => ({
        kind: 'windowed', characterId: 'character', conversationId: 'conversation', sessionToken: 'session' as never, storeRevision: 4,
        persistedSessionVersion: 0, sessionVersion: source.edits.version, totalMessages: source.edits.count, overlay: source.edits,
    } satisfies WindowedConversationPersistenceAuthority)
    return source
}

function openComplete() {
    const chat = { id: 'conversation', message: structuredClone(stored) } as Chat
    const session = new ActiveConversationSession({ characterId: 'character', conversationId: 'conversation', conversation: chat, storeRevision: 4 })
    app.session = session
    return session
}

beforeEach(() => {
    app.authority = null
    app.session = null
    app.recordRevision = 4
    app.save = async () => {}
})
afterEach(() => { vi.useRealTimers() })

it('names the saved messages by revision and carries only the rows that are not saved yet', async () => {
    const source = await openWindowed()
    const history = () => openDisplayHistory(store, 'character', 'conversation').capture()?.history
    expect(history()).toEqual({ revision: 4, totalMessages: 6, edits: [] })
    source.applyOptimisticRange(2, 1, [message(2, 'edited')])
    source.applyOptimisticRange(6, 0, [message(6, 'new')])
    expect(history()).toEqual({ revision: 4, totalMessages: 7, edits: [
        { start: 6, deleteCount: 0, messages: [message(6, 'new')] }, { start: 2, deleteCount: 1, messages: [message(2, 'edited')] },
    ] })

    app.authority = null
    const session = openComplete()
    expect(history()).toEqual({ revision: 4, totalMessages: 6, edits: [] })
    session.edit(session.locate(2), message(2, 'edited'))
    expect(history()).toEqual({ revision: 4, totalMessages: 6, edits: [{ start: 2, deleteCount: 1, messages: [message(2, 'edited')] }] })
    session.acknowledgePersisted(session.sessionToken, session.version, 5)
    app.recordRevision = 5
    expect(history()).toEqual({ revision: 5, totalMessages: 6, edits: [] })
})

it('waits for the save while the records are behind the screen', async () => {
    const session = openComplete()
    app.recordRevision = null
    app.save = async () => {
        session.advanceStoreRevision(5)
        app.recordRevision = 5
    }
    const source = openDisplayHistory(store, 'character', 'conversation')
    expect(source.capture()).toBeNull()
    expect((await source.settle())?.history).toEqual({ revision: 5, totalMessages: 6, edits: [] })
})

it('shows what the store has when a save does not finish, and asks for the row again once it does', async () => {
    vi.useFakeTimers()
    const session = openComplete()
    session.edit(session.locate(1), message(1, 'edited'))
    app.recordRevision = null
    let saved!: () => void
    const pending = new Promise<void>(resolve => { saved = resolve })
    app.save = () => pending
    const onStale = vi.fn()
    const settled = openDisplayHistory(store, 'character', 'conversation', { onStale }).settle()
    await vi.advanceTimersByTimeAsync(10_000)
    expect((await settled)?.history).toEqual({ revision: 4, totalMessages: 6, edits: [{ start: 1, deleteCount: 1, messages: [message(1, 'edited')] }] })
    expect(onStale).not.toHaveBeenCalled()
    saved()
    await vi.advanceTimersByTimeAsync(0)
    expect(onStale).toHaveBeenCalledOnce()
})

it('gives up without waiting for the save when another conversation opens or the row is cancelled', async () => {
    vi.useFakeTimers()
    app.recordRevision = null
    const source = openDisplayHistory(store, 'character', 'conversation')
    /** How the wait ended within a second, or undefined while it goes on. */
    const ended = async (signal?: AbortSignal) => {
        const end = vi.fn()
        void source.settle(signal).then(end, end)
        await vi.advanceTimersByTimeAsync(1_000)
        return end.mock.calls[0]?.[0]
    }
    openComplete()
    app.save = async () => {
        app.session = null
        throw new Error('The save failed')
    }
    expect(await ended()).toBeNull()

    openComplete()
    const controller = new AbortController()
    app.save = () => {
        controller.abort()
        return new Promise(() => {})
    }
    expect(await ended(controller.signal)).toMatchObject({ name: 'AbortError' })
})

it('asks for the row again only when a message its pass read changed meanwhile', async () => {
    const source = await openWindowed()
    const pass = () => {
        const dependencies = new CbsHistoryDependencies()
        const onStale = vi.fn()
        const captured = openDisplayHistory(store, 'character', 'conversation', { dependencies, onStale, snapshot: () => source.snapshot() }).capture()!
        return { dependencies, onStale, captured }
    }
    const [reader, other, whole] = [pass(), pass(), pass()]
    source.applyOptimisticRange(2, 1, [message(2, 'edited')])
    reader.captured.read({ rows: [[1, 3]] })
    other.captured.read({ rows: [[4, 5]] })
    whole.captured.read({ all: true })
    expect(reader.onStale).toHaveBeenCalledOnce()
    expect(other.onStale).not.toHaveBeenCalled()
    expect(whole.onStale).toHaveBeenCalledOnce()
})
