import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { flushSync } from 'svelte'
import { EditableViewportFixture } from 'src/ts/conversationViewportSource.testSupport'
import { doingChat } from 'src/ts/process/generationState'
import type { Message } from 'src/ts/storage/database.svelte'
import { RevisionConflictError, type ConversationWindowQuery } from 'src/ts/storage/persistentDataStore'
import { createEditorHistory } from './editorHistory.svelte'

const characterId = 'synthetic-character'
const conversationId = 'synthetic-chat'
const rows: Message[] = [
    { role: 'user', data: 'First' }, { role: 'char', data: 'Second' }, { role: 'user', data: 'Third' },
]
const mocks = vi.hoisted(() => ({ runtime: undefined as unknown }))
vi.mock('src/ts/storage/persistentDataRuntime.svelte', () => ({ getPersistentDataRuntime: () => mocks.runtime }))

let revision: number
let fail: Error | undefined
let source: EditableViewportFixture
let sourceListener = () => {}
let stop = () => {}

const readConversationWindow = async ({ startIndex, limit }: ConversationWindowQuery) => ({
    revision,
    value: {
        characterId, conversationId, startIndex, endIndex: startIndex + limit,
        totalMessages: rows.length, messages: rows.slice(startIndex, startIndex + limit),
    },
})
const acquireRevision = vi.fn(async (expected: number) => {
    if (fail) throw fail
    if (expected !== revision) throw new RevisionConflictError(expected, revision)
    return { revision, readConversationWindow, release: async () => {} }
})

beforeEach(() => {
    revision = 1
    fail = undefined
    acquireRevision.mockClear()
    source = new EditableViewportFixture({
        reader: { readConversationWindow } as never, characterId, conversationId, revision, totalMessages: rows.length, rowBudget: 8,
    })
    mocks.runtime = {
        store: { acquireRevision },
        captureSelectedConversationAuthority: () => ({
            characterId, conversationId, storeRevision: source.snapshot().storeRevision, totalMessages: rows.length,
        }),
        getActiveConversationViewportSource: () => source,
        subscribeActiveConversationViewportSource: (listener: () => void) => {
            sourceListener = listener
            return () => {}
        },
    }
})
afterEach(() => {
    stop()
    doingChat.set(false)
    vi.restoreAllMocks()
})

function openEditor() {
    let history!: ReturnType<typeof createEditorHistory>
    stop = $effect.root(() => {
        history = createEditorHistory(() => ({
            characterId, conversationId,
            plan: { requiresFullHistory: false, absoluteMessageIndices: [], reasons: [], requirements: ['tail'] },
        }))
    })
    flushSync()
    return { history, latest: () => history.access?.row(rows.length - 1)?.data }
}
async function editLatest(data: string) {
    await source.ensureRange({ startIndex: 2, limit: 1, signal: new AbortController().signal })
    source.applyOptimisticRange(2, 1, [{ role: 'user', data }])
    flushSync()
}

it.each(['before', 'after'] as const)('reads the messages when a save is announced %s its read conflicts', async (order) => {
    revision = 2
    const announce = () => {
        source.advanceUnchangedRevision(2)
        sourceListener()
        flushSync()
    }
    const { latest } = openEditor()
    if (order === 'before') announce()
    else {
        await vi.waitFor(async () => { await expect(acquireRevision.mock.results[0].value).rejects.toThrow(RevisionConflictError) })
        await Promise.resolve()
        announce()
    }
    await vi.waitFor(() => expect(latest()).toBe('Third'))
})

it('keeps its messages across saves and reads them again when one of them changes', async () => {
    const { history, latest } = openEditor()
    expect(history.pending).toBe(true)
    await vi.waitFor(() => expect(latest()).toBe('Third'))
    revision = 2
    source.advanceUnchangedRevision(2)
    sourceListener()
    flushSync()
    expect(acquireRevision).toHaveBeenCalledTimes(1)
    await editLatest('Edited')
    await vi.waitFor(() => expect(latest()).toBe('Edited'))
})

it('reads a message that a response rewrites once the response is finished', async () => {
    const { latest } = openEditor()
    await vi.waitFor(() => expect(latest()).toBe('Third'))
    doingChat.set(true)
    await editLatest('Partial')
    await editLatest('Partial response')
    expect(acquireRevision).toHaveBeenCalledTimes(1)
    doingChat.set(false)
    flushSync()
    await vi.waitFor(() => expect(latest()).toBe('Partial response'))
})

it('reports a failed read and reads again on retry', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {})
    fail = new Error('Synthetic read failure')
    const { history, latest } = openEditor()
    await vi.waitFor(() => expect(history.failed).toBe(true))
    expect(history.pending).toBe(true)
    fail = undefined
    history.retry()
    flushSync()
    await vi.waitFor(() => expect(latest()).toBe('Third'))
    expect(history.failed).toBe(false)
})
