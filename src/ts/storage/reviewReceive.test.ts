// Throwaway: what is left when this device and another one change the same chat, printed for a comparison of two lines.
import { appendFileSync } from 'node:fs'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
vi.mock('../process/index.svelte', () => ({ notifyGenerationCompletion: vi.fn(async () => {}) }))
vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
import { selectedCharID } from '../stores.svelte'
import type { Chat, Database, Message } from './database.svelte'
import { getDatabase, normalizeDatabaseDefaults, setDatabaseLite } from './database.svelte'
import { IndexedDbPersistentDataStore } from './indexedDbPersistentDataStore'
import { SqlitePersistentDataStore } from './sqlitePersistentDataStore'
import type { PersistentDataStore } from './persistentDataStore'
import { createPersistentDataRuntime } from './persistentDataRuntime'
import { createProductionStateAdapter } from './persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from './workingSetCatalog'
import { workingSetResidency } from './workingSetResidency'

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const support = import.meta.glob('./nativeReceive.testSupport.ts') as Record<string, () => Promise<any>>
const disposers: (() => void)[] = []
afterEach(() => {
    for (const dispose of disposers.splice(0)) dispose()
    vi.unstubAllGlobals()
    workingSetResidency.clear()
    workingSetResidency.setEvictionAllowed(true)
})

const row = (chatId: string | undefined, data = `${chatId}`): Message => ({ role: 'char', data, ...(chatId ? { chatId } : {}) })
const base = () => ['m1', 'm2', 'm3', 'm4'].map(id => row(id))
const long = () => Array.from({ length: 400 }, (_, index) => row(`r${index}`))
type Op = [start: number, deleteCount: number, messages: Message[]]
const put = (rows: Message[], [start, count, messages]: Op) => { rows.splice(start, count, ...structuredClone(messages)) }
const SCENARIOS: { name: string; rows?: () => Message[]; here: Op[]; there: Op[] }[] = [
    { name: 'same row edited', here: [[1, 1, [row('m2', 'here')]]], there: [[1, 1, [row('m2', 'there')]]] },
    { name: 'edited here, removed there', here: [[1, 1, [row('m2', 'here')]]], there: [[1, 1, []]] },
    { name: 'last row edited here, removed there', here: [[3, 1, [row('m4', 'here')]]], there: [[3, 1, []]] },
    { name: 'removed here, edited there', here: [[1, 1, []]], there: [[1, 1, [row('m2', 'there')]]] },
    { name: 'edited here, neighbour removed there', here: [[1, 1, [row('m2', 'here')]]], there: [[2, 1, []]] },
    { name: 'edited here, added there', here: [[1, 1, [row('m2', 'here')]]], there: [[4, 0, [row('t1')]]] },
    { name: 'added at the end on both', here: [[4, 0, [row('h1')]]], there: [[4, 0, [row('t1')]]] },
    { name: 'added here after a row removed there', here: [[2, 0, [row('h1')]]], there: [[1, 1, []]] },
    { name: 'added here after the last row, which is removed there', here: [[4, 0, [row('h1')]]], there: [[3, 1, []]] },
    { name: 'all below removed here, added there', here: [[2, 2, []]], there: [[4, 0, [row('t1')]]] },
    { name: 'added here, all below removed there', here: [[4, 0, [row('h1')]]], there: [[1, 3, []]] },
    { name: 'last row answered anew here, another edited there', here: [[3, 1, [row('m4b')]]], there: [[1, 1, [row('m2', 'there')]]] },
    { name: 'last row answered anew on both', here: [[3, 1, [row('m4h')]]], there: [[3, 1, [row('m4t')]]] },
    { name: 'two rows changed places here, edited there', here: [[1, 2, [row('m3'), row('m2')]]], there: [[1, 1, [row('m2', 'there')]]] },
    { name: 'two rows changed places there, edited here', here: [[1, 1, [row('m2', 'here')]]], there: [[1, 2, [row('m3'), row('m2')]]] },
    { name: 'repeated id, second edited here, added there', rows: () => [row('m1'), row('d', 'one'), row('d', 'two'), row('m4')],
        here: [[2, 1, [row('d', 'here')]]], there: [[4, 0, [row('t1')]]] },
    { name: 'repeated id, second edited here, first removed there', rows: () => [row('m1'), row('d', 'one'), row('d', 'two'), row('m4')],
        here: [[2, 1, [row('d', 'here')]]], there: [[1, 1, []]] },
    { name: 'repeated id, both sides', rows: () => [row('m1'), row('d', 'one'), row('d', 'two'), row('m4')],
        here: [[2, 1, [row('d', 'here')]]], there: [[1, 1, [row('d', 'there')]]] },
    { name: 'no ids, edited here, added there', rows: () => ['a', 'b', 'c'].map(text => row(undefined, text)),
        here: [[1, 1, [row(undefined, 'here')]]], there: [[3, 0, [row('t1')]]] },
    { name: 'long chat, edited near the end, added at the top there', rows: long, here: [[390, 1, [row('r390', 'here')]]], there: [[5, 0, [row('t1')]]] },
    { name: 'long chat, edited near the end, 100 removed at the top there', rows: long, here: [[390, 1, [row('r390', 'here')]]], there: [[5, 100, []]] },
    { name: 'long chat, added at the end, the same rows edited there', rows: long, here: [[400, 0, [row('h1')]]], there: [[380, 20, Array.from({ length: 20 }, (_, index) => row(`r${380 + index}`, 'there'))]] },
    { name: 'long chat, edited near the end, that row removed there', rows: long, here: [[390, 1, [row('r390', 'here')]]], there: [[390, 1, []]] },
]
const text = (rows: readonly Message[], shown: readonly Message[]) => {
    const known = new Set(shown.map(value => `${value.chatId}:${value.data}`))
    if (rows.length < 50) return rows.map(value => value.data === value.chatId ? value.data : `${value.chatId ?? '-'}=${value.data}`).join(' ')
    const changed = rows.flatMap((value, index) => known.has(`${value.chatId}:${value.data}`) ? [] : [`${index}:${value.chatId}=${value.data}`])
    return `${rows.length} rows, ${changed.length > 4 ? `${changed.slice(0, 2).join(' ')} ... ${changed.at(-1)}` : changed.join(' ')}`
}

describe('REVIEW both sides', () => {
    it.each([false, true].flatMap(windowed => SCENARIOS.map(scenario => ({ ...scenario, windowed }))))('$name (windowed=$windowed)', async ({ name, windowed, rows = base, here, there }) => {
        workingSetResidency.setEvictionAllowed(windowed)
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        const chat = (id: string, message: Message[]) => ({ id, name: id, note: '', localLore: [], message }) as unknown as Chat
        initial.characters = [{ type: 'character', chaId: 'c', name: 'c', chatPage: 0, chatFolders: [], globalLore: [], chats: [chat('k', rows()), chat('other', [row('n1')])] }] as unknown as Database['characters']
        const store = new IndexedDbPersistentDataStore(`review-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        store.readLibraryIdentity ??= async () => 'synthetic-library'
        setDatabaseLite(projectCompleteScalableWorkingSet(initial, 'c', (await store.readRoot()).revision, new Set(['c'])))
        selectedCharID.set(0)
        const errors: unknown[] = []
        const timers = new Set<ReturnType<typeof setTimeout>>()
        disposers.push(() => timers.forEach(clearTimeout))
        const runtime = createPersistentDataRuntime({
            store, state: createProductionStateAdapter(), prepareDatabase: async value => value,
            clock: { setTimeout: (callback, delay) => { const timer = setTimeout(callback, delay); timers.add(timer); return timer }, clearTimeout: timer => clearTimeout(timer as ReturnType<typeof setTimeout>) },
            onLocalSaveFailure: error => { if (error !== null) errors.push(error) },
            onBackgroundError: error => errors.push(error),
        })
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('settle')
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        const target = { characterId: 'c', conversationId: 'k' }
        const before = rows()
        const live = () => getDatabase().characters[0].chats.find(value => value.id === 'k')!
        const controllers: { applyRange(start: number, count: number, messages: Message[], command: string): boolean; release(): void }[] = []
        // The editor of a long chat takes one row at a time, the last one first.
        const single = here.flatMap(([start, count, messages]): Op[] => count < 2 ? [[start, count, messages]]
            : Array.from({ length: count }, (_, at): Op => [start + at, 1, messages.slice(at, at + 1)])).reverse()
        if (windowed) for (const [start, count, messages] of single) {
            if (count !== messages.length) { controllers.push(null as never); continue }
            const at = Math.min(start, before.length - 1)
            const source = runtime.getActiveConversationViewportSource()!
            await source.ensureRange({ startIndex: at, limit: 1, reason: 'viewport' })
            controllers.push((await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, at, source.snapshot().rowAt(at)!.message))! as never)
        }
        const edit = () => {
            if (!windowed) for (const op of here) put(live().message, op)
            else {
                // Rows are added and removed through the end of the chat, as the app does it.
                const current = rows()
                single.forEach((op, index) => {
                    const [start, count, messages] = op
                    const tail = { ...live(), message: structuredClone(current.slice(start)) } as Chat
                    const controller = controllers[index] ?? runtime.captureWindowedConversationMutationController(runtime.captureSelectedConversationTarget()!, tail, start)
                    expect(controller, `controller at ${start}`).toBeTruthy()
                    expect(controller.applyRange(0, count, structuredClone(messages), count ? messages.length ? 'edit' : 'delete' : 'append')).toBe(true)
                    controller.release()
                    put(current, op)
                })
            }
            runtime.markPersistentDataDirty(1)
        }
        const receive = async () => {
            const stored = (await store.readConversation('c', 'k'))!.value.message
            const rowsThere = structuredClone(stored)
            for (const op of there) put(rowsThere, op)
            const { revision } = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                conversations: [{ type: 'replace-range', ...target, start: 0, deleteCount: stored.length, messages: rowsThere }] })
            edit()
            return { revision, affectedKeys: [JSON.stringify(['messages', 'c', 'k'])], heldKeys: [], deferredKeys: [] }
        }
        store.lwwBindingState = async () => ({ targetAuthority: '1' })
        let outcome = ''
        const native = Object.values(support)[0]
        try {
            if (native) {
                const { nativeReceiveEvidence, nativeReceiveIpc } = await native()
                vi.stubGlobal('__TAURI_INTERNALS__', { invoke: nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply: receive }) })
                Object.assign(store, { nativeReceive: (new SqlitePersistentDataStore() as unknown as { nativeReceive: unknown }).nativeReceive,
                    readNativeReceiveEvidence: async (lease: { revision: number }) => nativeReceiveEvidence(lease.revision) })
                await (runtime as unknown as { applyStoredLwwReceive(input: unknown): Promise<unknown> }).applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'r', incomingKeys: [] })
            } else {
                Object.assign(store, { lwwStageReceive: async () => undefined, lwwFinishReceive: async () => undefined, lwwApplyReceive: receive })
                await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'r', changes: [{ key: JSON.stringify(['messages', 'c', 'k']) }] as never, progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
            }
        } catch (error) { outcome += ` receive failed: ${(error as Error).message}` }
        try { await runtime.flushPendingDataLocally('after') } catch (error) { outcome += ` save failed: ${(error as Error).message}` }
        if (runtime.pendingWorkingSetRefreshRevision !== null) outcome += ' PAUSED'
        const stored = (await store.readConversation('c', 'k'))!.value.message
        const source = runtime.getActiveConversationViewportSource()!
        const shown: Message[] = []
        for (let index = 0; index < source.snapshot().totalMessages; index++) {
            if (!source.snapshot().rowAt(index)) await source.ensureRange({ startIndex: index, limit: 20, reason: 'viewport' })
            const message = source.snapshot().rowAt(index)?.message
            if (!message) break
            shown.push(message)
        }
        if (JSON.stringify(shown.map(({ chatId, data }) => [chatId, data])) !== JSON.stringify(stored.map(({ chatId, data }) => [chatId, data]))) outcome += ` PAGE DIFFERS: ${text(shown, before)}`
        appendFileSync(process.env.REVIEW_OUT!, `RESULT|${windowed ? 'windowed' : 'complete'}|${name}|${text(stored, before)}|${outcome}|${errors.map(error => (error as Error)?.message ?? JSON.stringify(error)).join(';')}\n`)
    })
})
