import { queryObjects } from 'node:v8'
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
    /** Whether the save worked. Rejects while it must not run. */
    save: async (): Promise<boolean> => true,
}
const store: DisplayHistoryStore = {
    flushPendingDataLocallyForCheckpoint: () => app.save(),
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
    app.save = async () => true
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

it.each(['complete', 'windowed'] as const)('shares one copy of the unsaved messages of a %s conversation between its rows, and keeps it no longer than they read it', async (mode) => {
    const windowed = mode === 'windowed' ? await openWindowed() : null, session = windowed ? null : openComplete()
    const history = () => openDisplayHistory(store, 'character', 'conversation').capture()!.history
    const drawn = () => {
        if (session) session.edit(session.locate(0), message(0, 'edited'))
        else windowed!.applyOptimisticRange(0, 1, [message(0, 'edited')])
        const shown = history()
        expect(shown.edits).toHaveLength(1)
        expect(history()).toBe(shown)
        return new WeakRef(shown)
    }
    const shown = drawn()
    session?.acknowledgePersisted(session.sessionToken, session.version, 5)
    // No row is drawn after the save.
    await vi.waitFor(() => {
        // Collects garbage first.
        queryObjects(Object, { format: 'count' })
        expect(shown.deref() === undefined).toBe(true)
    }, { timeout: 3000, interval: 50 })
})

it('waits for the save while the records are behind the screen', async () => {
    const session = openComplete()
    app.recordRevision = null
    app.save = async () => {
        session.advanceStoreRevision(5)
        app.recordRevision = 5
        return true
    }
    const source = openDisplayHistory(store, 'character', 'conversation')
    expect(source.capture()).toBeNull()
    expect((await source.settle())?.history).toEqual({ revision: 5, totalMessages: 6, edits: [] })
})

it.each([
    ['fails', 0, async () => false], ['does not end', 5_000, () => new Promise<boolean>(() => {})],
    ['cannot run', 5_000, async () => { throw new Error('Fenced') }],
])('shows all rows as the store has them after one wait when a save %s, and asks for them again once it lands', async (_how, waited, save) => {
    vi.useFakeTimers()
    const session = openComplete()
    session.edit(session.locate(1), message(1, 'edited'))
    app.recordRevision = null
    app.save = save
    const rendered: string[] = []
    const display = (name: string, signal?: AbortSignal) => {
        const shown = vi.fn()
        void openDisplayHistory(store, 'character', 'conversation', { onStale: () => { rendered.push(name) } }).settle(signal).then(shown, shown)
        return () => shown.mock.calls[0]?.[0]?.history
    }
    const left = new AbortController()
    const rows = [display('first'), display('second'), display('left', left.signal)]
    if (waited) {
        await vi.advanceTimersByTimeAsync(waited - 100)
        expect(rows.map(row => row())).toEqual([undefined, undefined, undefined])
    }
    // Rows wait for their turn, and this one comes at the end of the save's time.
    rows.push(display('third'))
    await vi.advanceTimersByTimeAsync(waited && 100)
    rows.push(display('later'))
    await vi.advanceTimersByTimeAsync(0)
    const history = { revision: 4, totalMessages: 6, edits: [{ start: 1, deleteCount: 1, messages: [message(1, 'edited')] }] }
    expect(rows.map(row => row())).toEqual(rows.map(() => history))
    left.abort()
    await vi.advanceTimersByTimeAsync(10_000)
    expect(rendered).toEqual([])
    app.recordRevision = 4
    await vi.advanceTimersByTimeAsync(1_000)
    expect(rendered).toEqual(['first', 'second', 'third', 'later'])
    // The next change has a save of its own to wait for.
    app.recordRevision = null
    app.save = async () => { app.recordRevision = 4; return true }
    const next = display('next')
    await vi.advanceTimersByTimeAsync(0)
    expect(next()).toEqual(history)
    await vi.advanceTimersByTimeAsync(10_000)
    expect(rendered).toHaveLength(4)
})

it('waits for the save of a change again once a save has worked after a failure', async () => {
    vi.useFakeTimers()
    const session = openComplete()
    app.recordRevision = null
    app.save = async () => false
    const settle = async () => (await openDisplayHistory(store, 'character', 'conversation').settle())?.history
    expect(await settle()).toEqual({ revision: 4, totalMessages: 6, edits: [] })
    session.advanceStoreRevision(5)
    app.save = async () => {
        session.advanceStoreRevision(6)
        app.recordRevision = 6
        return true
    }
    expect(await settle()).toEqual({ revision: 6, totalMessages: 6, edits: [] })
    // The late save counts as landed from here on.
    await vi.advanceTimersByTimeAsync(1_000)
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

async function collected(shown: WeakRef<object>) {
    await vi.waitFor(() => {
        queryObjects(Object, { format: 'count' })
        expect(shown.deref() === undefined).toBe(true)
    }, { timeout: 3000, interval: 20 })
}

it.each(['complete', 'windowed'] as const)('PROBE4 same edits after the copy is gone: %s', async (mode) => {
    const windowed = mode === 'windowed' ? await openWindowed() : null, session = windowed ? null : openComplete()
    if (session) session.edit(session.locate(0), message(0, 'edited'))
    else windowed!.applyOptimisticRange(0, 1, [message(0, 'edited')])
    const take = () => openDisplayHistory(store, 'character', 'conversation').capture()!.history
    const first = () => { const taken = take(); return { copy: JSON.stringify(taken), ref: new WeakRef(taken) } }
    const { copy, ref } = first()
    await collected(ref)
    expect(JSON.stringify(take())).toBe(copy)
    expect(copy).toContain('edited')
})

it('PROBE4 a save that fails keeps the edit after a collection, and a second edit joins it', async () => {
    const session = openComplete()
    session.edit(session.locate(1), message(1, 'first edit'))
    app.recordRevision = null
    app.save = async () => false
    const settle = async () => { const shown = (await openDisplayHistory(store, 'character', 'conversation', { onStale() {} }).settle())!.history
        return { copy: JSON.stringify(shown), ref: new WeakRef(shown) } }
    const one = await settle()
    expect(one.copy).toContain('first edit')
    await collected(one.ref)
    expect((await settle()).copy).toBe(one.copy)
    session.edit(session.locate(2), message(2, 'second edit'))
    const two = await settle()
    expect(two.copy).toContain('first edit')
    expect(two.copy).toContain('second edit')
    app.recordRevision = 4
    await new Promise(resolve => setTimeout(resolve, 700))
})

it('PROBE4 a save overtaken by a second edit leaves only the second one unsaved', async () => {
    const session = openComplete()
    const take = () => { const shown = openDisplayHistory(store, 'character', 'conversation').capture()!.history
        return { copy: JSON.stringify(shown), value: JSON.parse(JSON.stringify(shown)), ref: new WeakRef(shown) } }
    session.edit(session.locate(1), message(1, 'first edit'))
    const version = session.version, one = take()
    session.edit(session.locate(2), message(2, 'second edit'))
    const two = take()
    expect(two.copy).toContain('first edit')
    expect(two.copy).toContain('second edit')
    await collected(one.ref)
    await collected(two.ref)
    session.acknowledgePersisted(session.sessionToken, version, 5)
    app.recordRevision = 5
    expect(take().value).toEqual({ revision: 5, totalMessages: 6, edits: [{ start: 2, deleteCount: 1, messages: [message(2, 'second edit')] }] })
})

it('PROBE4 cost of one copy of 1,999 unsaved messages', () => {
    const chat = { id: 'conversation', message: Array.from({ length: 2000 }, (_, i) => message(i, `${i} ${'x'.repeat(1000)}`)) } as Chat
    const session = new ActiveConversationSession({ characterId: 'character', conversationId: 'conversation', conversation: chat, storeRevision: 4 })
    app.session = session
    session.replaceRange(session.positionAt(0), 2000, chat.message.slice(0, 1999))
    const times: number[] = []
    for (let i = 0; i < 9; i++) {
        const start = performance.now()
        const edits = session.pendingMutations
        times.push(performance.now() - start)
        expect(edits.reduce((sum, edit) => sum + edit.messages.length, 0)).toBeGreaterThan(0)
    }
    console.log(`PROBE COST rows ${session.pendingMutations.reduce((sum, edit) => sum + edit.messages.length, 0)} median ${times.sort((a, b) => a - b)[4].toFixed(1)} ms`)
})
