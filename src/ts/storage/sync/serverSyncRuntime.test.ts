// @vitest-environment happy-dom
import 'fake-indexeddb/auto'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import type { PersistentDataRuntime } from '../persistentDataRuntime'
import type { SyncBindingState } from './bindingFlow'

const h = vi.hoisted(() => ({
    invoke: vi.fn(),
    runtime: undefined as unknown as PersistentDataRuntime,
    events: new Map<string, () => void>(),
    applyError: undefined as unknown,
    receivedChange: undefined as string | undefined,
}))
vi.mock('@tauri-apps/api/core', () => ({ invoke: h.invoke }))
vi.mock('@tauri-apps/api/event', () => ({ listen: async (name: string, handler: () => void) => { h.events.set(name, handler); return () => { h.events.delete(name) } } }))
vi.mock('src/ts/platform', async () => (await import('src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('src/ts/stores.svelte', () => ({ selectedCharID: { subscribe: (run: (value: number) => void) => { run(-1); return () => {} } } }))
vi.mock('../database.svelte', () => ({ getDatabase: () => ({ characters: [] }) }))
vi.mock('./bindingDialog', () => ({ confirmSyncBindingReplacement: async () => true, confirmPreviousStorageFiles: async () => 'connect', downloadPreviousStorageFiles: async () => {} }))
vi.mock('./bindingLocalData', () => ({ hasLocalSharedBindingData: async () => false }))
vi.mock('../libraryCharacters', () => ({ hasLibraryCharacters: async () => false }))
vi.mock('../committedWorkingSetContinuation', () => ({ registerCommittedWorkingSetContinuation: vi.fn() }))
vi.mock('../../mobileBackgroundTask', async () => (await import('../../mobileBackgroundTask.testSupport')).mobileBackgroundTaskModule())
vi.mock('src/ts/plugins/apiV3/v3.svelte', () => ({ fencePluginExecutionForAuthorityReplacement: async () => {}, invalidatePluginCachesAfterAuthorityReplacement: async () => {}, restartPluginsAfterAuthorityReplacement: async () => {} }))
// The production wrapper is replaced by a runtime over a real store; LWW receives reach native code through the real SQLite store methods.
vi.mock('../persistentDataRuntime.svelte', () => ({
    getPersistentDataRuntime: () => h.runtime,
    withPausedPersistentWrites: (reason: string, operation: (token: never) => Promise<unknown>) => h.runtime.withPausedPersistentWrites(reason, operation),
    beginActivatedLibraryGuard: (token: never) => h.runtime.beginActivatedLibraryGuard(token),
    refreshActivatedLibraryUnderPause: async () => ({ projection: 'applied' }),
    applyPersistentStoredLwwReceive: (...args: Parameters<PersistentDataRuntime['applyStoredLwwReceive']>) => h.runtime.applyStoredLwwReceive(...args),
    flushPendingDataLocally: (reason: string) => h.runtime.flushPendingData(reason),
}))

import type { Chat, Database, character } from '../database.svelte'
import { IndexedDbPersistentDataStore } from '../indexedDbPersistentDataStore'
import { capturePersistentRoot, createPersistentDataRuntime, type PersistentDataRuntimeStateAdapter } from '../persistentDataRuntime'
import { readCurrentRevision, type PersistentRevisionLease } from '../persistentDataStore'
import { nativeReceiveEvidence, nativeReceiveIpc } from '../nativeReceive.testSupport'
import { SqlitePersistentDataStore } from '../sqlitePersistentDataStore'

let production: typeof import('./serverSyncProduction')
let workingCopy: Database
let runtimeStore: IndexedDbPersistentDataStore
let binding: SyncBindingState
let nextAck: () => Promise<unknown>
const pulls = () => h.invoke.mock.calls.filter(([command]) => command === 'server_sync_lww_pull').length
const pushes = () => h.invoke.mock.calls.filter(([command]) => command === 'server_sync_lww_push').length
// A local change is sent after the scheduler's quiet period.
const afterSendDelay = async () => { await vi.advanceTimersByTimeAsync(2_200); await settle() }
// fake-indexeddb schedules with setImmediate, which stays real.
const useSchedulerClock = () => vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] })
const notesKey = JSON.stringify(['character', 'char-a', 'notes'])
const settle = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); await new Promise(resolve => setImmediate(resolve)) }

function conversation(messages: number): Chat {
    return {
        id: 'chat-a', name: 'Selected', note: '', localLore: [],
        message: Array.from({ length: messages }, (_, index) => ({ role: index % 2 === 0 ? 'user' as const : 'char' as const, data: `message-${index}`, chatId: `message-${index}` })),
    }
}

async function createRuntime() {
    const database = { username: 'Runtime fixture', botPresets: [], characters: [{ type: 'character', chaId: 'char-a', name: 'Alpha', chatPage: 0, chats: [conversation(10_000)] } as unknown as character] } as unknown as Database
    workingCopy = structuredClone(database)
    const store = new IndexedDbPersistentDataStore(`server-sync-runtime-${crypto.randomUUID()}`, indexedDB, IDBKeyRange)
    await store.open()
    await store.replaceFromDatabase(database)
    runtimeStore = store
    const sqlite = new SqlitePersistentDataStore()
    Object.assign(store, {
        nativeReceive: sqlite.nativeReceive,
        readNativeReceiveEvidence: async (lease: PersistentRevisionLease) => nativeReceiveEvidence(lease.revision, binding.targetAuthority),
        lwwStageReceive: sqlite.lwwStageReceive.bind(sqlite),
    })
    const state: PersistentDataRuntimeStateAdapter = {
        captureWorkingSetDatabase: () => workingCopy,
        captureRoot: () => capturePersistentRoot(workingCopy),
        captureSelectedCharacter: () => workingCopy.characters[0] ?? null,
        captureCharacter: id => workingCopy.characters.find(value => value.chaId === id) ?? null,
        getSelectedCharacterId: () => workingCopy.characters[0]?.chaId,
        getSelectedConversationId: () => workingCopy.characters[0]?.chats[0]?.id,
        replaceDatabase: next => { workingCopy = next },
        publishCharacter: next => { workingCopy.characters[0] = next },
        publishConversation: (_characterId, value, nextCharacter) => {
            if (nextCharacter) workingCopy.characters[0] = nextCharacter
            else workingCopy.characters[0].chats[0] = value
        },
        canUseWindowedSelectedConversation: () => true,
        isConversationOperationActive: () => false,
    }
    // Modules are reset per test, so the notifier comes from the registry the production module loads from.
    const { notifyLocalPersistentRevision } = await import('../persistentRevisionEvents')
    h.runtime = createPersistentDataRuntime({ store, state, prepareDatabase: async candidate => candidate, onLocalRevision: revision => notifyLocalPersistentRevision(revision),
        nativeGenerationRetry: { attempts: 4, delayMs: 0 } })
    await h.runtime.initializeActiveWorkingSet(workingCopy)
    expect(h.runtime.getSelectedConversationMode()).toBe('windowed')
}

async function edit(name: string) {
    workingCopy.username = name
    h.runtime.markPersistentDataDirty(1)
    await h.runtime.flushPendingData('server-sync-runtime-edit')
}

beforeEach(async () => {
    vi.resetModules(); h.invoke.mockReset(); h.events.clear(); h.applyError = undefined; h.receivedChange = undefined
    binding = { target: { kind: 'server', connectionId: 'server' }, targetAuthority: '4', selectionEpoch: 'persisted', libraryId: 'library', progress: null }
    Object.defineProperty(document, 'visibilityState', { value: 'visible', configurable: true })
    const receive = nativeReceiveIpc({
        revision: () => readCurrentRevision(runtimeStore),
        firstFence: [],
        outcome: source => source.mode === 'stored' && source.header.bindingAuthority !== binding.targetAuthority ? 'superseded' : 'processed',
        stageStored: async () => {
            // Native errors cross the IPC boundary as plain objects.
            if (h.applyError) throw h.applyError
        },
        apply: async source => {
            if (source.mode === 'drain' || source.header.bindingAuthority !== binding.targetAuthority) return { revision: await readCurrentRevision(runtimeStore), affectedKeys: [], heldKeys: [], deferredKeys: [] }
            if (source.mode !== 'stored') throw new Error('Expected a stored page')
            if (h.receivedChange !== undefined) {
                const value = h.receivedChange
                h.receivedChange = undefined
                const committed = await runtimeStore.commit({ expectedRevision: h.runtime.revision, unitMutations: [{ type: 'set', key: notesKey, value }] })
                return { revision: committed.revision, affectedKeys: [notesKey], heldKeys: [], deferredKeys: [] }
            }
            return { revision: h.runtime.revision, affectedKeys: [], heldKeys: [], deferredKeys: [] }
        },
    })
    const descriptor = () => ({ bindingAuthority: binding.targetAuthority, requestId: `pull-${pulls()}`, incomingKeys: h.receivedChange === undefined ? [] : [notesKey], receivedUnits: h.receivedChange === undefined ? 0 : 1, more: false, progress: {kind: 'server', cursor: '0'}, hasBodyReferences: false, hasRepresentativeReferences: false })
    let offered: ReturnType<typeof descriptor> | undefined
    let pendingAck: { resolve: (args: unknown) => void, reject: (error: unknown) => void } | undefined
    nextAck = () => new Promise<unknown>((resolve, reject) => { pendingAck = { resolve, reject } })
    h.invoke.mockImplementation(async (command: string, args) => {
        if (command === 'pds_lww_binding_state') return structuredClone(binding)
        if (command === 'server_sync_status') return { configured: true, writerId: 'writer', bindingAuthority: binding.targetAuthority, libraryId: 'library', deviceId: 'device' }
        if (command === 'server_sync_lww_pull') return offered ??= descriptor()
        if (command === 'server_sync_lww_stage_receive' || command === 'pds_lww_finish_receive' || command.startsWith('pds_native_receive_')) return receive(command, args)
        if (command === 'server_sync_lww_ack') {
            try {
                if (!offered || args.request.requestId !== offered.requestId) throw new Error('Unexpected server page')
                receive.ack(args.capability)
                offered = undefined
                pendingAck?.resolve(args)
            } catch (error) {
                pendingAck?.reject(error)
                throw error
            } finally { pendingAck = undefined }
        }
        return null
    })
    await createRuntime()
    production = await import('./serverSyncProduction')
    production.initializeNativeSyncBindings()
})
afterEach(() => { vi.useRealTimers(); production?.disposeNativeSyncBindings() })

it('pulls when the bound library opens, and not again for local saves that renew the open conversation', async () => {
    await Promise.all([nextAck(), production.installServerSyncProduction()])
    expect(h.invoke.mock.calls.some(([command]) => command === 'server_sync_lww_ack')).toBe(true)
    await settle()
    const opened = pulls()
    expect(opened).toBeGreaterThan(0)
    const revision = h.runtime.revision
    for (const name of ['first edit', 'second edit', 'third edit']) { await edit(name); await settle() }
    expect(h.runtime.revision).toBe(revision + 3)
    expect(pulls()).toBe(opened)
    expect(production.getServerSyncController().snapshot()).toMatchObject({ status: { bound: true }, paused: false, error: '' })
})

it.each([
    [{ code: 'validation', message: 'lww page changes a unit outside the library' }, 'local-validation'],
    [{ code: 'store-error', kind: 'localStorageFull', message: 'storage failure' }, 'local-storage-full'],
] as const)('stops on %j and ignores polling and remote hints until retry', async (failure, error) => {
    useSchedulerClock()
    h.applyError = failure
    await production.installServerSyncProduction(); await settle()
    const stopped = pulls()
    h.events.get('risu-server-sync-remote-hint')!()
    await edit('edit after the failure'); await settle()
    await vi.advanceTimersByTimeAsync(120_000)
    expect(pulls()).toBe(stopped)
    expect(production.getServerSyncController().snapshot()).toMatchObject({ status: { bound: true }, paused: true, error })
})

it('retries the exact delivered page after an interrupted transport ACK without applying the change twice', async () => {
    Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true })
    await production.installServerSyncProduction()
    const before = h.runtime.revision
    const invoke = h.invoke.getMockImplementation()!
    const offline = { code: 'server-unreachable', retryable: true, status: 503 }
    let interrupted = true
    h.invoke.mockImplementation(async (command, args) => {
        if (interrupted && command === 'server_sync_lww_ack') { interrupted = false; throw offline }
        return invoke(command, args)
    })
    h.receivedChange = 'remote'
    await expect(production.receiveAvailableServerChanges()).rejects.toBe(offline)
    expect(h.runtime.revision).toBe(before + 1)
    const delivered = h.invoke.mock.calls.find(([command]) => command === 'server_sync_lww_ack')![1]
    expect(delivered).toMatchObject({ request: { bindingAuthority: '4', requestId: 'pull-1' }, capability: { mode: 'stored' } })
    h.invoke.mockClear()
    await production.receiveAvailableServerChanges()
    expect(h.invoke).toHaveBeenCalledWith('server_sync_lww_ack', delivered)
    expect(h.runtime.revision).toBe(before + 1)
})

it('confirms a page once and keeps editing open when Sync now is pressed while the page finishes', async () => {
    await Promise.all([nextAck(), production.installServerSyncProduction()])
    await settle()
    const invoke = h.invoke.getMockImplementation()!
    let finishing!: (requestId: string) => void, finish!: () => void
    const reached = new Promise<string>(resolve => { finishing = resolve })
    const held = new Promise<void>(resolve => { finish = resolve })
    h.invoke.mockImplementation(async (command, args) => {
        if (command === 'pds_lww_finish_receive') { finishing(args.request.requestId); await held }
        return invoke(command, args)
    })
    const before = h.runtime.revision
    h.receivedChange = 'received while Sync now was pressed'
    const running = production.receiveAvailableServerChanges().catch(() => {})
    const page = await reached
    const confirmed = nextAck()
    const syncNow = production.retryServerSync()
    workingCopy.username = 'typed while Sync now was pressed'
    h.runtime.markPersistentDataDirty(1)
    await settle()
    finish()
    await running
    await syncNow
    expect(h.runtime.pendingWorkingSetRefreshRevision).toBeNull()
    await expect(confirmed).resolves.toMatchObject({ request: { requestId: page } })
    await h.runtime.flushPendingData('after-sync-now')
    expect(h.runtime.revision).toBe(before + 2)
    expect(h.invoke.mock.calls.filter(([command, args]) => command === 'server_sync_lww_ack' && args.request.requestId === page)).toHaveLength(1)
    expect(workingCopy).toMatchObject({ username: 'typed while Sync now was pressed', characters: [{ notes: 'received while Sync now was pressed' }] })
})

function interruptStoredAdvance(failure: unknown, lasting = () => false) {
    const invoke = h.invoke.getMockImplementation()!
    let activeNonce: string | undefined
    let interrupted = false
    h.invoke.mockImplementation(async (command, args) => {
        if (command === 'pds_native_receive_advance' && args.request.capability.mode === 'stored' && (!interrupted || lasting())) {
            if (activeNonce) {
                interrupted = true
                throw failure
            }
            activeNonce = args.request.capability.nonce
        }
        return invoke(command, args)
    })
    return () => activeNonce
}

it('ends a partially received page whose file lost its grant and takes it again afterwards', async () => {
    Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true })
    await production.installServerSyncProduction()
    const failure = { code: 'receive-needs-custody', status: 409, retryable: true }
    let missing = true
    const nonce = interruptStoredAdvance(failure, () => missing)
    const before = h.runtime.revision
    h.receivedChange = 'retained remote notes'
    await expect(production.receiveAvailableServerChanges()).rejects.toMatchObject(failure)
    missing = false
    expect(h.runtime.pendingWorkingSetRefreshRevision).toBeNull()
    h.applyError = failure
    await h.runtime.drainLwwDeferred()
    expect(h.runtime.revision).toBe(before)
    expect(await h.runtime.store.nativeReceive!.recover()).toEqual([])
    expect(h.invoke.mock.calls.some(([command]) => command === 'server_sync_lww_ack')).toBe(false)

    h.applyError = undefined
    await production.receiveAvailableServerChanges()
    const ack = h.invoke.mock.calls.find(([command]) => command === 'server_sync_lww_ack')![1]
    expect(ack).toEqual({ request: { bindingAuthority: '4', requestId: 'pull-1' }, capability: expect.objectContaining({ mode: 'stored' }) })
    expect(ack.capability.nonce).not.toBe(nonce())
    expect(h.runtime.revision).toBe(before + 1)
    expect(workingCopy.characters[0]).toMatchObject({ notes: 'retained remote notes' })
})

it('reconciles a transient local storage failure during advance without waiting for the server', async () => {
    Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true })
    await production.installServerSyncProduction()
    interruptStoredAdvance({ code: 'local-storage', status: 503, retryable: true })
    h.receivedChange = 'recovered after local failure'
    await expect(production.receiveAvailableServerChanges()).resolves.toBeUndefined()
    expect(workingCopy.characters[0]).toMatchObject({ notes: 'recovered after local failure' })
})

async function startRevokedReceive(registrationChanged = false, stuck = false) {
    const invoke = h.invoke.getMockImplementation()!
    let activeNonce: string | undefined
    let registration = false
    let renewed = false
    let failing = true
    h.invoke.mockImplementation(async (command, args) => {
        if (command === 'server_sync_configure') registration = true
        if (command === 'server_sync_lww_inspect') return {
            inspectionId: 'new-credential', targetId: 'server', libraryId: binding.libraryId, empty: false,
            previouslyBoundLibrary: true, registrationChanged, serverRestored: false,
        }
        if (command === 'server_sync_lww_activate' && registration) renewed = true
        if (command === 'pds_lww_switch_target' && args.request.target.kind === 'none') {
            binding = { target: { kind: 'none' }, targetAuthority: '5', selectionEpoch: 'disconnected', libraryId: null, progress: null }
            return structuredClone(binding)
        }
        if (command === 'pds_native_receive_advance' && args.request.capability.mode === 'stored' && !renewed && binding.target.kind === 'server') {
            if (activeNonce) throw { code: 'invalid-device-token', status: 401, retryable: false }
            activeNonce = args.request.capability.nonce
        }
        if (command === 'pds_native_receive_release' && stuck && failing) throw { code: 'store-error', message: 'synthetic-store-failure' }
        return invoke(command, args)
    })
    h.receivedChange = 'retained remote notes'
    await production.installServerSyncProduction()
    const controller = production.getServerSyncController()
    await vi.waitFor(() => expect(controller.snapshot()).toMatchObject({ paused: true, error: 'invalid-device-token' }))
    // Editing waits only for a receive that could not be ended.
    expect(h.runtime.pendingWorkingSetRefreshRevision === null).toBe(!stuck)
    expect(h.invoke.mock.calls.some(([command]) => command === 'server_sync_lww_ack')).toBe(false)
    return { controller, activeNonce, repair: () => { failing = false } }
}

it('takes a revoked page again after reauthorizing the same registration without switching the library', async () => {
    const { controller, activeNonce } = await startRevokedReceive()
    const [ack] = await Promise.all([
        nextAck(),
        production.connectServerSync({ endpoint: 'https://synthetic.invalid', libraryId: 'library', deviceId: 'device', token: 'renewed' }).then(() => {
            expect(controller.snapshot()).toMatchObject({ paused: false, blockedCode: '' })
        }),
    ])
    expect(ack).toEqual({ request: { bindingAuthority: '4', requestId: 'pull-1' }, capability: expect.objectContaining({ mode: 'stored' }) })
    expect((ack as any).capability.nonce).not.toBe(activeNonce)
    expect(h.invoke).toHaveBeenCalledWith('server_sync_lww_ack', ack)
    expect(workingCopy.characters[0]).toMatchObject({ notes: 'retained remote notes' })
    expect(h.invoke.mock.calls.some(([command]) => command === 'pds_lww_switch_target')).toBe(false)
})

it('connects a changed registration at once after a revoked receive', async () => {
    const { controller } = await startRevokedReceive(true)
    expect(await h.runtime.store.nativeReceive!.recover()).toEqual([])
    await expect(production.connectServerSync({ endpoint: 'https://synthetic.invalid', libraryId: 'library', deviceId: 'replacement', token: 'new' }))
        .resolves.toMatchObject({ kind: 'bound' })
    expect(controller.snapshot()).toMatchObject({ status: { bound: true }, paused: false, blockedCode: '' })
})

it('switches nothing beside a revoked receive that could not be ended, and disconnects once it is', async () => {
    const { controller, repair } = await startRevokedReceive(true, true)
    await expect(production.connectServerSync({ endpoint: 'https://synthetic.invalid', libraryId: 'library', deviceId: 'replacement', token: 'new' }))
        .rejects.toThrow()
    expect(controller.snapshot().status.bound).toBe(true)
    expect(h.invoke.mock.calls.some(([command]) => ['server_sync_lww_prepare_fresh_writer', 'pds_lww_switch_target'].includes(command))).toBe(false)
    repair()
    await h.runtime.retryCommittedWorkingSetRefresh()
    expect(h.runtime.pendingWorkingSetRefreshRevision).toBeNull()
    expect(await h.runtime.store.nativeReceive!.recover()).toEqual([])
    await production.disconnectServerSync()
    expect(controller.snapshot().status.bound).toBe(false)
    expect(workingCopy.characters[0]).not.toMatchObject({ notes: 'retained remote notes' })
    expect(h.invoke.mock.calls.some(([command]) => command === 'server_sync_lww_ack')).toBe(false)
})

it.each([
    [{ code: 'store-error', message: 'database is locked' }, 'local-storage'],
    [{ code: 'library-operation-busy', retryable: true, status: 409 }, 'library-operation-busy'],
    [{ code: 'server-unreachable', retryable: true, status: 503 }, 'server-unreachable'],
])('keeps sync active after a retryable stored receive failure %j', async (failure, error) => {
    h.applyError = failure
    await production.installServerSyncProduction()
    await vi.waitFor(() => expect(production.getServerSyncController().snapshot()).toMatchObject({ status: { bound: true }, paused: false, error }))
})

it('sends a change committed under a replacement fence, as archiving and restoring a character commit, once', async () => {
    useSchedulerClock()
    await production.installServerSyncProduction(); await afterSendDelay()
    const sent = pushes()
    const token = await h.runtime.capturePersistentMutationToken('character-archive')
    const fence = await h.runtime.acquireDestructiveReplacementFence(token)
    try {
        const committed = await runtimeStore.commit({ expectedRevision: token.revision, unitMutations: [{ type: 'set', key: notesKey, value: 'archived' }] })
        await fence.refreshCommittedWorkingSet(committed.revision)
    } finally { fence.release() }
    await afterSendDelay()
    expect(h.runtime.revision).toBe(token.revision + 1)
    expect(pushes()).toBe(sent + 1)
})

it('does not send a received change back', async () => {
    useSchedulerClock()
    await production.installServerSyncProduction(); await afterSendDelay()
    const sent = pushes()
    const revision = h.runtime.revision
    h.receivedChange = 'remote'
    h.events.get('risu-server-sync-remote-hint')!()
    // The quiet period starts only once the received revision has landed.
    await vi.waitFor(() => expect(h.runtime.revision).toBe(revision + 1))
    await settle()
    await afterSendDelay()
    expect(pushes()).toBe(sent)
})
