import { afterEach, describe, expect, it, vi } from 'vitest'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { tick } from 'svelte'
import { get } from 'svelte/store'
import { generateResponseCandidate, recoverInterruptedReroll } from '../durableReroll'
import { trackRerollOutput } from '../responseVariants'
import { createPluginDatabaseAccess } from '../plugins/pluginDatabaseAccess'

const notifyGenerationCompletion = vi.hoisted(() => vi.fn(async (_result: string) => {}))
vi.mock('../process/index.svelte', () => ({ notifyGenerationCompletion }))
vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
import { ReloadChatPointer, selectedCharID } from '../stores.svelte'
import { conversationFieldsOf, createHistoryWindowController } from '../process/historyWindowController'
import { DisplayReadRecord, registerDisplayRow } from '../process/scriptVariableReads'
import { saveCapturedChatMessage, toggleCapturedBookmark } from '../chatMessageUi'
import { createSelectedConversationOperations } from '../selectedConversationOperations'
import { allowNativeGenerationNavigation, doingChat, generationCancellation, reserveGeneration } from '../process/generationState'
import { getNativeLiveReply, isNativeLiveReplyOnScreen, startNativeLiveReply, watchNativeLiveReplyTarget } from '../process/nativeLiveReply.svelte'
import { restoreGeneration } from '../process/restoredGeneration'
import type { Chat, Database, Message } from './database.svelte'
import { getDatabase, normalizeDatabaseDefaults, setDatabaseLite } from './database.svelte'
import { registerCommittedWorkingSetContinuation, retryCommittedWorkingSetRefreshWithContinuation } from './committedWorkingSetContinuation'
import { ConversationJournalConflictError, type ConversationHistoryMapping } from './conversationJournalRebase'
import type { NativeGenerationFinishRerollRequest } from './nativeGeneration'
import type { NativeGenerationGuardPhase, NativeGenerationGuardTicket } from './nativeGenerationGuard'
import { NativeGenerationUnknownTicketError, type NativeGenerationPort, type NativeGenerationProof, type NativeGenerationRouteStatus } from './nativeGenerationPort'
import { holdTakeovers } from './commitTakeover.testSupport'
import { IndexedDbPersistentDataStore } from './indexedDbPersistentDataStore'
import { nativeReceiveEvidence, nativeReceiveIpc } from './nativeReceive.testSupport'
import { SqlitePersistentDataStore } from './sqlitePersistentDataStore'
import { runNativeScriptCommand, type NativeScriptCall, type NativeScriptCommitted } from './nativeScriptCommit'
import { ArchivedCharacterError, RevisionConflictError, type ContentChangeKey, type DataRevision, type GeneratingConversation, type LwwApplyReceive, type NativeReceiveCapability, type PersistentDataStore, type WorkingSetCommit } from './persistentDataStore'
import { createPersistentDataRuntime, type CommittedApplyOutcome, type PersistentDataRuntime } from './persistentDataRuntime'
import { generatingConversations, registerGeneratingConversation } from './generatingConversationRegistry'
import { getConversationSummaryStub } from './conversationResidency'
import { cloneConversationMetadata } from './activeConversationSession'
import { announceNativeGenerationSettlement, createProductionStateAdapter } from './persistentDataRuntime.svelte'
import { notifyLocalPersistentRevision, subscribeLocalPersistentRevision, type PersistentRevisionCause } from './persistentRevisionEvents'
import { PersistentMutationFencedError, type OfficialRevisionPublisher, type PersistentMutationToken } from './saveCoordinator'
import { deferred } from './saveCoordinator.testSupport'
import { isWorkingSetCharacterStub, projectCompleteScalableWorkingSet } from './workingSetCatalog'
import { workingSetResidency } from './workingSetResidency'

const disposers: (() => void)[] = []
afterEach(() => {
    for (const dispose of disposers.splice(0)) dispose()
    vi.restoreAllMocks()
    workingSetResidency.clear()
    workingSetResidency.setEvictionAllowed(true)
    doingChat.set(false)
})

const TARGET = { characterId: 'char-b', conversationId: 'b-chat-1' }
const MESSAGES_KEY = JSON.stringify(['messages', 'char-b', 'b-chat-1'])
const VARIABLES_KEY = JSON.stringify(['conversation', 'char-b', 'b-chat-1', 'scriptstate'])
const TOOLS_KEY = JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, 'toolCalls'])
const toolRecord = (id: string, notation: string) => ({ call: { id, name: 'rollDice', arg: { notation } }, response: [] })
const EFFECT_KEYS = [
    JSON.stringify(['root', 'statics']),
    JSON.stringify(['character', 'char-b', 'lastInteraction']),
    JSON.stringify(['conversation', 'char-b', 'b-chat-1', 'lastMemory']),
]
const row = (chatId: string, data = `${chatId} row`): Message => ({ role: 'char', data, chatId })
const NATIVE_ROW = row('native-out', 'native reply')
const chat = (id: string, rows: Message[]) => ({ id, name: id, note: '', localLore: [], message: rows })

const ticket = (sequence = '1'): NativeGenerationGuardTicket => ({ epoch: '7', sequence })
const routeStatus = (
    phase: NativeGenerationGuardPhase,
    output: NativeGenerationRouteStatus['output'],
    committedRevision: DataRevision | null = null,
    sequence = '1',
): NativeGenerationRouteStatus => ({ ticket: ticket(sequence), phase, pendingCommit: false, streaming: false, output, ...TARGET, committedRevision })
const proofAt = (revision: DataRevision, at: NativeGenerationProof['at'] = 'completed', affectedUnitKeys = [MESSAGES_KEY]): NativeGenerationProof =>
    ({ ticket: ticket(), revision, at, affectedUnitKeys })

/** The native generation commands as the invoke boundary answers them. */
function createNativePort(active: readonly NativeGenerationRouteStatus[], takeovers?: ReturnType<typeof holdTakeovers>) {
    const cancels: string[] = []
    const proofs = new Map<string, NativeGenerationProof>()
    const statuses = new Map(active.map((status) => [status.ticket.sequence, status]))
    // Commands that fail, as a broken command channel would, until the test lets them answer.
    const failing = { active: false, status: false }
    let polls: (() => void)[] = []
    const port: NativeGenerationPort = {
        async active() {
            if (failing.active) throw new Error('Synthetic active list failure')
            return [...active]
        },
        async status(value, waitMs) {
            if (failing.status) throw new Error('Synthetic status failure')
            // A long poll answers once the status changes.
            if (waitMs !== undefined) await new Promise<void>((resolve) => polls.push(resolve))
            const status = statuses.get(value.sequence)
            if (!status) throw new NativeGenerationUnknownTicketError()
            return status
        },
        async stream() {
            throw new Error('Unexpected native stream read')
        },
        async proof(value, takeover) {
            const proof = proofs.get(value.sequence)
            if (!proof) throw new Error('Synthetic lost proof response')
            return { ...proof, ...await takeovers?.answer(takeover, proof.revision) }
        },
        async cancel(value, reason, options) {
            cancels.push(`${value.sequence}:${reason}${options?.beforeReply ? ':beforeReply' : ''}${options?.onScreen ? ':onScreen' : ''}`)
        },
    }
    return {
        port, cancels, proofs, failing,
        forget(sequence: string) {
            statuses.delete(sequence)
        },
        publish(status: NativeGenerationRouteStatus) {
            statuses.set(status.ticket.sequence, status)
            const woken = polls
            polls = []
            for (const wake of woken) wake()
        },
    }
}

const listsTarget = (generating: readonly GeneratingConversation[]) =>
    generating.some((value) => value.characterId === TARGET.characterId && value.conversationId === TARGET.conversationId)

/** What sync observes: the local revisions announced to it and the deferred receives drained for it. */
function observeSync() {
    const announced: [DataRevision, PersistentRevisionCause][] = []
    /** Each announcement's push, which withholds the target's messages while a generation lists it. */
    const pushes: { revision: DataRevision; targetMessages: boolean }[] = []
    disposers.push(subscribeLocalPersistentRevision((revision, cause) => {
        announced.push([revision, cause])
        pushes.push({ revision, targetMessages: !listsTarget(generatingConversations.snapshot()) })
    }))
    const drains: LwwApplyReceive[] = []
    /** Remote rows the store deferred for the target while it was generating. */
    const deferredRows: Message[] = []
    let hold: Promise<void> | undefined
    return {
        announced, pushes, drains, deferredRows,
        /** Keeps drains waiting until the returned release is called. */
        holdDrains() {
            const gate = deferred<void>()
            hold = gate.promise
            return () => gate.resolve()
        },
        /** The bound LWW store's deferred-receive drain, as the native store answers it; `protects` stands for native's journal. */
        bind(store: PersistentDataStore, protects = () => false) {
            store.lwwBindingState = async () => ({ targetAuthority: 'synthetic-target' })
            store.lwwDrainDeferred = async (request) => {
                drains.push(request)
                await hold
                const { revision } = await store.readRoot()
                // The rows stay deferred while the request still lists their conversation as generating.
                if (protects() || listsTarget(request.generating)) {
                    return { revision, affectedKeys: [], heldKeys: [], deferredKeys: deferredRows.length ? [MESSAGES_KEY] : [] }
                }
                const messages = deferredRows.splice(0)
                if (messages.length === 0) return { revision, affectedKeys: [], heldKeys: [], deferredKeys: [] }
                const start = (await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))!.value.totalMessages
                const committed = await store.commit({ expectedRevision: revision,
                    conversations: [{ type: 'replace-range', ...TARGET, start, deleteCount: 0, messages }] })
                return { revision: committed.revision, affectedKeys: [MESSAGES_KEY], heldKeys: [], deferredKeys: [] }
            }
        },
    }
}

async function nativeRuntime(options: {
    windowed?: boolean
    initialRows?: Message[]
    /** A recreated renderer can discover native tickets before any character is selected. */
    initialSelection?: boolean
    active?: readonly NativeGenerationRouteStatus[]
    store?: PersistentDataStore
    /** Runs before the working set is loaded. */
    prepare?(native: ReturnType<typeof createNativePort>): void
    /** Whether loading ends with an idle save; a fenced load cannot save. */
    settle?: boolean
    /** Announces native settlement to sync as the app runtime does, over a store bound once loading finished. */
    sync?: boolean
    /** Announces as `sync` does, over a store bound before loading that holds rows received before a restart. */
    boundBeforeLoad?: { deferredRows: Message[]; protects(): boolean }
    /** Announces each saved revision to sync as the app runtime does. */
    announceSaves?: boolean
    /** Shows tickets native still runs after the reload in the page's busy state, as the app runtime does. */
    page?: boolean
    officialPublisher?: OfficialRevisionPublisher
    /** Changes what the runtime sees of the page. */
    prepareState?(state: ReturnType<typeof createProductionStateAdapter>): void
} = {}) {
    const windowed = options.windowed ?? false
    workingSetResidency.setEvictionAllowed(windowed)
    let store = options.store
    let initial: Database
    if (store) {
        initial = await store.materializeDatabase()
    } else {
        initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        initial.characters = [
            { type: 'character', chaId: 'char-a', name: 'char-a', chatPage: 0, chatFolders: [], globalLore: [], chats: [chat('a-chat', [row('a1')])] },
            { type: 'character', chaId: 'char-b', name: 'char-b', chatPage: 0, chatFolders: [], globalLore: [],
                chats: [chat('b-chat-1', options.initialRows ?? [row('m1'), row('m2')]), chat('b-chat-2', [row('n1')])] },
        ] as unknown as Database['characters']
        store = new IndexedDbPersistentDataStore(`native-generation-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
    }
    store.readLibraryIdentity ??= async () => 'synthetic-native-library'
    const { revision } = await store.readRoot()
    const selected = options.initialSelection ?? true
    setDatabaseLite(projectCompleteScalableWorkingSet(initial, selected ? 'char-b' : null, revision, new Set(selected ? ['char-b'] : [])))
    selectedCharID.set(selected ? 1 : -1)
    // A store of the app core has its own.
    const takeovers = store.heldRevisions ? undefined : holdTakeovers(store)
    const native = createNativePort(options.active ?? [], takeovers)
    options.prepare?.(native)
    const early = options.boundBeforeLoad ? observeSync() : undefined
    if (early) {
        early.deferredRows.push(...options.boundBeforeLoad!.deferredRows)
        early.bind(store, options.boundBeforeLoad!.protects)
    }
    const saveFailures: unknown[] = []
    const backgroundErrors: unknown[] = []
    // Every runtime of this file shares the live database, so none may save after its test.
    const timers = new Set<unknown>()
    let ended = false
    disposers.push(() => {
        ended = true
        for (const timer of timers) clearTimeout(timer as ReturnType<typeof setTimeout>)
    })
    const state = createProductionStateAdapter()
    options.prepareState?.(state)
    const runtime: PersistentDataRuntime = createPersistentDataRuntime({
        store, state, prepareDatabase: async (value) => value,
        clock: {
            setTimeout(callback, delay) {
                if (ended) return undefined
                const timer = setTimeout(callback, delay)
                timers.add(timer)
                return timer
            },
            clearTimeout: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
        },
        onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) },
        onBackgroundError: (error) => backgroundErrors.push(error),
        getNativeGenerationPort: () => native.port,
        startNativeLiveReply: (status, read, onEmotions, ready) => startNativeLiveReply(status, 'off', read, onEmotions, ready),
        isNativeLiveReplyOnScreen,
        restoreGeneration: options.page ? (stop) => restoreGeneration(runtime.store, stop) : undefined,
        nativeGenerationRetry: { attempts: 2, delayMs: 0 },
        officialPublisher: options.officialPublisher,
        onLocalRevision: options.announceSaves ? (revision) => notifyLocalPersistentRevision(revision) : undefined,
        onNativeGenerationSettled: options.sync || early
            ? (event) => announceNativeGenerationSettlement(runtime, event, (error) => backgroundErrors.push(error))
            : undefined,
    })
    await runtime.initializeActiveWorkingSet(getDatabase())
    if (options.settle ?? true) await runtime.flushPendingDataLocally('native-generation-settle')
    expect(runtime.getSelectedConversationMode()).toBe(selected ? (windowed ? 'windowed' : 'complete') : null)
    const sync = early ?? observeSync()
    if (options.sync && !early) sync.bind(store)
    return { store, runtime, native, sync, saveFailures, backgroundErrors, takeovers }
}

const rows = (messages: readonly Message[]) => messages.map((message) => [message.chatId, message.data])
const storedRows = async (store: PersistentDataStore, conversationId = 'b-chat-1', characterId = 'char-b') =>
    rows((await store.readConversation(characterId, conversationId))!.value.message)
const liveConversation = (conversationId = 'b-chat-1', characterId = 'char-b') =>
    getDatabase().characters.find((value) => value.chaId === characterId)!.chats.find((value) => value.id === conversationId)!
const liveRows = (conversationId = 'b-chat-1') => rows(liveConversation(conversationId).message)
/** The selected conversation's rows as the chat screen reads them, in either mode. */
async function selectedRows(runtime: PersistentDataRuntime) {
    const source = runtime.getActiveConversationViewportSource()!
    const total = source.snapshot().totalMessages
    await source.ensureRange({ startIndex: 0, limit: total, reason: 'viewport' })
    const snapshot = source.snapshot()
    return Array.from({ length: total }, (_, index) => {
        const message = snapshot.rowAt(index)!.message
        return [message.chatId, message.data]
    })
}
/** Native's output commit: one row added to the conversation, at its end unless `start` says otherwise. */
async function commitNativeRow(store: PersistentDataStore, options: {
    commit?: (input: WorkingSetCommit) => Promise<{ revision: DataRevision }>
    expectedRevision?: DataRevision
    start?: number
} = {}) {
    const commit = options.commit ?? ((input: WorkingSetCommit) => store.commit(input))
    const start = options.start ?? (await store.readConversationMetadata('char-b', 'b-chat-1'))!.value.totalMessages
    return (await commit({
        expectedRevision: options.expectedRevision ?? (await store.readRoot()).revision,
        conversations: [{ type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1', start, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }],
    })).revision
}
const editFirstRow = () => {
    const conversation = liveConversation()
    conversation.message[0] = { ...conversation.message[0], data: 'edited m1' }
}
/** The target once native's output commit landed on the fixture conversation. */
const OUTPUT_ROWS = [['m1', 'm1 row'], ['m2', 'm2 row'], ['native-out', 'native reply']]
/** Capture the actual generating checkpoint, output and final candidate for the native command replies. */
async function rerollCheckpoints(outputs: Message[] = [NATIVE_ROW]) {
    const { store } = await nativeRuntime()
    const read = async () => (await store.readConversation(TARGET.characterId, TARGET.conversationId))!
    const { value: chat } = await read()
    let generating!: Chat
    let output!: Chat
    let id = 0
    expect(await generateResponseCandidate({
        chat, session: () => null, isCurrent: () => true, aborted: () => false,
        createId: () => `candidate-${++id}`, flush: async () => {},
        async generate() {
            generating = structuredClone(chat)
            for (const outputRow of outputs) {
                trackRerollOutput(chat, outputRow)
                chat.message.push(structuredClone(outputRow))
            }
            output = structuredClone(chat)
            return true
        },
    })).toBe(true)
    const key = JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, 'rerollRecovery'])
    const affectedUnitKeys = [MESSAGES_KEY, key]
    const write = async (snapshot: Chat) => {
        const { revision, value } = await read()
        return (await store.commit({
            expectedRevision: revision,
            unitMutations: [snapshot.rerollRecovery ? { type: 'set', key, value: snapshot.rerollRecovery } : { type: 'delete', key }],
            conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: value.message.length - 1, messages: snapshot.message.slice(1) }],
        })).revision
    }
    await write(generating)
    return {
        store, read, key,
        async answer(phase: 'completed' | 'interrupted' = 'completed') {
            const revision = await write(output)
            const status: NativeGenerationRouteStatus = {
                ...routeStatus(phase, 'committed', revision),
                ...(phase === 'completed' && { rerollPending: true as const }),
            }
            return { status, proof: proofAt(revision, phase, affectedUnitKeys) }
        },
        async project() {
            return { kind: 'projected' as const, ...TARGET, revision: await write(chat), affectedUnitKeys }
        },
    }
}

async function rollbackReroll(runtime: PersistentDataRuntime) {
    const lease = await runtime.acquireCompleteConversation('recover-reroll', runtime.captureSelectedConversationTarget())
    try {
        expect(recoverInterruptedReroll(liveConversation(), lease.session)).toBe(true)
        await runtime.flushPendingDataLocally('recover-reroll')
    } finally {
        lease.release()
    }
}

/** The change index the native store keeps; this store has none. Returns the changes it lists, by revision. */
function indexChanges(store: PersistentDataStore) {
    const changes: { revision: DataRevision; key: ContentChangeKey }[] = []
    const acquire = store.acquireRevision.bind(store)
    vi.spyOn(store, 'acquireRevision').mockImplementation(async (revision) => {
        const lease = await acquire(revision)
        lease.readWorkingSetChangePage = async (after, afterKey) =>
            afterKey ? [] : changes.filter((change) => change.revision > after && change.revision <= revision).map((change) => change.key)
        return lease
    })
    return changes
}
/** An official publisher that publishes each revision it pins. */
function officialPublisherFake() {
    const publish = vi.fn(async () => undefined)
    const pin = vi.fn(async (_revision: DataRevision) => ({ publish, dispose: async () => undefined }))
    return { publish, pin }
}

/** Mounted rows at indexes 0, 1, ... that each read one chat variable; `rendered()` says which rendered again since. */
function watchDisplayRows(keys: readonly string[]) {
    const rows = keys.map((key, index) => {
        const display = registerDisplayRow(() => index)
        const record = new DisplayReadRecord()
        record.note(key)
        display.track('body', record)
        return display
    })
    const reloads = () => keys.map((_, index) => get(ReloadChatPointer)[index] ?? 0)
    const before = reloads()
    return {
        rendered: () => reloads().map((value, index) => value !== before[index]),
        dispose: () => { for (const display of rows) display.dispose() },
    }
}

describe('native generation guard in the save path', () => {
    it('rejects changed, foreign and expired preparation tokens while preserving edits', async () => {
        const { runtime, store } = await nativeRuntime()
        let expired: Parameters<typeof runtime.assertNativeGenerationPreparationCurrent>[0] | undefined
        await runtime.withPausedPersistentWrites('native-prepare-check', async token => {
            runtime.assertNativeGenerationPreparationCurrent(token)
            expect(() => runtime.assertNativeGenerationPreparationCurrent({ ...token })).toThrow(PersistentMutationFencedError)
            getDatabase().username = 'Edited during native reservation'
            runtime.markPersistentDataDirty(1)
            expect(() => runtime.assertNativeGenerationPreparationCurrent(token)).toThrow(PersistentMutationFencedError)
            expired = token
        })
        expect(() => runtime.assertNativeGenerationPreparationCurrent(expired!)).toThrow(PersistentMutationFencedError)
        await runtime.flushPendingDataLocally('retained-reservation-edit')
        expect((await store.readRoot()).value.username).toBe('Edited during native reservation')
        await runtime.withPausedPersistentWrites('native-prepare-fenced', async token => {
            runtime.markCommittedWorkingSetRefreshRequired(runtime.revision, new Error('Synthetic permission fence'))
            expect(() => runtime.assertNativeGenerationPreparationCurrent(token)).toThrow(PersistentMutationFencedError)
        })
    })

    it('keeps a preparation over writes to its chat and stores them after it', async () => {
        const { runtime, store } = await nativeRuntime()
        const lease = await runtime.acquireCompleteConversation('display-variables')
        const { session } = lease
        await runtime.withPausedPersistentWrites('native-prepare-variables', async token => {
            session.updateChatVariables(new Map([['mood', 'calm']]), { origin: 'display' })
            session.edit(session.locate(0), { ...session.materializeCompatibilityArray()[0], data: 'edited' })
            runtime.assertNativeGenerationPreparationCurrent(token)
        })
        lease.release()
        await runtime.flushPendingDataLocally('display-variables')
        expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.scriptstate).toEqual({ $mood: 'calm' })
        expect(await storedRows(store)).toEqual([['m1', 'edited'], ['m2', 'm2 row']])
        await runtime.withPausedPersistentWrites('native-prepare-again', async token => runtime.assertNativeGenerationPreparationCurrent(token))
    })

    it('adopts older rows and variables from the reply commit before the next renderer save', async () => {
        const { store, runtime, native } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        const { revision } = await store.commit({
            expectedRevision: (await store.readRoot()).revision,
            unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { $mood: 'bright' } }],
            conversations: [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 2,
                messages: [row('m1', 'parsed older row'), row('m2'), structuredClone(NATIVE_ROW)] }],
        })
        native.proofs.set('1', proofAt(revision, 'completed', [MESSAGES_KEY, VARIABLES_KEY]))

        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        expect(liveRows()).toEqual([['m1', 'parsed older row'], ['m2', 'm2 row'], ['native-out', 'native reply']])
        expect(liveConversation().scriptstate).toEqual({ $mood: 'bright' })

        liveConversation().message[2].data = 'edited reply'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('native-output-adopted')
        expect(await storedRows(store)).toEqual([['m1', 'parsed older row'], ['m2', 'm2 row'], ['native-out', 'edited reply']])
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.scriptstate).toEqual({ $mood: 'bright' })
    })

    it.each([
        ['resident', 'completed', TARGET],
        ['resident', 'failed', TARGET],
        ['stub', 'completed', { characterId: 'char-a', conversationId: 'a-chat' }],
    ] as const)('adopts the record writes of a send to a %s character and the selected persona before the next renderer save (%s)', async (kind, phase, target) => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
        const keys = [
            JSON.stringify(['character', target.characterId, 'name']),
            JSON.stringify(['character', target.characterId, 'desc']),
            JSON.stringify(['persona', 'persona', 'personaPrompt']),
            JSON.stringify(['conversation', target.characterId, target.conversationId, 'localLore']),
        ]
        runtime.installNativeGenerationGuard(ticket(), target, keys)
        const lore = [{ key: 'k', secondkey: '', insertorder: 100, comment: 'k', content: 'Synthetic lore.', mode: 'normal', alwaysActive: false, selective: false }]
        const { revision } = await store.commit({
            expectedRevision: (await store.readRoot()).revision,
            conversations: [{ type: 'replace-range', ...target, start: kind === 'resident' ? 2 : 1, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }],
            unitMutations: [
                { type: 'set', key: keys[0], value: 'Renamed' },
                { type: 'set', key: keys[1], value: 'Written description.' },
                { type: 'set', key: keys[2], value: 'Written persona.' },
                { type: 'set', key: keys[3], value: lore },
            ],
        })
        native.proofs.set('1', proofAt(revision, phase, [...keys, JSON.stringify(['messages', target.characterId, target.conversationId])]))

        await expect(runtime.settleNativeGeneration({ ...routeStatus(phase, 'committed', revision), ...target })).resolves.toBe('released')
        const database = getDatabase()
        const character = database.characters.find((value) => value.chaId === target.characterId)!
        expect(character.name).toBe('Renamed')
        // A stub shows only its catalog fields, and the stored record keeps the rest.
        expect(character.desc).toBe(kind === 'resident' ? 'Written description.' : undefined)
        if (kind === 'resident') expect(liveConversation().localLore).toEqual(lore)
        expect(database.personas[0].personaPrompt).toBe('Written persona.')
        expect(database.personaPrompt).toBe('Written persona.')

        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('native-records-adopted')
        const stored = (await store.readCharacter(target.characterId))!.value
        expect([stored.name, stored.desc]).toEqual(['Renamed', 'Written description.'])
        expect((await store.readConversation(target.characterId, target.conversationId))!.value.localLore).toEqual(lore)
        expect((await store.readRoot()).value.personas[0].personaPrompt).toBe('Written persona.')
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('stores a windowed lore append beside a send that writes the lore, then adopts both', async () => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
        const resident = () => getDatabase().characters[1]
        const key = JSON.stringify(['character', TARGET.characterId, 'globalLore'])
        const nativeEntry = { key: 'native', secondkey: '', insertorder: 100, comment: '', content: 'Native lore', mode: 'normal' as const, alwaysActive: false, selective: false }
        const pageEntry = { ...nativeEntry, key: 'page', content: 'Imported lore' }
        await runtime.mutateCharacterDetailFields(TARGET.characterId, 'seed-creator-quote', ({ character }) => {
            character.creatorNotes = 'Synthetic creator notes'
            character.removedQuotes = false
        }, resident)
        const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
        const access = createPluginDatabaseAccess({
            ...runtime, owner: context.pluginName, getLiveRuntime: () => runtime,
            getPersistentRevision: () => runtime.revision, flushPendingData: runtime.flushPendingDataLocally,
            getCompatibilityDatabase: getDatabase,
            getSelectedCharacterId: () => getDatabase().characters[get(selectedCharID)]?.chaId ?? null,
            reportIdentityReplacementRejected: () => { throw new Error('Unexpected identity replacement') },
            readPluginStorageSnapshot: async () => { throw new Error('Unexpected storage read') },
            snapshot: value => structuredClone(value),
        })
        disposers.push(() => access.closeReadBaselines())
        const draft = (await access.getCurrentCharacter(context))!
        expect(draft.removedQuotes).toBe(false)
        const fullReads: { mock: { calls: unknown[][] } }[] = [vi.spyOn(store, 'readConversation'), vi.spyOn(store, 'materializeDatabase')]
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async (revision) => {
            const lease = await acquire(revision)
            fullReads.push(vi.spyOn(lease, 'readConversation'))
            return lease
        })
        runtime.installNativeGenerationGuard(ticket(), TARGET, [key])
        await runtime.mutateCharacterDetailFields(TARGET.characterId, 'remove-creator-quote', ({ character }) => {
            character.removedQuotes = true
        }, resident)
        await runtime.mutateCharacterDetailFields(TARGET.characterId, 'unchanged-lore', ({ character }) => {
            character.globalLore = [...character.globalLore]
        }, resident)
        await runtime.mutateCharacterDetailFields(TARGET.characterId, 'edit-description', ({ character }) => {
            character.desc = 'Page description'
        }, resident)
        expect(native.cancels).toEqual([])
        const before = (await store.readCharacter(TARGET.characterId))!
        expect(before.value.desc).toBe('Page description')

        await expect(runtime.mutateCharacterDetailFields(TARGET.characterId, 'import-character-lore', ({ character }) => {
            character.globalLore = [...character.globalLore, pageEntry]
        }, resident)).resolves.toBe(true)
        const appended = (await store.readCharacter(TARGET.characterId))!
        expect(appended.value.globalLore).toEqual([pageEntry])
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
        const { revision } = await store.commit({ expectedRevision: appended.revision,
            unitMutations: [{ type: 'set', key, value: [nativeEntry, pageEntry] }],
        })
        native.proofs.set('1', proofAt(revision, 'cancelled', [key]))
        await expect(runtime.settleNativeGeneration(routeStatus('cancelled', 'none', revision))).resolves.toBe('released')
        expect(resident().globalLore, 'lore append after adoption').toEqual([nativeEntry, pageEntry])

        const viewport = runtime.getActiveConversationViewportSource()
        draft.chats[0].note = 'Plugin note'
        await access.setCurrentCharacter(draft, context)
        expect(runtime.getActiveConversationViewportSource(), 'V3 note after lore adoption').toBe(viewport)

        getDatabase().username = 'After import'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-lore-import')
        expect((await store.readCharacter(TARGET.characterId))!.value, 'V3 preserves removedQuotes and adopted lore').toMatchObject({
            desc: 'Page description', globalLore: [nativeEntry, pageEntry],
            creatorNotes: 'Synthetic creator notes', removedQuotes: true,
        })
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        expect(fullReads.flatMap(read => read.mock.calls)).toEqual([])
        expect(native.cancels).toEqual([])
        const stored = (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value
        expect(stored.note).toBe('Plugin note')
        expect(stored.message).toEqual(draft.chats[0].message)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([false, true])('keeps a completed tool call and a concurrent page edit on rowless cancellation (windowed=%s)', async windowed => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        liveConversation().toolCalls = { other: toolRecord('other', '1d6'), edited: toolRecord('edited', '1d4') }
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('edit-tool-record')
        const completed = toolRecord('finished', '1d20')
        const { revision } = await store.commit({
            expectedRevision: (await store.readRoot()).revision,
            unitMutations: [{ type: 'set', key: TOOLS_KEY, value: { other: toolRecord('other', '1d6'), edited: toolRecord('edited', '1d4'), finished: completed } }],
        })
        // The page has not saved this edit when the ticket ends.
        liveConversation().toolCalls!.edited = toolRecord('edited', '1d8')
        runtime.markPersistentDataDirty(1)
        native.proofs.set('1', proofAt(revision, 'cancelled', [TOOLS_KEY]))
        await expect(runtime.settleNativeGeneration(routeStatus('cancelled', 'none', revision))).resolves.toBe('released')
        await runtime.flushPendingDataLocally('edit-tool-record-again')
        const expected = { other: toolRecord('other', '1d6'), edited: toolRecord('edited', '1d8'), finished: completed }
        expect(liveConversation().toolCalls).toEqual(expected)
        const stored = (await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))!.value
        expect(stored.conversation.toolCalls).toEqual(expected)
        expect(stored.totalMessages).toBe(2)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each(['active', 'status'] as const)('releases a preparation-only persona guard when a reloaded send reaches dispatch in %s', async when => {
        const { store } = await nativeRuntime()
        const personaKey = JSON.stringify(['persona', 'persona', 'personaPrompt'])
        const keys = [EFFECT_KEYS[0], personaKey]
        const active: NativeGenerationRouteStatus = {
            ...routeStatus('running', 'none'), dispatch: 'none',
            outputRecordKeys: [personaKey],
        }
        const issue = async (native: ReturnType<typeof createNativePort>): Promise<NativeGenerationRouteStatus> => {
            const { revision } = await store.commit({
                expectedRevision: (await store.readRoot()).revision,
                unitMutations: [
                    { type: 'set', key: EFFECT_KEYS[0], value: { ...getDatabase().statics, messages: 73 } },
                    { type: 'set', key: personaKey, value: 'Prepared persona.' },
                ],
            })
            native.proofs.set('1', { ...proofAt(revision, 'issued', keys), outputRecordKeys: [] })
            return { ...routeStatus('running', 'none', revision), dispatch: 'issued' }
        }
        let promptAtDrain: string | undefined
        const { runtime, native, sync, saveFailures, backgroundErrors } = await nativeRuntime({
            store, active: [active],
            prepare(native) {
                if (when === 'active') native.port.active = async () => [await issue(native)]
            },
            boundBeforeLoad: {
                deferredRows: [],
                protects() {
                    promptAtDrain = getDatabase().personas[0].personaPrompt
                    return true
                },
            },
        })
        if (when === 'active') expect(promptAtDrain).toBe('Prepared persona.')
        else native.publish(await issue(native))
        await vi.waitFor(() => expect(getDatabase().statics.messages).toBe(73))
        const { revision } = await store.readRoot()
        expect(getDatabase().personas[0].personaPrompt).toBe('Prepared persona.')
        expect(sync.announced).toEqual([[revision, 'edit']])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()

        getDatabase().personas[0].personaPrompt = 'Edited after dispatch.'
        runtime.markPersistentDataDirty(1)
        const flush = runtime.flushPendingDataLocally('reloaded-preparation-persona')
        try {
            await vi.waitFor(async () => expect((await store.readRoot()).value.personas[0].personaPrompt).toBe('Edited after dispatch.'))
            expect(runtime.getNativeGenerationGuards()).toHaveLength(1)
            expect(native.cancels).toEqual([])
        } finally {
            native.proofs.set('1', proofAt((await store.readRoot()).revision, 'cancelled', keys))
            native.publish(routeStatus('cancelled', 'none', revision))
            await flush
        }
        await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
        expect((await store.readRoot()).value.personas[0].personaPrompt).toBe('Edited after dispatch.')
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each(['none', 'issued'] as const)('stores a persona edit beside a send that was running before a reload, then shows what its reply wrote (dispatch %s)', async dispatch => {
        const key = JSON.stringify(['persona', 'persona', 'personaPrompt'])
        const active: NativeGenerationRouteStatus = { ...routeStatus('running', 'none'), dispatch, outputRecordKeys: [key] }
        const { runtime, native, store } = await nativeRuntime({ active: [active] })
        getDatabase().personas[0].personaPrompt = 'Edited after reload.'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('reloaded-output-persona')
        const saved = await store.readRoot()
        expect(saved.value.personas[0].personaPrompt).toBe('Edited after reload.')
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])

        const { revision } = await store.commit({ expectedRevision: saved.revision, unitMutations: [{ type: 'set', key, value: 'Edited after reload. And answered.' }] })
        native.proofs.set('1', proofAt(revision, 'cancelled', [key]))
        native.publish(routeStatus('cancelled', 'none', revision))
        await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
        expect(getDatabase().personas[0].personaPrompt).toBe('Edited after reload. And answered.')
        expect(native.cancels).toEqual([])
    })

    it('EDIT: saves an edit of the target at once and shows the reply beside it', async () => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        editFirstRow()
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('native-edit')
        expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])

        const revision = await commitNativeRow(store)
        native.proofs.set('1', proofAt(revision))
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        const expected = [['m1', 'edited m1'], ['m2', 'm2 row'], ['native-out', 'native reply']]
        expect(await storedRows(store)).toEqual(expected)
        expect(liveRows()).toEqual(expected)
        expect(native.cancels).toEqual([])
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([
        ['at its original position (duplicate ID)', 0, 'none'],
        ['at its original position (empty ID)', 2, 'reply'],
        ['of a message that shares its ID where native moved it', 0, 'move'],
    ] as const)('EDIT: saves a text edit that met a commit of the running send %s', async (_scenario, index, result) => {
        const first = row('shared', 'first')
        const second = row('shared', 'second')
        const disabled = { ...row('', 'disabled'), disabled: true }
        const user: Message = { role: 'user', data: 'question' }
        const { store, runtime, native, backgroundErrors } = await nativeRuntime({ initialRows: [first, second, disabled, user] })
        const normalized = { ...user, chatId: 'normalized' }
        await runtime.withPausedPersistentWrites('native-send', async token => {
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const { revision } = await store.commit({ expectedRevision: token.revision,
                conversations: [{ type: 'replace-range', ...TARGET, start: 3, deleteCount: 1, messages: [normalized] }] })
            await runtime.adoptNativeGenerationCommitInQueue(token, proofAt(revision, 'issued'))
        })
        const changes = indexChanges(store)
        const edited = liveConversation().message
        edited[index] = { ...edited[index], data: 'edited' }
        runtime.markPersistentDataDirty(1)
        const revision = result === 'move' ? (await store.commit({ expectedRevision: runtime.revision,
            conversations: [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 2, messages: [second, first] }] })).revision
            : result === 'reply' ? await commitNativeRow(store) : runtime.revision
        changes.push({ revision, key: { kind: 'conversation', key1: TARGET.characterId, key2: TARGET.conversationId } })
        native.proofs.set('1', proofAt(revision, 'issued'))
        await runtime.flushPendingDataLocally('edited-text')
        const expected: Message[] = [first, second, disabled, normalized]
        expected[index] = { ...expected[index], data: 'edited' }
        if (result === 'reply') expected.push(NATIVE_ROW)
        if (result === 'move') expected.splice(0, 2, expected[1], expected[0])
        expect(liveConversation().message).toEqual(expected)
        expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.message).toEqual(expected)
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
        expect(backgroundErrors).toEqual([])
    })

    it.each([
        'before the output commit',
        'across the output commit',
        'after the target is selected again',
    ] as const)('EDIT: rebases a windowed journal edit made %s from the baseline it was made against', async (order) => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
        // The native store maps the recorded baseline onto the history with the reply placed first.
        store.rebaseConversationHistory = async (request) => {
            expect([request.characterId, request.conversationId]).toEqual(['char-b', 'b-chat-1'])
            return { kind: 'mapped', originalCount: 2, currentCount: 3, spans: [{ originalStart: 0, currentStart: 1, count: 2 }] } satisfies ConversationHistoryMapping
        }
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        // The send keeps its target registered until the reply is adopted.
        const unregister = registerGeneratingConversation(TARGET)
        try {
            if (order === 'after the target is selected again') {
                await expect(runtime.activateConversation('b-chat-2')).resolves.toBe(true)
                await expect(runtime.activateConversation('b-chat-1')).resolves.toBe(true)
            }
            const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1'))
            // The output can land while the edit is open; the baseline it was opened on is superseded then.
            let revision = order === 'across the output commit' ? await commitNativeRow(store, { start: 0 }) : null
            expect(controller!.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
            controller!.release()
            // The save meets the output when that landed first, and precedes it otherwise.
            if (revision !== null) native.proofs.set('1', proofAt(revision))
            const flush = runtime.flushPendingDataLocally('native-windowed-edit')
            if (revision === null) {
                await flush
                expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
                revision = await commitNativeRow(store, { start: 0 })
                native.proofs.set('1', proofAt(revision))
            }
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
            await flush
        } finally {
            unregister()
        }
        const expected = [['native-out', 'native reply'], ['m1', 'edited m1'], ['m2', 'm2 row']]
        expect(await storedRows(store)).toEqual(expected)
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        expect(await selectedRows(runtime)).toEqual(expected)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(native.cancels).toEqual([])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('shows a failed cancel, which leaves the reply running, and only logs a failed release of its baseline', async () => {
        const { store, runtime, native, backgroundErrors } = await nativeRuntime({ windowed: true })
        const log = vi.spyOn(console, 'error').mockImplementation(() => {})
        try {
            const unreleased = new Error('Synthetic lost release')
            const uncancelled = new Error('Synthetic lost cancel')
            const acquire = store.acquireRevision.bind(store)
            store.acquireRevision = async revision => {
                store.acquireRevision = acquire
                const lease = await acquire(revision)
                vi.spyOn(lease, 'release').mockRejectedValue(unreleased)
                return lease
            }
            native.port.cancel = async () => { throw uncancelled }
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const closing = runtime.closeNativeGenerations(60_000)
            await vi.waitFor(() => expect(backgroundErrors).toEqual([uncancelled]))

            native.proofs.set('1', proofAt((await store.readRoot()).revision, 'cancelled', []))
            await expect(runtime.settleNativeGeneration(routeStatus('cancelled', 'none'))).resolves.toBe('released')
            await expect(closing).resolves.toEqual({ released: [ticket()], fenced: [] })
            await vi.waitFor(() => expect(log.mock.calls.map(call => call.at(-1))).toContain(unreleased))
            expect(backgroundErrors).toEqual([uncancelled])
        } finally { log.mockRestore() }
    })

    it('PLUG: stores the messages a plugin sets beside the running send, and the reply below them', async () => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        await runtime.commitPersistentUnitIntent('plugin-setChatToIndex', [], [], [{ ...TARGET, messages: [row('p1', 'plugin row')] }])
        expect(await storedRows(store)).toEqual([['p1', 'plugin row']])
        expect(liveRows()).toEqual([['p1', 'plugin row']])
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])

        const revision = await commitNativeRow(store)
        native.proofs.set('1', proofAt(revision))
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        expect(liveRows()).toEqual([['p1', 'plugin row'], ['native-out', 'native reply']])
        expect(native.cancels).toEqual([])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([
        { windowed: false, save: true }, { windowed: false, save: false },
        { windowed: true, save: true }, { windowed: true, save: false },
    ])('keeps variables that scripts and plugins write during a send without stopping it (windowed=$windowed, saved before each adoption=$save)', async ({ windowed, save }) => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
        const stored = async () => (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value
        // Scripts write through the session, or on the conversation itself while only a window of it is loaded.
        const set = (key: string, origin?: 'display') => {
            const session = runtime.getActiveConversationSession()
            expect(session === null).toBe(windowed)
            if (session) session.updateChatVariables(new Map([[key, 'page']]), { origin })
            else {
                (liveConversation().scriptstate ??= {})[`$${key}`] = 'page'
                runtime.markPersistentDataDirty(1)
            }
        }
        const commitNative = async (variables: Record<string, string>, more: Partial<WorkingSetCommit> = {}) => (await store.commit({
            expectedRevision: (await store.readRoot()).revision, ...more,
            unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { ...(await stored()).scriptstate, ...variables } }, ...more.unitMutations ?? []],
        })).revision
        await runtime.withPausedPersistentWrites('native-send', async (token) => {
            runtime.installNativeGenerationGuard(ticket(), TARGET, EFFECT_KEYS)
            const revision = await commitNative({ $prepared: 'native' }, { unitMutations: [{ type: 'set', key: EFFECT_KEYS[2], value: 'native memory' }] })
            set('whilePreparing', 'display')
            await runtime.adoptNativeGenerationCommitInQueue(token, proofAt(revision, 'issued', [VARIABLES_KEY, EFFECT_KEYS[2]]))
        })
        set('shown', 'display')
        if (save) await runtime.flushPendingDataLocally('variable-during-send')
        set('clicked')
        const session = runtime.getActiveConversationSession()
        if (session) {
            // A display listener commits its variables as an operation.
            const { message: _message, ...metadata } = JSON.parse(JSON.stringify(liveConversation()))
            session.applyOperation({ origin: 'display', expectedVersion: session.version, expectedMetadata: metadata,
                metadata: { ...metadata, scriptstate: { ...metadata.scriptstate, $listened: 'page' } } })
        }
        if (save) {
            await runtime.flushPendingDataLocally('variables-during-send')
            expect((await stored()).scriptstate).toMatchObject({ $shown: 'page', $clicked: 'page' })
            await runtime.commitPreparedUnitIntent('plugin-conversation-patch', async () => ({ conversations: [],
                unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { ...(await stored()).scriptstate, $plugin: 'page' } }] }))
            await runtime.commitPreparedUnitIntent('plugin-conversation-patch', async () => ({ unitMutations: [],
                conversations: [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 0, messages: [],
                    patch: { set: [], delete: [], scriptstate: { set: [['$patched', 'page']], delete: [] } } }] }))
        }
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])

        const revision = await commitNative({ $replied: 'native' }, { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [NATIVE_ROW] }] })
        native.proofs.set('1', proofAt(revision, 'completed', [MESSAGES_KEY, VARIABLES_KEY]))
        // An unsaved write loses the race to the reply and is saved once that is adopted.
        const flush = runtime.flushPendingDataLocally('variable-after-reply')
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        await flush
        const expected = { lastMemory: 'native memory', scriptstate: { $whilePreparing: 'page', $prepared: 'native', $shown: 'page', $clicked: 'page', $replied: 'native',
            ...session && { $listened: 'page' }, ...save && { $plugin: 'page', $patched: 'page' } } }
        expect(await stored()).toMatchObject(expected)
        expect(liveConversation()).toMatchObject(expected)
        expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
        expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
        expect(native.cancels).toEqual([])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    describe('messages stored beside a running send', () => {
        const conversationChange = (revision: DataRevision) =>
            ({ revision, key: { kind: 'conversation' as const, key1: TARGET.characterId, key2: TARGET.conversationId } })
        /** Adds a message below the last row the page shows, as the composer and the scripts of the page do. */
        const append = (runtime: PersistentDataRuntime, message: Message) => {
            const session = runtime.getActiveConversationSession()
            if (session) return void session.append(message)
            const { totalMessages } = runtime.captureSelectedConversationAuthority()!
            const controller = runtime.captureWindowedConversationMutationController(
                runtime.captureSelectedConversationTarget()!, { ...cloneConversationMetadata(liveConversation()), message: [] } as Chat, totalMessages)!
            expect(controller.applyRange(0, 0, [message], 'append')).toBe(true)
            controller.release()
        }
        /** Stores a change of the core with its change index and the proof that names it. */
        const nativeCommit = async (store: PersistentDataStore, native: Pick<Awaited<ReturnType<typeof nativeRuntime>>['native'], 'proofs'>,
            changes: ReturnType<typeof indexChanges>, change: Omit<WorkingSetCommit, 'expectedRevision'>, keys: string[], outputMessageId: string | null = null) => {
            const expectedRevision = (await store.readRoot()).revision
            changes.push(conversationChange(expectedRevision + 1))
            const { revision } = await store.commit({ expectedRevision, ...change })
            native.proofs.set('1', { ...proofAt(revision, 'issued', keys), outputMessageId })
            return revision
        }
        const running = (streaming: boolean): NativeGenerationRouteStatus =>
            ({ ...routeStatus('running', 'none'), dispatch: 'issued', messageId: 'native-out', streaming })
        const pluginAccess = (runtime: PersistentDataRuntime) => {
            const context = { pluginName: 'synthetic-plugin', signal: new AbortController().signal }
            const access = createPluginDatabaseAccess({
                ...runtime, owner: context.pluginName, getLiveRuntime: () => runtime,
                getPersistentRevision: () => runtime.revision, flushPendingData: runtime.flushPendingDataLocally,
                getCompatibilityDatabase: getDatabase,
                getSelectedCharacterId: () => getDatabase().characters[get(selectedCharID)]?.chaId ?? null,
                reportIdentityReplacementRejected: () => { throw new Error('Unexpected identity replacement') },
                readPluginStorageSnapshot: async () => { throw new Error('Unexpected storage read') },
                snapshot: value => structuredClone(value),
            })
            disposers.push(() => access.closeReadBaselines())
            return { access, context }
        }

        it.each([
            { windowed: false, streaming: false }, { windowed: false, streaming: true },
            { windowed: true, streaming: false }, { windowed: true, streaming: true },
        ])('keeps unsaved messages at their place by the reply over each commit of the send (windowed=$windowed, streaming=$streaming)', async ({ windowed, streaming }) => {
            const { store, runtime, native, saveFailures, backgroundErrors, takeovers } = await nativeRuntime({ windowed })
            native.port.stream = () => new Promise(() => {})
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            runtime.followNativeGenerationStream({ ...running(false), dispatch: 'none' })
            runtime.followNativeGenerationStream(running(streaming))
            const commitNative = (change: Omit<WorkingSetCommit, 'expectedRevision'>, keys: string[], outputMessageId: string | null = null) =>
                nativeCommit(store, native, changes, change, keys, outputMessageId)

            // The page saves each message only after the send has stored a commit of its own.
            await runtime.withPausedPersistentWrites('native-listener', async () => {
                append(runtime, row('p1', 'button row'))
                await commitNative({ unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { $listener: 'native' } }] }, [VARIABLES_KEY])
            })
            await runtime.flushPendingDataLocally('beside-listener')
            expect(await storedRows(store)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row'], ['p1', 'button row']])

            await runtime.withPausedPersistentWrites('native-output', async () => {
                append(runtime, row('p2', 'late button row'))
                await commitNative({ conversations: [{ type: 'replace-range', ...TARGET, start: streaming ? 2 : 3, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }] },
                    [VARIABLES_KEY, MESSAGES_KEY], 'native-out')
            })
            await runtime.flushPendingDataLocally('beside-output')
            const reply = ['native-out', 'native reply']
            const buttons = [['p1', 'button row'], ['p2', 'late button row']]
            const expected = [['m1', 'm1 row'], ['m2', 'm2 row'], ...streaming ? [reply, ...buttons] : [...buttons, reply]]
            expect(await storedRows(store)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(liveConversation().scriptstate).toEqual({ $listener: 'native' })

            // A row that is added once the reply is stored follows it.
            const revision = await runtime.withPausedPersistentWrites('native-output-script', async () => {
                append(runtime, row('p3', 'last row'))
                return commitNative({ unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { $listener: 'native', $output: 'native' } }] },
                    [VARIABLES_KEY, MESSAGES_KEY], 'native-out')
            })
            await runtime.flushPendingDataLocally('beside-output-script')
            native.proofs.set('1', { ...proofAt(revision, 'completed', [VARIABLES_KEY, MESSAGES_KEY]), outputMessageId: 'native-out' })
            await expect(runtime.settleNativeGeneration({ ...routeStatus('completed', 'committed', revision), messageId: 'native-out' })).resolves.toBe('released')
            expect(await storedRows(store)).toEqual([...expected, ['p3', 'last row']])
            expect(await selectedRows(runtime)).toEqual([...expected, ['p3', 'last row']])
            expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
            // A window finds its own rows and the awaited reply in the answer. Only the merge of another writer's commit reads more.
            if (windowed) expect(takeovers!.reads.filter(read => read.read === 'conversationWindow').length).toBeGreaterThan(0)
            expect(takeovers!.missed.filter(read => read.read === 'conversationWindow')).toEqual([])
            expect(takeovers!.open.size).toBe(0)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([false, true])('shows what a start trigger stored before its wait, and renders the rows that read it (windowed=%s)', async windowed => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            await selectedRows(runtime)
            const steady = runtime.getActiveConversationViewportSource()!.snapshot().rowAt(1)!
            const rows = watchDisplayRows(['waiting', 'steady'])
            try {
                const revision = await nativeCommit(store, native, changes,
                    { unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { $waiting: 'yes' } }] }, [])
                native.proofs.set('1', proofAt(revision, 'preparing', []))
                runtime.followNativeGenerationCommit(ticket(), revision)
                await vi.waitFor(() => expect(rows.rendered()).toEqual([true, false]))
                // A proof without named units cannot rule out a message edit in a window.
                if (!windowed) expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(1)).toBe(steady)
            } finally {
                rows.dispose()
            }
            expect(liveConversation().scriptstate).toEqual({ $waiting: 'yes' })
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([false, true])('keeps a reply that is stored while the page reads the commit before it (windowed=%s)', async windowed => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            native.port.stream = () => new Promise(() => {})
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            runtime.followNativeGenerationStream(running(false))
            const variables = { type: 'set' as const, key: VARIABLES_KEY, value: { $listener: 'native' } }
            let first: DataRevision | undefined
            await runtime.withPausedPersistentWrites('native-listener', async () => {
                append(runtime, row('p1', 'button row'))
                first = await nativeCommit(store, native, changes, { unitMutations: [variables] }, [VARIABLES_KEY])
            })
            const acquire = vi.mocked(store.acquireRevision).getMockImplementation()!
            let stored = false
            vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
                if (revision === first && !stored) {
                    stored = true
                    await commitReply()
                }
                return acquire(revision)
            })
            const commitReply = () => nativeCommit(store, native, changes,
                { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }] },
                [VARIABLES_KEY, MESSAGES_KEY], 'native-out')
            await runtime.flushPendingDataLocally('beside-two-commits')
            expect(stored).toBe(true)
            const expected = [['m1', 'm1 row'], ['m2', 'm2 row'], ['p1', 'button row'], ['native-out', 'native reply']]
            expect(await storedRows(store)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each(['an edit of an older message', 'a button row'] as const)('keeps %s that is not saved while a commit of the reply refuses the lease of the rows it was made on', async change => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const editor = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1'))
            const storeReply = (data: string, deleteCount: number) => nativeCommit(store, native, changes,
                { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount, messages: [row('native-out', data)] }] }, [MESSAGES_KEY], 'native-out')
            await storeReply('one picture', 0)
            await runtime.adoptNativeGenerationCommit(native.proofs.get('1')!)

            // The second picture is stored before the page can lease what its own save made the baseline.
            const saved = runtime.revision + 1
            const acquire = vi.mocked(store.acquireRevision).getMockImplementation()!
            const refused: DataRevision[] = []
            let again: Promise<DataRevision> | undefined
            vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
                if (revision === saved && runtime.captureSelectedConversationAuthority()?.storeRevision === saved) await (again ??= storeReply('two pictures', 1))
                return acquire(revision).catch(error => { refused.push(revision); throw error })
            })
            append(runtime, row('p1', 'saved row'))
            await runtime.flushPendingDataLocally('before-second-picture')
            await vi.waitFor(() => expect(refused).toContain(saved))
            if (change === 'a button row') append(runtime, row('p2', 'button row'))
            else expect(editor!.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
            editor!.release()

            const revision = await again!
            native.proofs.set('1', { ...proofAt(revision), outputMessageId: 'native-out' })
            await expect(runtime.settleNativeGeneration({ ...routeStatus('completed', 'committed', revision), messageId: 'native-out' })).resolves.toBe('released')
            await runtime.flushPendingDataLocally('after-second-picture')
            const button = change === 'a button row'
            const expected = [['m1', button ? 'm1 row' : 'edited m1'], ['m2', 'm2 row'], ['native-out', 'two pictures'], ['p1', 'saved row'], ...button ? [['p2', 'button row']] : []]
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(await storedRows(store)).toEqual(expected)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
            const reopened = await nativeRuntime({ store, windowed: true })
            expect(await selectedRows(reopened.runtime)).toEqual(expected)
        })

        it.each([
            { change: 'rename', interaction: false }, { change: 'rename', interaction: true }, { change: 'folder', interaction: false },
            { change: 'order', interaction: false }, { change: 'import', interaction: false }, { change: 'removal', interaction: false },
        ] as const)('stores a windowed chat list $change over the reply commit (unsaved interaction time=$interaction)', async ({ change, interaction }) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const listed = (character: { chatFolders?: { id?: string }[]; chats: Chat[]; lastInteraction?: number }) => ({
                folders: character.chatFolders?.map((folder) => folder.id), lastInteraction: character.lastInteraction,
                chats: character.chats.map(({ id, name, folderId }) => [id, name, folderId]),
            })
            const [answered, sibling] = [['b-chat-1', 'b-chat-1', undefined], ['b-chat-2', 'b-chat-2', undefined]]
            const expected = {
                folders: change === 'folder' ? ['folder'] : [], lastInteraction: interaction ? 4242 : undefined,
                chats: {
                    rename: [['b-chat-1', 'renamed', undefined], sibling],
                    folder: [answered, ['b-chat-2', 'b-chat-2', 'folder']],
                    order: [sibling, answered],
                    import: [['imported', 'imported', undefined], answered, sibling],
                    removal: [answered],
                }[change],
            }
            expect(runtime.editWindowedChatList(runtime.captureSelectedConversationTarget()!, (character) => {
                const [open, other] = character.chats
                if (change === 'rename') open.name = 'renamed'
                else if (change === 'folder') {
                    character.chatFolders = [{ id: 'folder', name: 'Folder', folded: false }]
                    other.folderId = 'folder'
                } else if (change === 'order') character.chats = [other, open]
                else if (change === 'import') character.chats = [chat('imported', [row('i1')]) as unknown as Chat, open, other]
                else character.chats = [open]
                return null
            })).toMatchObject({ kind: 'applied' })
            if (interaction) {
                expect(runtime.recordSelectedCharacterLastInteraction(runtime.captureSelectedConversationAuthority()!, undefined, 4242)).toBe(true)
            }
            const revision = await nativeCommit(store, native, changes,
                { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }] },
                [MESSAGES_KEY], 'native-out')
            await runtime.flushPendingDataLocally('chat-list-change')
            native.proofs.set('1', { ...proofAt(revision), outputMessageId: 'native-out' })
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
            await runtime.flushPendingDataLocally('after-chat-list-change')
            expect(listed((await store.materializeDatabase()).characters[1])).toEqual(expected)
            expect(listed(getDatabase().characters[1])).toEqual(expected)
            if (change === 'import') expect(await storedRows(store, 'imported')).toEqual([['i1', 'i1 row']])
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([false, true])('keeps the reply when a save of another chat met it first (windowed=%s)', async windowed => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            await nativeCommit(store, native, changes,
                { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }] },
                [MESSAGES_KEY], 'native-out')
            await runtime.mutateConversationBinding('char-a', 'a-chat', { bindedPersona: 'synthetic-persona' }, () => {})
            append(runtime, row('p1', 'button row'))
            await runtime.flushPendingDataLocally('after-another-chat')
            const expected = [['m1', 'm1 row'], ['m2', 'm2 row'], ['native-out', 'native reply'], ['p1', 'button row']]
            expect(await storedRows(store)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect((await store.readConversation('char-a', 'a-chat'))!.value.bindedPersona).toBe('synthetic-persona')
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each((['before the deletion', 'while the deletion is stored'] as const).flatMap(when => [{ when, windowed: false }, { when, windowed: true }]))(
            'deletes another character although the send stores its reply $when (windowed=$windowed)', async ({ when, windowed }) => {
                const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
                const changes = indexChanges(store)
                runtime.installNativeGenerationGuard(ticket(), TARGET)
                const reply = () => nativeCommit(store, native, changes,
                    { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }] },
                    [MESSAGES_KEY], 'native-out')
                if (when === 'before the deletion') await reply()
                else {
                    const commit = store.commit.bind(store)
                    let stored = false
                    vi.spyOn(store, 'commit').mockImplementation(async input => {
                        if (!stored && input.unitMutations?.some(({ type }) => type === 'delete')) {
                            stored = true
                            await reply()
                        }
                        return commit(input)
                    })
                }
                await expect(runtime.deletePersistentCharacters(['char-a'], 'character-removal')).resolves.toBe(1)
                expect(await store.readCharacter('char-a')).toBeNull()
                expect(getDatabase().characters.map(({ chaId }) => chaId)).toEqual(['char-b'])
                expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
                expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
                expect(saveFailures).toEqual([])
                expect(backgroundErrors).toEqual([])
            })

        it.each([false, true])('runs a change of the presets once when the save before it met a commit of the send (windowed=%s)', async windowed => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            await runtime.withPausedPersistentWrites('native-listener', async () => {
                append(runtime, row('p1', 'button row'))
                await nativeCommit(store, native, changes, { unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { $listener: 'native' } }] }, [VARIABLES_KEY])
            })
            const change = vi.fn(({ presets }: { presets: { name?: string }[] }) => { presets[0].name = 'renamed' })
            await runtime.mutatePersistentPresets('synthetic-preset', change)
            expect(change).toHaveBeenCalledOnce()
            expect((await store.queryPresets()).items[0].name).toBe('renamed')
            expect(await storedRows(store)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row'], ['p1', 'button row']])
            expect(liveConversation().scriptstate).toEqual({ $listener: 'native' })
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('shows a same-size edit from another window when a send proof names only its earlier variable change', async () => {
            const { store, runtime, native } = await nativeRuntime({ windowed: true })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const first = await nativeCommit(store, native, changes,
                { unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: { $waiting: 'yes' } }] }, [VARIABLES_KEY])
            await runtime.adoptNativeGenerationCommit(proofAt(first, 'preparing', [VARIABLES_KEY]))
            expect(await selectedRows(runtime)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
            const { revision } = await store.commit({ expectedRevision: first,
                conversations: [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 1, messages: [row('m1', 'other text')] }] })
            changes.push(conversationChange(revision))
            // A send proof names its effects but reports the current head, including the other write.
            await runtime.adoptNativeGenerationCommit(proofAt(revision, 'issued', [VARIABLES_KEY]))
            expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(0)?.message.data).not.toBe('m1 row')
            expect(await selectedRows(runtime)).toEqual([['m1', 'other text'], ['m2', 'm2 row']])
        })

        it('shows the row that another window changed below a commit of the send that names no message', async () => {
            const { store, runtime } = await nativeRuntime({ windowed: true })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            expect(await selectedRows(runtime)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
            const other = await store.commit({ expectedRevision: runtime.revision,
                conversations: [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 1, messages: [row('m1', 'other window text')] }] })
            const { revision } = await store.commit({ expectedRevision: other.revision, rootMutations: [{ type: 'set', key: 'zoomsize', value: 173 }] })
            changes.push(conversationChange(other.revision), { revision, key: { kind: 'root', key1: '', key2: '' } })
            await runtime.adoptNativeGenerationCommit({ ...proofAt(revision, 'issued', [JSON.stringify(['root', 'zoomsize'])]), outputMessageId: null })
            // The rows read before that are dropped, so the screen asks for them again.
            expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(0)).toBeUndefined()
            expect(await selectedRows(runtime)).toEqual([['m1', 'other window text'], ['m2', 'm2 row']])
            expect(getDatabase().zoomsize).toBe(173)
        })

        it.each([
            { windowed: false, retried: false }, { windowed: true, retried: false }, { windowed: true, retried: true },
        ])('takes what another window stored below a commit of the send, and saves its own edit beside both (windowed=$windowed, retried=$retried)', async ({ windowed, retried }) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const changes = indexChanges(store)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const other = await store.commit({ expectedRevision: runtime.revision,
                rootMutations: [{ type: 'set', key: 'zoomsize', value: 173 }],
                conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [row('w1', 'other window row')] }] })
            const revision = await commitNativeRow(store)
            changes.push({ revision: other.revision, key: { kind: 'root', key1: '', key2: '' } },
                conversationChange(other.revision), conversationChange(revision))
            native.proofs.set('1', { ...proofAt(revision, 'issued'), outputMessageId: 'native-out' })
            let failed = false
            if (retried) {
                // The page holds the new rows already, but not yet the setting, when a read fails.
                const acquire = vi.mocked(store.acquireRevision).getMockImplementation()!
                vi.spyOn(store, 'acquireRevision').mockImplementation(async value => {
                    const lease = await acquire(value)
                    const read = lease.readConversationMetadata.bind(lease)
                    vi.spyOn(lease, 'readConversationMetadata').mockImplementation(async (...args) => {
                        if (failed || runtime.revision !== revision) return read(...args)
                        failed = true
                        throw new Error('Synthetic read failure')
                    })
                    return lease
                })
            }
            if (windowed) {
                const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1'))
                expect(controller!.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
                controller!.release()
            } else editFirstRow()
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('beside-another-window')
            expect(failed).toBe(retried)
            const expected = [['m1', 'edited m1'], ['m2', 'm2 row'], ['w1', 'other window row'], ['native-out', 'native reply']]
            expect(await storedRows(store)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(getDatabase().zoomsize).toBe(173)
            expect((await store.readRoot()).value.zoomsize).toBe(173)
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([
            { windowed: false, away: false }, { windowed: true, away: false }, { windowed: true, away: true },
        ])('keeps the reply that was stored after a plugin read the chat it writes back (windowed=$windowed, another chat open=$away)', async ({ windowed, away }) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const changes = indexChanges(store)
            const { access, context } = pluginAccess(runtime)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const draft = (await access.getChatFromIndex(1, 0, context))!
            if (away) await expect(runtime.activateConversation('b-chat-2')).resolves.toBe(true)
            const revision = await commitNativeRow(store)
            changes.push(conversationChange(revision))
            native.proofs.set('1', { ...proofAt(revision, 'issued'), outputMessageId: 'native-out' })
            draft.message[0] = { ...draft.message[0], data: 'edited by a plugin' }
            draft.message.push(row('p1', 'plugin row'))
            await access.setChatToIndex(1, 0, draft, context)
            const expected = [['m1', 'edited by a plugin'], ['m2', 'm2 row'], ['p1', 'plugin row'], ['native-out', 'native reply']]
            expect(new Set((await storedRows(store)).map(value => value.join()))).toEqual(new Set(expected.map(value => value.join())))
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
            native.proofs.set('1', { ...proofAt((await store.readRoot()).revision, 'completed'), outputMessageId: 'native-out' })
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
            if (away) await expect(runtime.activateConversation('b-chat-1')).resolves.toBe(true)
            expect(await selectedRows(runtime)).toEqual(await storedRows(store))
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each((['a row', 'the list', 'a list with a part of the reply', 'a list with the reply it read', 'a list with an edit of the reply it read'] as const).flatMap(change => [
            { change, windowed: false, away: false }, { change, windowed: true, away: false }, { change, windowed: true, away: true },
        ]))('keeps the reply of a running send in a chat that a plugin patches ($change, windowed=$windowed, another chat open=$away)', async ({ change, windowed, away }) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const changes = indexChanges(store)
            const { access, context } = pluginAccess(runtime)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const read = async () => (await access.getChatFromIndex(1, 0, context))!.message
            let message = await read()
            if (away) await expect(runtime.activateConversation('b-chat-2')).resolves.toBe(true)
            let revision = await commitNativeRow(store)
            changes.push(conversationChange(revision))
            native.proofs.set('1', { ...proofAt(revision, 'issued'), outputMessageId: 'native-out' })
            const seen = change.endsWith('the reply it read'), edits = change === 'a list with an edit of the reply it read'
            if (seen) {
                await expect(runtime.adoptNativeTargetCommits(TARGET)).resolves.toBe('released')
                message = await read()
                // An output script gives the stored reply another text before the plugin writes.
                revision = await nativeCommit(store, native, changes,
                    { conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 1, messages: [row('native-out', 'newer reply')] }] }, [MESSAGES_KEY], 'native-out')
                await expect(runtime.adoptNativeTargetCommits(TARGET)).resolves.toBe('released')
            }
            const list = ['characters', 1, 'chats', 0, 'message'], edited = { ...message[0], data: 'edited by a plugin' }
            const reply = edits ? { ...message[2], data: 'edited reply' } : seen ? message[2] : row('native-out', 'native')
            await access.patchDatabase([change === 'a row' ? { op: 'replace', path: [...list, 0, 'data'], value: edited.data } : { op: 'replace', path: list,
                value: [edited, message[1], ...change === 'the list' ? [] : [reply]] }], { allowedKeys: ['characters'], readOnlyPaths: [] }, context)
            const expected = [['m1', 'edited by a plugin'], ['m2', 'm2 row'], ['native-out', edits ? 'edited reply' : seen ? 'newer reply' : 'native reply']]
            expect(await storedRows(store)).toEqual(expected)
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
            native.proofs.set('1', { ...proofAt((await store.readRoot()).revision, 'completed'), outputMessageId: 'native-out' })
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
            if (away) await expect(runtime.activateConversation('b-chat-1')).resolves.toBe(true)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each((['adds a row', 'edits the row', 'edits the row after another writer did'] as const).flatMap(change => [false, true].map(windowed => ({ change, windowed }))))(
            'stores what a plugin changes in a chat whose row got its ID from the send ($change, windowed=$windowed)', async ({ change, windowed }) => {
                const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed, initialRows: [row('m1'), { role: 'char', data: 'question' }] })
                const changes = indexChanges(store)
                const { access, context } = pluginAccess(runtime)
                const draft = (await access.getChatFromIndex(1, 0, context))!
                const save = () => access.setChatToIndex(1, 0, draft, context)
                const replaceRow = (data: string) => nativeCommit(store, native, changes,
                    { conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: 1, messages: [row('given', data)] }] }, [MESSAGES_KEY])
                runtime.installNativeGenerationGuard(ticket(), TARGET)
                await replaceRow('question')
                const expected: [unknown, string][] = [['m1', 'm1 row'], ['given', 'question']]
                if (change === 'adds a row') {
                    draft.message.push({ role: 'char', data: 'plugin row' })
                    expected.push([expect.any(String), 'plugin row'])
                } else {
                    if (change === 'edits the row after another writer did') {
                        draft.message[0].data = expected[0][1] = 'first edit'
                        await save()
                        await replaceRow('changed by another writer')
                    }
                    draft.message[1].data = expected[1][1] = 'edited by a plugin'
                }
                await save()
                expect(await storedRows(store)).toEqual(expected)
                expect(await selectedRows(runtime)).toEqual(expected)
                expect(saveFailures).toEqual([])
                expect(backgroundErrors).toEqual([])
            })
    })

    it('adopts the effects of a preparation that a User stop ended beside a saved edit', async () => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET, [...EFFECT_KEYS, VARIABLES_KEY])
        editFirstRow()
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('native-user-then-edit')
        const { revision } = await store.commit({ expectedRevision: (await store.readRoot()).revision,
            unitMutations: [{ type: 'set', key: EFFECT_KEYS[0], value: { ...getDatabase().statics, messages: 73 } }] })
        native.proofs.set('1', proofAt(revision, 'cancelled', [EFFECT_KEYS[0]]))
        const settled: NativeGenerationRouteStatus & { readonly cancelDecision: 'user' } = { ...routeStatus('cancelled', 'none', revision), cancelDecision: 'user' }
        await expect(runtime.settleNativeGeneration(settled)).resolves.toBe('released')
        expect(getDatabase().statics.messages).toBe(73)
        expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
        expect(liveRows()).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
        expect(native.cancels).toEqual([])
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([
        { windowed: false, terminal: 'failed' }, { windowed: true, terminal: 'failed' },
        { windowed: false, terminal: 'cancelled' }, { windowed: true, terminal: 'cancelled' },
    ] as const)('preserves effects and later foreign variables through saves and $terminal settlement (windowed=$windowed)', async ({ windowed, terminal }) => {
        const { store, runtime, native, sync, saveFailures, backgroundErrors } = await nativeRuntime({ windowed, sync: true })
        const statics = { messages: 41, imports: 3 }
        const effectKeys = [...EFFECT_KEYS, VARIABLES_KEY]
        const nativeVariables = { $__internal_ka_synthetic: 'true', other: 'preserved' }
        const issuedVariables = terminal === 'cancelled'
            ? { ...nativeVariables, $__internal_ka_synthetic: 'foreign before issued', $unrelated: 'foreign' } : nativeVariables
        let issued: DataRevision | undefined
        await runtime.withPausedPersistentWrites('native-send', async (token) => {
            runtime.installNativeGenerationGuard(ticket(), TARGET, effectKeys)
            const { revision } = await store.commit({
                expectedRevision: token.revision,
                rootMutations: [{ type: 'set', key: 'statics', value: statics }],
                unitMutations: [{ type: 'set', key: EFFECT_KEYS[1], value: 1700 }, { type: 'set', key: EFFECT_KEYS[2], value: 'native memory' },
                    { type: 'set', key: VARIABLES_KEY, value: nativeVariables }],
            })
            if (terminal === 'cancelled') {
                await store.commit({ expectedRevision: revision, unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: issuedVariables }] })
            }
            await runtime.adoptNativeGenerationCommitInQueue(token, proofAt(revision, 'issued', effectKeys))
            // The Issued writes are published as an edit at once, without a drain.
            issued = runtime.revision
            expect(sync.announced).toEqual([[issued, 'edit']])
        })
        expect(sync.drains).toEqual([])
        expect(getDatabase().statics).toEqual(statics)
        expect(getDatabase().characters[1].lastInteraction).toBe(1700)
        expect(liveConversation().lastMemory).toBe('native memory')
        expect(liveConversation().scriptstate).toEqual(issuedVariables)

        // A character import during the wait counts itself in the root record the send also wrote.
        getDatabase().statics.imports += 1
        getDatabase().username = 'Edited during the wait'
        runtime.markPersistentDataDirty(1)
        let flushed = false
        const flush = runtime.flushPendingDataLocally('unrelated-root-edit').then(() => { flushed = true })
        await vi.waitFor(() => expect(flushed).toBe(true))
        await flush
        expect((await store.readRoot()).value).toMatchObject({ username: 'Edited during the wait', statics: { messages: 41, imports: 4 } })
        expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.scriptstate).toEqual(issuedVariables)
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])

        const proofRevision = (await store.readRoot()).revision
        const terminalVariables = { ...issuedVariables, $__internal_ka_synthetic: 'foreign before terminal', $later: 'retained' }
        await store.commit({ expectedRevision: proofRevision, unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: terminalVariables }] })
        native.proofs.set('1', proofAt(proofRevision, terminal, effectKeys))
        await expect(runtime.settleNativeGeneration(routeStatus(terminal, 'none', proofRevision))).resolves.toBe('released')
        // A ticket that committed no reply is published as an edit once the receives deferred for it drained.
        await vi.waitFor(() => expect(sync.announced).toEqual([[issued, 'edit'], [runtime.revision, 'edit']]))
        expect(sync.drains).toEqual([expect.objectContaining({ bindingAuthority: 'synthetic-target' })])
        expect(liveConversation().scriptstate).toEqual(terminalVariables)
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        const afterAdoptionVariables = { ...terminalVariables, $__internal_ka_synthetic: 'foreign after terminal adoption', $latest: 'retained' }
        await store.commit({ expectedRevision: (await store.readRoot()).revision,
            unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: afterAdoptionVariables }] })
        getDatabase().username = 'Edited after settlement'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-variable-settlement')
        expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.scriptstate).toEqual(afterAdoptionVariables)
        expect((await store.readRoot()).value.username).toBe('Edited after settlement')
        expect(native.cancels).toEqual([])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([
        { field: 'supaMemoryData', terminal: 'cancelled', windowed: false },
        { field: 'supaMemoryData', terminal: 'cancelled', windowed: true },
        { field: 'hypaV2Data', terminal: 'cancelled', windowed: false },
        { field: 'hypaV2Data', terminal: 'cancelled', windowed: true },
        { field: 'hypaV3Data', terminal: 'cancelled', windowed: false },
        { field: 'hypaV3Data', terminal: 'cancelled', windowed: true },
        { field: 'hypaV3Data', terminal: 'failed', windowed: false },
        { field: 'hypaV3Data', terminal: 'failed', windowed: true },
    ] as const)('keeps Send $field through the next conversation save after $terminal (windowed=$windowed)', async ({ field, terminal, windowed }) => {
        const { store, runtime, native } = await nativeRuntime({ windowed })
        const key = JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, field])
        const summary = {
            supaMemoryData: 'new summary',
            hypaV2Data: {
                lastMainChunkID: 1,
                mainChunks: [{ id: 1, text: 'new summary', chatMemos: ['m1'], lastChatMemo: 'm1' }],
                chunks: [{ mainChunkID: 1, text: 'new summary' }],
            },
            hypaV3Data: {
                summaries: [{ text: 'new summary', chatMemos: ['m1'], isImportant: true, tags: ['synthetic'] }],
                extension: { enabled: true },
            },
        }[field]
        if (field === 'hypaV2Data') liveConversation().hypaV2Data = { lastMainChunkID: 0, mainChunks: [], chunks: [] }
        else if (field === 'hypaV3Data') liveConversation().hypaV3Data = { summaries: [] }
        else liveConversation().supaMemoryData = 'old summary'
        liveConversation().lastMemory = 'old marker'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('before-native-summary')
        await runtime.withPausedPersistentWrites('native-summary', async (token) => {
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const { revision } = await store.commit({ expectedRevision: token.revision,
                unitMutations: [{ type: 'set', key, value: summary }],
            })
            native.proofs.set('1', proofAt(revision, terminal, [key]))
        })
        const { revision } = await store.readRoot()
        await expect(runtime.settleNativeGeneration(routeStatus(terminal, 'none', revision))).resolves.toBe('released')
        expect(liveConversation()[field]).toEqual(summary)
        expect(liveConversation().lastMemory).toBe('old marker')
        liveConversation().note = 'Edited after settlement'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-native-summary')
        const saved = (await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value
        expect(saved[field]).toEqual(summary)
        expect(saved).toMatchObject({ lastMemory: 'old marker', note: 'Edited after settlement' })
    })

    describe('race loser', () => {
        /** A native commit that lands between a write's capture and its commit, with what native answers about it. */
        type Racer = (store: PersistentDataStore, commit: PersistentDataStore['commit'], expectedRevision: DataRevision) =>
            Promise<{ revision: DataRevision; key: ContentChangeKey; proof?: NativeGenerationProof }>
        const outputRacer: Racer = async (store, commit, expectedRevision) => ({
            revision: await commitNativeRow(store, { commit, expectedRevision }),
            key: { kind: 'conversation', key1: 'char-b', key2: 'b-chat-1' },
        })
        /** The output commit of a send that still runs, as one with output scripts does. */
        const runningRacer: Racer = async (...args) => {
            const raced = await outputRacer(...args)
            return { ...raced, proof: { ...proofAt(raced.revision, 'issued'), outputMessageId: 'native-out' } }
        }
        /** Lands the next racer before each raced commit attempt, and records the target rows each attempt saw. */
        function raceCommits(store: PersistentDataStore, native: ReturnType<typeof createNativePort>, raced: (input: WorkingSetCommit) => boolean, racers: readonly Racer[]) {
            const changes = indexChanges(store)
            const commit = store.commit.bind(store)
            const race = { revisions: [] as DataRevision[], attempts: [] as string[][] }
            vi.spyOn(store, 'commit').mockImplementation(async (input) => {
                if (raced(input)) {
                    race.attempts.push(liveConversation().message.map((message) => message.chatId!))
                    const racer = racers[race.attempts.length - 1]
                    if (racer) {
                        const change = await racer(store, commit, input.expectedRevision)
                        changes.push(change)
                        if (change.proof) native.proofs.set(change.proof.ticket.sequence, change.proof)
                        race.revisions.push(change.revision)
                    }
                }
                return commit(input)
            })
            return race
        }
        const rootCommit = (input: WorkingSetCommit) => input.root !== undefined || !!input.rootMutations?.length
        /** Native's output commit lands between a root flush's capture and its commit. */
        const raceRootFlush = (store: PersistentDataStore, native: ReturnType<typeof createNativePort>, racer = outputRacer) =>
            raceCommits(store, native, rootCommit, [racer])

        it.each(['field edit', 'field and list order edit'] as const)('retries an unrelated character %s only after adopting a competing native reply', async (kind) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const key = JSON.stringify(['character', TARGET.characterId, 'desc'])
            const race = raceCommits(store, native, input => input.unitMutations?.some(change => change.key === key) ?? false, [runningRacer])
            const resident = () => getDatabase().characters[1]
            const order = ['char-b', 'char-a']
            const edit = kind === 'field edit'
                ? runtime.mutateCharacterDetailFields(TARGET.characterId, 'edit-description', ({ character }) => {
                    character.desc = 'Page description'
                }, resident)
                : runtime.mutatePersistentCharacterDetail(TARGET.characterId, 'edit-description', ({ root, character }) => {
                    character.desc = 'Page description'
                    root.characterOrder = order
                }, { characterOrder: true })
            await expect(edit).resolves.toBe(true)
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
            native.proofs.set('1', proofAt(race.revisions[0]))
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', race.revisions[0]))).resolves.toBe('released')
            expect(race.attempts).toEqual([['m1', 'm2'], ['m1', 'm2', 'native-out']])
            expect(resident().desc).toBe('Page description')
            expect((await store.readCharacter(TARGET.characterId))!.value.desc).toBe('Page description')
            if (kind !== 'field edit') {
                expect((await store.readRoot()).value.characterOrder).toEqual(order)
                expect(getDatabase().characterOrder).toEqual(order)
            }
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each(['running', 'ended'] as const)('parks a flush that lost the race to the output commit and retries it once after adoption (%s send)', async (send) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const race = raceRootFlush(store, native, send === 'running' ? runningRacer : async (...args) => {
                const raced = await outputRacer(...args)
                return { ...raced, proof: proofAt(raced.revision) }
            })
            getDatabase().username = 'Raced root edit'
            runtime.markPersistentDataDirty(1)
            const flush = runtime.flushPendingDataLocally('race-loser')
            await vi.waitFor(() => expect(race.revisions).toHaveLength(1))
            const settle = async () => {
                native.proofs.set('1', proofAt(race.revisions[0]))
                await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', race.revisions[0]))).resolves.toBe('released')
            }
            // A send that ended is adopted by its settlement alone.
            if (send === 'ended') await settle()
            await flush
            if (send === 'running') {
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
                await settle()
            }
            // The retry is sent only once the output row is in the working set.
            expect(race.attempts).toEqual([['m1', 'm2'], ['m1', 'm2', 'native-out']])
            expect((await store.readRoot()).value.username).toBe('Raced root edit')
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('resumes a raced root flush for a plugin context read at issue while the target stays held', async () => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
            const plugin = createPluginDatabaseAccess({
                ...runtime,
                owner: 'synthetic-plugin',
                getPersistentRevision: () => runtime.revision,
                flushPendingData: runtime.flushPendingDataLocally,
                getCompatibilityDatabase: () => getDatabase(),
                getSelectedCharacterId: () => TARGET.characterId,
                reportIdentityReplacementRejected: () => {},
                readPluginStorageSnapshot: async () => ({}),
                snapshot: structuredClone,
            })
            const variables = { $translator: 'issued' }
            runtime.installNativeGenerationGuard(ticket(), TARGET, [VARIABLES_KEY])
            let targetReleased = false
            const target = runtime.waitForNativeGenerationTarget(TARGET).then(outcome => {
                targetReleased = true
                return outcome
            })
            const race = raceCommits(store, native, rootCommit, [async (_store, commit, expectedRevision) => {
                const { revision } = await commit({ expectedRevision, unitMutations: [{ type: 'set', key: VARIABLES_KEY, value: variables }] })
                return { revision, key: { kind: 'conversation', key1: TARGET.characterId, key2: TARGET.conversationId }, proof: proofAt(revision, 'issued', [VARIABLES_KEY]) }
            }])
            getDatabase().username = 'Edited before issue'
            runtime.markPersistentDataDirty(1)
            const flush = runtime.flushPendingDataLocally('raced-issue')
            await vi.waitFor(() => expect(race.revisions).toHaveLength(1))
            const issued = race.revisions[0]
            await runtime.adoptNativeGenerationCommit(proofAt(issued, 'issued', [VARIABLES_KEY]))

            // A replacer awaits this read before the native request can finish.
            let result: unknown
            const read = plugin.readConversationContext({
                target: TARGET, chatVariables: 'all',
                include: { character: false, lore: false, persona: false, globals: false },
            }, { allowPrivate: false })
            const pending = Promise.all([flush, read]).then(([, context]) => { result = context }, error => { result = error })
            try {
                await vi.waitFor(() => expect(result, 'plugin read before terminal').toMatchObject({ chatVariables: variables }))
                const root = await store.readRoot()
                expect(root.revision).toBeGreaterThan(issued)
                expect(root.value.username).toBe('Edited before issue')
                expect(result).toMatchObject({ revision: root.revision })
                expect(liveConversation().scriptstate).toEqual(variables)
                expect(targetReleased).toBe(false)
            } finally {
                const revision = await commitNativeRow(store)
                native.proofs.set('1', proofAt(revision, 'completed', [VARIABLES_KEY, MESSAGES_KEY]))
                await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
                await pending
            }
            await expect(target).resolves.toBe('released')
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([7, 8])('saves a flush that lost the race to running sends %i times, or fences it until a refresh adopts what it lost to', async (losses) => {
            const { store, runtime, native, saveFailures } = await nativeRuntime()
            const other = { characterId: 'char-a', conversationId: 'a-chat' }
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            runtime.installNativeGenerationGuard(ticket('2'), other)
            const otherKeys = [JSON.stringify(['messages', other.characterId, other.conversationId])]
            const otherRacer: Racer = async (_store, commit, expectedRevision) => {
                const { revision } = await commit({ expectedRevision, conversations: [{ type: 'replace-range', ...other, start: 1, deleteCount: 1, messages: [row('native-a', 'other reply')] }] })
                return { revision, key: { kind: 'conversation', key1: other.characterId, key2: other.conversationId },
                    proof: { ...proofAt(revision, 'issued', otherKeys), ticket: ticket('2') } }
            }
            const race = raceCommits(store, native, rootCommit, [runningRacer, ...Array<Racer>(losses - 1).fill(otherRacer)])
            getDatabase().username = 'Raced root edit'
            runtime.markPersistentDataDirty(1)
            const flush = runtime.flushPendingDataLocally('race-loser')
            const answered = ['m1', 'm2', 'native-out']
            if (losses < 8) {
                await flush
                expect(race.attempts).toEqual([['m1', 'm2'], ...Array(losses).fill(answered)])
                expect((await store.readRoot()).value.username).toBe('Raced root edit')
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'holding', cancelled: false }, { state: 'holding', cancelled: false }])
                expect(native.cancels).toEqual([])
                expect(saveFailures).toEqual([])
                return
            }
            await expect(flush).rejects.toBeInstanceOf(PersistentMutationFencedError)
            expect(race.attempts).toEqual([['m1', 'm2'], ...Array(losses - 1).fill(answered)])
            expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
            expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)
            expect((await store.readRoot()).value.username).not.toBe('Raced root edit')
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }, { ...other, state: 'holding' }])

            // While the ticket it lost to still runs, a refresh keeps the fence and the raced edit.
            native.publish({ ...routeStatus('running', 'none', null, '2'), ...other })
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
            expect(getDatabase().username).toBe('Raced root edit')
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }, { ...other, state: 'holding' }])

            const otherRevision = race.revisions.at(-1)!
            native.proofs.set('2', { ...proofAt(otherRevision, 'completed', otherKeys), ticket: ticket('2') })
            native.publish({ ...routeStatus('completed', 'committed', otherRevision, '2'), ...other })
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            await runtime.flushPendingDataLocally('race-loser-recovered-again')
            expect((await store.readRoot()).value.username).toBe('Raced root edit')
            expect(await storedRows(store, 'a-chat', 'char-a')).toEqual([['a1', 'a1 row'], ['native-a', 'other reply']])
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
        })

        it('parks a unit intent that lost the race to the output commit until the adoption', async () => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const race = raceCommits(store, native, (input) => input.conversations?.some((change) => change.type !== 'reorder' && change.conversationId === 'b-chat-2') ?? false, [runningRacer])
            await runtime.commitPersistentUnitIntent('plugin-setChatToIndex', [], [], [{ characterId: 'char-b', conversationId: 'b-chat-2', messages: [row('q1', 'other plugin row')] }])
            // The retry is sent only once the output row is in the working set.
            expect(race.attempts).toEqual([['m1', 'm2'], ['m1', 'm2', 'native-out']])
            expect(await storedRows(store, 'b-chat-2')).toEqual([['q1', 'other plugin row']])
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(liveRows()).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([false, true])('shows a unit intent and keeps the unsaved edit when the reply lands before its projection (windowed=%s)', async (windowed) => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const commit = store.commit.bind(store)
            let revision: DataRevision | undefined
            vi.spyOn(store, 'commit').mockImplementation(async (input) => {
                const result = await commit(input)
                if (revision === undefined) {
                    revision = await commitNativeRow(store, { commit })
                    liveConversation().note = 'unsaved note'
                }
                return result
            })
            await runtime.commitPersistentUnitIntent('plugin-chat-name', [{ type: 'set', key: JSON.stringify(['conversation', 'char-b', 'b-chat-1', 'name']), value: 'Plugin name' }])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(liveConversation()).toMatchObject({ name: 'Plugin name', note: 'unsaved note' })

            native.proofs.set('1', proofAt(revision!))
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision!))).resolves.toBe('released')
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-reply')
            expect((await store.readConversation('char-b', 'b-chat-1'))!.value).toMatchObject({ name: 'Plugin name', note: 'unsaved note' })
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('saves a row edit onto the moved rows when the reply lands before the projection of a unit intent', async () => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const commit = store.commit.bind(store)
            let revision: DataRevision | undefined
            vi.spyOn(store, 'commit').mockImplementation(async (input) => {
                const result = await commit(input)
                if (revision === undefined) {
                    revision = await commitNativeRow(store, { commit, start: 0 })
                    editFirstRow()
                }
                return result
            })
            await runtime.commitPersistentUnitIntent('plugin-chat-name', [{ type: 'set', key: JSON.stringify(['conversation', 'char-b', 'b-chat-1', 'name']), value: 'Plugin name' }])
            runtime.markPersistentDataDirty(1)
            const flush = runtime.flushPendingDataLocally('row-edit')
            await new Promise((resolve) => setTimeout(resolve, 0))
            native.proofs.set('1', proofAt(revision!))
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision!))).resolves.toBe('released')
            await flush
            const expected = [['native-out', 'native reply'], ['m1', 'edited m1'], ['m2', 'm2 row']]
            expect(await storedRows(store)).toEqual(expected)
            expect(liveRows()).toEqual(expected)
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('fences the parked flush when the adoption fails, keeping the edit for the retry', async () => {
            const { store, runtime, native } = await nativeRuntime()
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const race = raceRootFlush(store, native)
            getDatabase().username = 'Raced root edit'
            runtime.markPersistentDataDirty(1)
            const flush = runtime.flushPendingDataLocally('race-loser-fenced')
            await vi.waitFor(() => expect(race.revisions).toHaveLength(1))
            const settled = routeStatus('completed', 'committed', race.revisions[0])
            await expect(runtime.settleNativeGeneration(settled)).resolves.toBe('fenced')
            await expect(flush).rejects.toBeInstanceOf(PersistentMutationFencedError)
            expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
            expect(getDatabase().username).toBe('Raced root edit')
            expect((await store.readRoot()).value.username).not.toBe('Raced root edit')

            native.publish(settled)
            native.proofs.set('1', proofAt(race.revisions[0]))
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(liveRows()).toEqual([['m1', 'm1 row'], ['m2', 'm2 row'], ['native-out', 'native reply']])
            await runtime.flushPendingDataLocally('race-loser-recovered')
            expect((await store.readRoot()).value.username).toBe('Raced root edit')
            expect(runtime.getNativeGenerationGuards()).toEqual([])
        })
    })

    describe('LOST', () => {
        function installStoredReceive(store: PersistentDataStore, ipc: (command: string, args?: Record<string, unknown>) => Promise<unknown>) {
            vi.stubGlobal('__TAURI_INTERNALS__', { invoke: ipc })
            disposers.push(() => vi.unstubAllGlobals())
            const receive = new SqlitePersistentDataStore().nativeReceive
            Object.assign(store, { nativeReceive: receive })
            store.lwwBindingState = async () => ({ targetAuthority: '1' })
            return receive
        }
        /** A send to this chat whose reply the person does not wait for, so that other chats can be opened. */
        function holdNavigableSend(target: typeof TARGET) {
            const reservation = reserveGeneration()!
            allowNativeGenerationNavigation(reservation)
            const unregister = registerGeneratingConversation(target)
            const release = () => { unregister(); reservation.release() }
            disposers.push(release)
            return release
        }
        /** The native store carries each row that both revisions hold unchanged. */
        function carryUnchangedRows(store: PersistentDataStore) {
            store.rebaseConversationHistory = async ({ baseline, current, characterId, conversationId }) => {
                const [original, now] = await Promise.all([baseline, current].map(async lease =>
                    (await lease.readConversation(characterId, conversationId))!.value.message.map(message => JSON.stringify(message))))
                const spans = original.map((message, originalStart) => ({ originalStart, currentStart: now.indexOf(message), count: 1 }))
                return { kind: 'mapped', originalCount: original.length, currentCount: now.length, spans: spans.filter(({ currentStart }) => currentStart >= 0) }
            }
        }
        /** The editor of a message as the chat screen opens it and saves it. */
        async function openMessageEditor(store: PersistentDataStore, runtime: PersistentDataRuntime, absoluteIndex: number) {
            const context = {
                captureCurrent: () => {
                    const { characterId, conversationId } = runtime.captureSelectedConversationTarget()!
                    return { character: getDatabase().characters.find(({ chaId }) => chaId === characterId)!, conversation: liveConversation(conversationId, characterId) }
                },
                getCurrentSession: () => runtime.getActiveConversationSession(),
            }
            const operations = createSelectedConversationOperations({
                ...context, captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
                acquireCompleteConversation: (reason, selection) => runtime.acquireCompleteConversation(reason, selection),
                getCurrentViewportSource: () => runtime.getActiveConversationViewportSource(),
                captureWindowedMessageMutation: (selection, index, evidence) => runtime.captureWindowedMessageMutation(selection, index, evidence),
                acquirePersistentRevision: revision => store.acquireRevision(revision),
            })
            let source = runtime.getActiveConversationViewportSource()!
            await source.ensureRange({ startIndex: absoluteIndex, limit: 1, reason: 'viewport' })
            // A page can move the rows, or replace their source, while they are read.
            while (!source.snapshot().rowAt(absoluteIndex)) {
                await new Promise(resolve => setTimeout(resolve, 0))
                source = runtime.getActiveConversationViewportSource() ?? source
                await source.ensureRange({ startIndex: absoluteIndex, limit: 1, reason: 'viewport' })
            }
            const shown = source.snapshot()
            const { key: rowKey, message, sourceVersion } = shown.rowAt(absoluteIndex)!
            const intent = operations.captureMessageEditIntent({ absoluteIndex, sourceToken: shown.sourceToken, sourceVersion, rowKey, message })!
            const controller = await intent.windowedEditor?.controller
            const acquire = () => operations.acquireCompleteMessageTargetForIntent(intent, 'edit-message')
            return {
                message, context, acquire,
                /** Whether the editor still follows its row. Another one finds it only by the text that it was opened on. */
                follows: () => !!controller && controller.isOwnerCurrent?.() !== false,
                /** Whether the message could still be edited. `write` stores the text. */
                async save(text: string, beside = (write: () => void) => write()) {
                    const acquired = await acquire()
                    if (acquired) beside(() => expect(saveCapturedChatMessage(acquired.target, context, text)).toEqual({ saved: true, displayData: text }))
                    acquired?.release()
                    runtime.markPersistentDataDirty(1)
                    return acquired !== null
                },
                release: () => intent.windowedEditor?.release(),
            }
        }

        it.each(['cancelled reply', 'missing proof', 'reply after the stop', 'unknown ticket', 'close timeout', 'new message'] as const)(
            'recovers a native generation that settled behind a Stored receive (%s)', async scenario => {
                const { store, runtime, native } = await nativeRuntime()
                const before = runtime.revision
                const previous = getDatabase().classicMaxWidth
                const width = !previous
                const key = '["root","classicMaxWidth"]'
                const closing = scenario === 'close timeout'
                const added = scenario === 'new message'
                const late = scenario === 'reply after the stop' || scenario === 'unknown ticket' || closing || added
                const deliveries: DataRevision[] = []
                const ipc = nativeReceiveIpc({
                    revision: async () => (await store.readRoot()).revision,
                    apply: async (source, request) => {
                        expect(source.mode).toBe('stored')
                        expect(listsTarget(request.generating)).toBe(true)
                        const committed = await store.commit({ expectedRevision: before,
                            rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                        getDatabase().username = 'Typed during receive'
                        if (added) liveConversation().message.push({ role: 'user', data: 'typed during the wait' })
                        else editFirstRow()
                        runtime.markPersistentDataDirty(1)
                        return { ...committed, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
                    },
                    delivered: request => { deliveries.push(request.projection.identity.revision) },
                })
                const receive = installStoredReceive(store, ipc)
                let projectionReads = 0
                let unreadable = true
                store.readNativeReceiveEvidence = async lease => {
                    if (unreadable && lease.revision > before && ++projectionReads % 2 === 0) throw new Error('Lost projection evidence')
                    return nativeReceiveEvidence(lease.revision)
                }

                const releaseSend = registerGeneratingConversation(TARGET)
                runtime.installNativeGenerationGuard(ticket(), TARGET)
                try {
                    const pending = runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'stored-generation', incomingKeys: [key] })
                    await expect(pending).rejects.toThrow('Lost projection evidence')
                    expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
                    expect(getDatabase().classicMaxWidth).toBe(previous)
                    unreadable = false
                    if (closing) {
                        native.publish({ ...routeStatus('running', 'unavailable'), pendingCommit: true })
                        await expect(runtime.closeNativeGenerations(0)).resolves.toEqual({ released: [], fenced: [ticket()] })
                        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
                        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'fenced' }])
                        expect(native.cancels).toEqual(['1:lifecycle'])
                        expect(deliveries).toEqual([before + 1])
                        expect(getDatabase().username).toBe('Typed during receive')
                    }
                    if (late) await commitNativeRow(store)
                    const { revision } = await store.readRoot()
                    const status = late ? { ...routeStatus('completed', 'committed', revision), messageId: NATIVE_ROW.chatId }
                        : routeStatus('cancelled', 'none')
                    native.publish(status)
                    native.proofs.set('1', late ? { ...proofAt(revision), outputMessageId: NATIVE_ROW.chatId } : proofAt(revision, 'cancelled', []))
                    await expect(runtime.settleNativeGeneration(status)).resolves.toBe('fenced')
                    if (scenario === 'unknown ticket') {
                        native.forget('1')
                        native.proofs.delete('1')
                    }
                    if (scenario === 'missing proof') native.proofs.delete('1')
                } finally { releaseSend() }

                const { revision } = await store.readRoot()
                if (scenario === 'missing proof') {
                    await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
                    expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'fenced' }])
                    expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
                    native.proofs.set('1', proofAt(revision, 'cancelled', []))
                }
                // The end of the reply shows what it kept away.
                if (scenario === 'missing proof')
                    await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied', revision })
                await vi.waitFor(() => expect(runtime.pendingWorkingSetRefreshRevision).toBeNull())
                expect(runtime.revision).toBe(revision)
                expect(runtime.getNativeGenerationGuards()).toEqual([])
                expect(deliveries).toEqual([closing ? before + 1 : revision])
                expect(await receive.recover()).toMatchObject([{ state: { phase: 'delivered' }, finished: true }])

                const expected: (string | undefined)[][] = [['m1', added ? 'm1 row' : 'edited m1'], ['m2', 'm2 row']]
                if (late) expected.push(['native-out', 'native reply'])
                if (added) expected.push([undefined, 'typed during the wait'])
                expect(liveRows()).toEqual(expected)
                expect(getDatabase().username).toBe('Typed during receive')
                expect(getDatabase().classicMaxWidth).toBe(width)
                liveConversation().message[1].data = 'Edited after recovery'
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingDataLocally('after-stored-generation')
                expected[1][1] = 'Edited after recovery'
                expect(await storedRows(store)).toEqual(expected)
                expect((await store.readRoot()).value).toMatchObject({ username: 'Typed during receive', classicMaxWidth: width })
            },
        )

        it.each([false, true])('starts with working saves when the end of an interrupted reply is stored while the startup drain is admitted (windowed=%s)', async windowed => {
            const { store } = await nativeRuntime()
            const width = !(await store.readRoot()).value.classicMaxWidth
            const ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const committed = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                        rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                    return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                },
            })
            let endReply: (() => Promise<void>) | undefined
            installStoredReceive(store, async (command, args) => {
                const reply = await ipc(command, args)
                if (command === 'pds_native_receive_prepare') {
                    const end = endReply
                    endReply = undefined
                    await end?.()
                }
                return reply
            })
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
            const { runtime, saveFailures, backgroundErrors } = await nativeRuntime({
                store, windowed, active: [routeStatus('running', 'none')], settle: false,
                prepare(native) {
                    endReply = async () => {
                        const revision = await commitNativeRow(store)
                        native.proofs.set('1', { ...proofAt(revision, 'interrupted'), outputMessageId: NATIVE_ROW.chatId })
                        native.publish(routeStatus('interrupted', 'committed', revision))
                    }
                },
            })
            expect(endReply).toBeUndefined()
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            await vi.waitFor(() => expect(getDatabase().classicMaxWidth).toBe(width))
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            getDatabase().username = 'Typed after the start'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-interrupted-reply')
            expect((await store.readRoot()).value).toMatchObject({ username: 'Typed after the start', classicMaxWidth: width })
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each([false, true])('shows at the start a receive that an earlier process sealed before it stored a reply (windowed=%s)', async windowed => {
            const { store } = await nativeRuntime()
            const width = !(await store.readRoot()).value.classicMaxWidth
            const delivered: DataRevision[] = []
            let applied = 0
            const ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const { revision } = await store.readRoot()
                    const result = { revision, affectedKeys: [] as string[], heldKeys: [], deferredKeys: [] }
                    if (applied++) return result
                    const committed = await store.commit({ expectedRevision: revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                    return { ...result, ...committed, affectedKeys: ['["root","classicMaxWidth"]'] }
                },
                delivered: ({ projection }) => { delivered.push(projection.identity.revision) },
            })
            const source = { mode: 'drain' as const, bindingAuthority: '1' }
            const candidate = await ipc('pds_native_receive_prepare', { request: source }) as NativeReceiveCapability
            await ipc('pds_native_receive_begin', { request: { source, candidate } })
            await ipc('pds_native_receive_advance', { request: { capability: candidate, expectedProgressToken: '4'.repeat(64), generating: [] } })
            const revision = await commitNativeRow(store)
            installStoredReceive(store, ipc)
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)

            const { runtime, saveFailures, backgroundErrors } = await nativeRuntime({ store, windowed })
            expect(delivered).toEqual([revision, revision])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(getDatabase().classicMaxWidth).toBe(width)
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            getDatabase().username = 'Typed after the start'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-sealed-receive')
            expect((await store.readRoot()).value).toMatchObject({ username: 'Typed after the start', classicMaxWidth: width })
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each([false, true].flatMap(windowed => (['sealed', 'leased'] as const).flatMap(when =>
            (['part', 'end', 'variables', 'tools', 'other chat'] as const).map(kind => ({ windowed, when, kind })))))(
            'shows what a running send stores beside a received page ($kind once it is $when, windowed=$windowed)', async ({ windowed, when, kind }) => {
                const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
                const before = runtime.revision
                const width = !getDatabase().classicMaxWidth
                const owner = kind === 'other chat' ? { characterId: TARGET.characterId, conversationId: 'b-chat-2' } : TARGET
                const output = kind === 'variables' || kind === 'tools' ? null : NATIVE_ROW
                const key = output ? JSON.stringify(['messages', owner.characterId, owner.conversationId]) : kind === 'tools' ? TOOLS_KEY : VARIABLES_KEY
                const releaseSend = registerGeneratingConversation(owner)
                runtime.installNativeGenerationGuard(ticket(), owner)
                // A reply that was still awaited takes its place below the rows added meanwhile, as in the open chat.
                const awaited = kind === 'end'
                const running: NativeGenerationRouteStatus = { ...routeStatus('running', 'none'), ...owner, ...(awaited && { dispatch: 'issued', messageId: NATIVE_ROW.chatId }) }
                native.publish(running)
                runtime.followNativeGenerationStream(running)
                const edit = windowed ? await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1')) : null
                const rows = watchDisplayRows(['mood'])
                disposers.push(() => rows.dispose())
                let revision: DataRevision | undefined
                const storeInCore = async () => {
                    if (revision !== undefined) return
                    revision = -1
                    const start = (await store.readConversationMetadata(owner.characterId, owner.conversationId))!.value.totalMessages
                    revision = (await store.commit({ expectedRevision: (await store.readRoot()).revision, ...(output
                        ? { conversations: [{ type: 'replace-range', ...owner, start, deleteCount: 0, messages: [structuredClone(output)] }] }
                        : { unitMutations: [{ type: 'set', key, value: kind === 'tools' ? { finished: toolRecord('finished', '1d20') } : { $mood: 'calm' } }] }) })).revision
                    native.proofs.set('1', { ...proofAt(revision, kind === 'end' ? 'completed' : 'issued', [key]), ...(output && { outputMessageId: output.chatId }) })
                }
                const ipc = nativeReceiveIpc({
                    revision: async () => (await store.readRoot()).revision,
                    apply: async () => {
                        const committed = await store.commit({ expectedRevision: before, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                        if (edit) {
                            expect(edit.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
                            edit.release()
                        } else {
                            editFirstRow()
                            liveConversation().message.push(row('typed', 'typed during the send'))
                            runtime.markPersistentDataDirty(1)
                        }
                        return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                    },
                })
                installStoredReceive(store, async (command, args) => {
                    const reply = await ipc(command, args)
                    if (when === 'sealed' && command === 'pds_native_receive_read_page') await storeInCore()
                    return reply
                })
                store.readNativeReceiveEvidence = async lease => {
                    if (when === 'leased' && lease.revision > before) await storeInCore()
                    return nativeReceiveEvidence(lease.revision)
                }
                await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'beside-a-send', incomingKeys: ['["root","classicMaxWidth"]'] })
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect(getDatabase().classicMaxWidth).toBe(width)
                // The next save starts from what the page shows, so a later commit is not written over.
                expect(runtime.revision).toBe(when === 'sealed' ? revision : before + 1)
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...owner, state: 'holding' }])

                getDatabase().username = 'Typed after the page'
                runtime.markPersistentDataDirty(1)
                const saved = runtime.flushPendingDataLocally('after-page')
                if (kind !== 'end') await saved
                native.proofs.set('1', { ...native.proofs.get('1')!, at: 'completed' })
                const status = { ...routeStatus('completed', 'committed', revision!), ...owner }
                native.publish(status)
                await expect(runtime.settleNativeGeneration(status)).resolves.toBe('released')
                releaseSend()
                await saved
                await runtime.flushPendingDataLocally('after-send')

                const added = [...(output && owner === TARGET ? [['native-out', 'native reply']] : []), ...(windowed ? [] : [['typed', 'typed during the send']])]
                const expected = [['m1', 'edited m1'], ['m2', 'm2 row'], ...(awaited ? added.reverse() : added)]
                expect(windowed ? await selectedRows(runtime) : liveRows()).toEqual(expected)
                expect(await storedRows(store)).toEqual(expected)
                const stored = (await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))!.value.conversation
                if (kind === 'tools') expect(stored.toolCalls).toEqual({ finished: toolRecord('finished', '1d20') })
                if (kind === 'variables') expect(stored.scriptstate).toEqual({ $mood: 'calm' })
                const { toolCalls, scriptstate } = liveConversation()
                expect({ toolCalls: toolCalls ?? {}, scriptstate: scriptstate ?? {} }).toEqual({ toolCalls: stored.toolCalls ?? {}, scriptstate: stored.scriptstate ?? {} })
                if (kind === 'variables') await vi.waitFor(() => expect(rows.rendered()).toEqual([true]))
                if (kind === 'other chat') expect(await storedRows(store, 'b-chat-2')).toEqual([['n1', 'n1 row'], ['native-out', 'native reply']])
                expect((await store.readRoot()).value).toMatchObject({ username: 'Typed after the page', classicMaxWidth: width })
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect(native.cancels).toEqual([])
                expect([...saveFailures, ...backgroundErrors]).toEqual([])
            },
        )

        it.each([false, true])('shows a page beside a send whose scripts store something before every try (windowed=%s)', async windowed => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const description = JSON.stringify(['character', TARGET.characterId, 'desc'])
            const releaseSend = registerGeneratingConversation(TARGET)
            disposers.push(releaseSend)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            native.publish({ ...routeStatus('running', 'none'), ...TARGET })
            const rows = watchDisplayRows(['mood'])
            disposers.push(() => rows.dispose())
            let begins = 0, commits = 0
            const acquire = store.acquireRevision.bind(store)
            store.acquireRevision = async revision => {
                if (!begins && revision === runtime.revision) {
                    const committed = await store.commit({ expectedRevision: (await store.readRoot()).revision, unitMutations: [
                        { type: 'set', key: description, value: `by script ${++commits}` }, { type: 'set', key: VARIABLES_KEY, value: { $mood: String(commits) } }] })
                    native.proofs.set('1', proofAt(committed.revision, 'issued', [description, VARIABLES_KEY]))
                }
                return acquire(revision)
            }
            const ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const committed = await store.commit({ expectedRevision: (await store.readRoot()).revision, unitMutations: [{ type: 'set', key: description, value: 'received' }] })
                    return { ...committed, affectedKeys: [description], heldKeys: [], deferredKeys: [] }
                },
            })
            installStoredReceive(store, async (command, args) => {
                if (command === 'pds_native_receive_begin') begins++
                return ipc(command, args)
            })
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)

            await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'beside-scripts', incomingKeys: [description] })
            expect(begins).toBe(1)
            const shown = getDatabase().characters.find(({ chaId }) => chaId === TARGET.characterId)!
            expect([shown.desc, liveConversation().scriptstate]).toEqual(['received', { $mood: String(commits) }])
            await vi.waitFor(() => expect(rows.rendered()).toEqual([true]))
            getDatabase().username = 'Typed after the page'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-page')
            expect((await store.readCharacter(TARGET.characterId))!.value.desc).toBe('received')
            expect((await store.readRoot()).value.username).toBe('Typed after the page')
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(native.cancels).toEqual([])
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each([true, false])('keeps the chat that stayed open over a replacement when a page follows (windowed=%s)', async windowed => {
            const { store, runtime, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const library = await store.materializeDatabase()
            await expect(runtime.activateConversation('b-chat-2')).resolves.toBe(true)
            const held = await runtime.acquireDestructiveReplacementFence(await runtime.capturePersistentMutationToken('replacement'))
            await held.refreshCommittedWorkingSet((await store.replaceFromDatabase(library)).revision, { forceScalableProjection: false })
            held.release()
            const description = JSON.stringify(['character', TARGET.characterId, 'desc'])
            const receive = async (value: string) => store.commit({ expectedRevision: (await store.readRoot()).revision, unitMutations: [{ type: 'set', key: description, value }] })
            await receive('stored before the page')
            installStoredReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => ({ ...await receive('received'), affectedKeys: [description], heldKeys: [], deferredKeys: [] }),
            }))
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)

            await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'after-a-replacement', incomingKeys: [description] })
            const shown = getDatabase().characters.find(({ chaId }) => chaId === TARGET.characterId)!
            expect([shown.desc, shown.chats[shown.chatPage].id]).toEqual(['received', 'b-chat-2'])
            expect(runtime.captureSelectedConversationTarget()).toMatchObject({ conversationId: 'b-chat-2' })
            expect(await selectedRows(runtime)).toEqual([['n1', 'n1 row']])
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each(Array.from({ length: 32 }, (_, seed) => seed))('answers every send and keeps the page equal to the store over a random order of sends, stops, pages, edits, open editors, opened chats and a replacement (seed %s)', async seed => {
            let state = seed
            const random = () => {
                state = state + 0x6D2B79F5 | 0
                let value = Math.imul(state ^ state >>> 15, state | 1)
                value ^= value + Math.imul(value ^ value >>> 7, value | 61)
                return ((value ^ value >>> 14) >>> 0) / 2 ** 32
            }
            const windowed = random() < 0.5
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
            const chats = [TARGET, { characterId: TARGET.characterId, conversationId: 'b-chat-2' }, { characterId: 'char-a', conversationId: 'a-chat' }]
            const chatOf = (first: number) => chats[random() < first ? 0 : random() < 0.5 ? 1 : 2]
            const started: Promise<unknown>[] = []
            /** What the core or the person does next. Each step runs between two calls of the page. */
            const steps: (() => void | Promise<void>)[] = []
            let receiving = false, committing = false, stepping = false, paused = false, editing = false, replacing = false
            let sends = 0, pages = 0, edits = 0, running = 0, width: boolean | undefined, edited: string | null | undefined
            /** The rows of all chats that no later step may lose. */
            const firstRows = ['m1', 'm2', 'n1', 'a1'], kept = new Set(firstRows)
            /** What the person typed over the first row of a chat. */
            const editedRows = new Map<string, string>()
            /** The note and a variable of a chat, as the person or a page set both last. */
            const fields = new Map<string, string>()
            /** The open editor of the first row of a chat. */
            let editor: Awaited<ReturnType<typeof openMessageEditor>> & { target: typeof TARGET } | null = null
            const library = await store.materializeDatabase()
            // The user name is the name of the selected persona.
            const replacement = { ...library, username: 'Replaced', personas: library.personas.map(persona => ({ ...persona, name: 'Replaced' })) }
            const pause = () => new Promise(resolve => setTimeout(resolve, 0))
            const point = async (chance = 0.5) => {
                if (stepping) return
                stepping = true
                try {
                    while (steps.length && !receiving && random() < chance) await steps.shift()!()
                } finally { stepping = false }
                paused ||= runtime.pendingWorkingSetRefreshRevision !== null
            }
            const commit = async (input: () => Promise<Omit<WorkingSetCommit, 'expectedRevision'>>) => {
                for (;;) {
                    const { revision: expectedRevision } = await store.readRoot()
                    try { return (await store.commit({ ...await input(), expectedRevision })).revision }
                    catch (error) { if (!(error instanceof RevisionConflictError)) throw error }
                }
            }
            const messages = async (target: typeof TARGET, change: (rows: Message[]) => Message[]) => {
                const { value } = (await store.readConversation(target.characterId, target.conversationId))!
                return { conversations: [{ type: 'replace-range' as const, ...target, start: 0, deleteCount: value.message.length, messages: change(structuredClone(value.message)) }] }
            }
            const send = async () => {
                const sequence = String(++sends), target = chatOf(0.5), id = `reply-${sequence}`
                const release = holdNavigableSend(target)
                running++
                await runtime.withPausedPersistentWrites('native-accept', async () => {
                    runtime.installNativeGenerationGuard(ticket(sequence), target)
                    native.publish({ ...routeStatus('running', 'none', null, sequence), ...target })
                })
                const storeReply = async (text: string, at: 'issued' | 'completed' | 'cancelled') => {
                    // The core lets an open receive end before it stores anything of a send.
                    while (receiving) await pause()
                    committing = true
                    const revision = await commit(() => messages(target, rows => [...rows.filter(({ chatId }) => chatId !== id), row(id, text)]))
                        .finally(() => { committing = false })
                    kept.add(id)
                    native.proofs.set(sequence, { ...proofAt(revision, at, [JSON.stringify(['messages', target.characterId, target.conversationId])]), ticket: ticket(sequence), outputMessageId: id })
                    return revision
                }
                await new Promise<void>((resolve, reject) => {
                    const parts = Math.floor(random() * 3), stopped = random() < 0.25
                    for (let part = 1; part <= parts; part++) steps.push(async () => { await storeReply(`part ${part}`, 'issued') })
                    steps.push(async () => {
                        const at = stopped ? 'cancelled' : 'completed'
                        const status = { ...routeStatus(at, 'committed', await storeReply(`${at} ${id}`, at), sequence), ...target }
                        native.publish(status)
                        runtime.settleNativeGeneration(status).then(settled => {
                            expect(settled).toBe('released')
                            release()
                            running--
                        }).then(resolve, reject)
                    })
                })
            }
            const edit = async () => {
                while (replacing) await pause()
                editing = true
                const text = edited = `edit ${++edits}`
                getDatabase().username = text
                // Over the first row, over the fields of the chat, or over both.
                const over = random()
                if (over > 0.3) {
                    const { characterId, conversationId } = runtime.captureSelectedConversationTarget()!
                    const live = liveConversation(conversationId, characterId)
                    live.note = text
                    live.scriptstate = { ...live.scriptstate, $count: text }
                    fields.set(conversationId, text)
                }
                runtime.markPersistentDataDirty(1)
                while (over < 0.65) {
                    const target = runtime.captureSelectedConversationTarget()!
                    if (runtime.getSelectedConversationMode() === 'complete') {
                        const live = liveConversation(target.conversationId, target.characterId)
                        editedRows.set(live.message[0].chatId!, text)
                        live.message[0] = { ...live.message[0], data: text }
                        runtime.markPersistentDataDirty(1)
                        break
                    }
                    const source = runtime.getActiveConversationViewportSource()
                    await source?.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
                    const message = source?.snapshot().rowAt(0)?.message
                    const controller = message && await runtime.captureWindowedMessageMutation(target, 0, message)
                    // The editor of a row that moves meanwhile opens again.
                    if (!controller) {
                        await pause()
                        continue
                    }
                    expect(controller.applyRange(0, 1, [{ ...message, data: text }], 'edit')).toBe(true)
                    editedRows.set(message.chatId!, text)
                    controller.release()
                    break
                }
                editing = false
            }
            const saveEditor = async () => {
                const { target, message, follows, save, release } = editor!
                editor = null
                const shownFields = () => {
                    const { note, scriptstate } = liveConversation(target.conversationId, target.characterId)
                    return [note, scriptstate?.$count]
                }
                const text = `editor ${++edits}`
                // The person presses the button again while the row moves.
                let saved = false
                for (let press = 0; !saved && press < 20; press++) {
                    saved = await save(text, write => {
                        const shown = shownFields()
                        write()
                        // The message is all that the editor changes.
                        expect(shownFields()).toEqual(shown)
                    })
                    if (!saved) await pause()
                }
                if (saved) editedRows.set(message.chatId!, text)
                else if (follows() || (editedRows.get(message.chatId!) ?? message.data) === message.data) throw new Error('An open editor was refused')
                release()
            }
            const useEditor = async () => {
                while (replacing) await pause()
                editing = true
                if (editor) await saveEditor()
                else {
                    const { characterId, conversationId } = runtime.captureSelectedConversationTarget()!
                    editor = { ...await openMessageEditor(store, runtime, 0), target: { characterId, conversationId } }
                }
                editing = false
            }
            const open = async () => {
                while (replacing) await pause()
                editing = true
                const { characterId, conversationId } = chatOf(0.3)
                if (editor && editor.target.conversationId !== conversationId) {
                    // The editor closes with its chat.
                    editor.release()
                    editor = null
                }
                if (runtime.captureSelectedConversationTarget()?.characterId === characterId) await runtime.activateConversation(conversationId)
                else await runtime.activateCharacter(characterId)
                // The app sees which chat is open now and saves it.
                runtime.markPersistentDataDirty(1)
                editing = false
            }
            /** Rows of other devices. The core keeps those of a chat with a running send back. */
            const waiting: { target: typeof TARGET; message: Message }[] = []
            const newIpc = () => nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async (source, request) => {
                    if (source.mode === 'stored') {
                        const page = ++pages, message = row(`remote-${page}`, `remote ${page}`)
                        // Some pages bring only fields.
                        if (random() < 0.5) waiting.push({ target: chatOf(0.5), message })
                    }
                    const isRunning = ({ conversationId }: typeof TARGET) => [...request.generating, ...runtime.getNativeGenerationGuards()]
                        .some(entry => entry.conversationId === conversationId)
                    const ready = waiting.filter(({ target }) => !isRunning(target))
                    const affectedKeys: string[] = []
                    let { revision } = await store.readRoot()
                    for (const { target, message } of ready) {
                        waiting.splice(waiting.findIndex(entry => entry.message === message), 1)
                        kept.add(message.chatId!)
                        revision = await commit(() => messages(target, rows => [...rows, message].map(value => value.chatId === 'm2' ? { ...value, data: `m2 of ${message.data}` } : value)))
                        affectedKeys.push(JSON.stringify(['messages', target.characterId, target.conversationId]))
                    }
                    if (source.mode === 'stored') {
                        const value = width = pages % 2 === 1
                        revision = await commit(async () => ({ rootMutations: [{ type: 'set', key: 'classicMaxWidth', value }] }))
                        affectedKeys.push('["root","classicMaxWidth"]')
                        const target = chatOf(0.7), { characterId, conversationId } = target, before = fields.get(conversationId)
                        if (random() < 0.7 && !isRunning(target)) {
                            const received = `remote ${pages}`
                            const keys = ['note', 'scriptstate'].map(field => JSON.stringify(['conversation', characterId, conversationId, field]))
                            let unsaved = false
                            revision = await commit(async () => {
                                const { note, scriptstate } = (await store.readConversation(characterId, conversationId))!.value
                                // A change made here that is not stored yet is stored after the page.
                                unsaved = before !== undefined && note !== before
                                return { unitMutations: [received, { ...scriptstate, $count: received }].map((value, index) => ({ type: 'set', key: keys[index], value })) }
                            })
                            if (!unsaved && fields.get(conversationId) === before) fields.set(conversationId, received)
                            affectedKeys.push(...keys)
                        }
                    }
                    return { revision, affectedKeys: [...new Set(affectedKeys)], heldKeys: [], deferredKeys: waiting.map(({ target }) => JSON.stringify(['messages', target.characterId, target.conversationId])) }
                },
            })
            let ipc = newIpc()
            installStoredReceive(store, async (command, args) => {
                await point()
                if (command === 'pds_native_receive_begin') {
                    receiving = true
                    while (committing) await pause()
                }
                try { return await ipc(command, args) }
                finally {
                    if (command === 'pds_native_receive_advance') receiving = false
                    await point()
                }
            })
            for (const name of ['acquireRevision', 'acquireCurrentRevision'] as const) {
                const acquire = store[name].bind(store) as (revision?: DataRevision) => ReturnType<PersistentDataStore['acquireRevision']>
                Object.assign(store, { [name]: async (revision?: DataRevision) => {
                    const lease = await acquire(revision)
                    await point(0.3)
                    return lease
                } })
            }
            store.readNativeReceiveEvidence = async lease => {
                await point()
                return nativeReceiveEvidence(lease.revision)
            }
            carryUnchangedRows(store)
            const page = async () => {
                const replaced = ipc
                try {
                    await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), incomingKeys: [] })
                    ipc.ack()
                } catch (error) {
                    // The next sync takes a page again that made way for a replacement.
                    if (!replacing && replaced === ipc) throw error
                }
            }
            const replace = async () => {
                // Nothing can be typed over the progress of a replacement.
                while (editing) await pause()
                const token = await runtime.capturePersistentMutationToken('replacement')
                const held = await runtime.acquireDestructiveReplacementFence(token).catch(error => {
                    // The person asks again after a change that came first.
                    if (error instanceof RevisionConflictError) return null
                    throw error
                })
                if (!held) return replace()
                const { revision } = await store.replaceFromDatabase(replacement)
                kept.clear()
                editedRows.clear()
                fields.clear()
                editor?.release()
                editor = null
                for (const id of firstRows) kept.add(id)
                waiting.length = 0
                width = undefined
                edited = null
                ipc = newIpc()
                await held.refreshCommittedWorkingSet(revision, { forceScalableProjection: false })
                held.release()
                replacing = false
                running--
            }
            let lastPage = Promise.resolve(), lastEdit = Promise.resolve()
            for (let action = 0; action < 20; action++) {
                const kind = random()
                if (kind < 0.35) lastPage = lastPage.then(page)
                else if (kind < 0.55 && running === 0) started.push(send())
                else if (kind > 0.92 && running === 0 && !replacing) {
                    replacing = true
                    running++
                    started.push(replace())
                } else if (kind < 0.6) steps.push(() => { started.push(lastEdit = lastEdit.then(open)) })
                else if (kind < 0.74) steps.push(() => { started.push(lastEdit = lastEdit.then(edit)) })
                else if (kind < 0.9) steps.push(() => { started.push(lastEdit = lastEdit.then(useEditor)) })
                else if (!replacing) started.push(runtime.flushPendingDataLocally('random-order'))
                await point()
            }
            started.push(lastPage)
            for (let awaited = 0; steps.length || awaited < started.length;) {
                let done = steps.length > 0
                const all = done ? undefined : Promise.all(started.slice(awaited, awaited = started.length)).finally(() => { done = true })
                all?.catch(() => {})
                do {
                    await point(1)
                    await pause()
                } while (!done)
                await all
            }
            // An editor stays open over one more page and one more change.
            if (!editor) await useEditor()
            await page()
            await edit()
            await saveEditor()
            await runtime.acknowledgeGenerationCompletion()
            await runtime.flushPendingDataLocally('after-random-order')

            expect(paused || runtime.pendingWorkingSetRefreshRevision !== null).toBe(false)
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(waiting).toEqual([])
            const stored = await Promise.all(chats.map(({ characterId, conversationId }) => storedRows(store, conversationId, characterId)))
            const selected = runtime.captureSelectedConversationTarget()!.conversationId
            expect(await selectedRows(runtime)).toEqual(stored[chats.findIndex(({ conversationId }) => conversationId === selected)])
            expect(stored.flat().map(([id]) => id).sort()).toEqual([...kept].sort())
            for (const [id, text] of stored.flat()) if (id!.startsWith('reply-')) expect(text).toMatch(new RegExp(`^(completed|cancelled) ${id}$`))
            const root = (await store.readRoot()).value
            if (edited === null) expect(root.username).toBe('Replaced')
            if (edited) expect(root.username).toBe(edited)
            for (const [id, text] of stored.flat()) if (editedRows.has(id!)) expect(text).toBe(editedRows.get(id!))
            for (const { characterId, conversationId } of chats) {
                const { note, scriptstate } = (await store.readConversation(characterId, conversationId))!.value, value = fields.get(conversationId)
                expect([note, scriptstate?.$count]).toEqual([value ?? '', value])
                if (conversationId === selected) {
                    const live = liveConversation(conversationId, characterId)
                    expect([live.note, live.scriptstate?.$count]).toEqual([value ?? '', value])
                }
            }
            if (width !== undefined) expect([root.classicMaxWidth, getDatabase().classicMaxWidth]).toEqual([width, width])
            expect(getDatabase().username).toBe(root.username)
            expect(native.cancels).toEqual([])
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each((['chat', 'character'] as const).flatMap(opens => (['stored', 'read'] as const).flatMap(when =>
            (['opened chat', 'other chat'] as const).map(received => ({ opens, when, received })))))(
            'keeps an edit and shows a page in a $opens that is opened while a page is taken over (page for the $received, opened once it is $when)', async ({ opens, when, received }) => {
                const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
                const opened = opens === 'chat' ? { characterId: 'char-b', conversationId: 'b-chat-2' } : { characterId: 'char-a', conversationId: 'a-chat' }
                const target = received === 'opened chat' ? opened : TARGET
                const before = runtime.revision
                const releaseSend = holdNavigableSend(opened)
                runtime.installNativeGenerationGuard(ticket(), opened)
                native.publish({ ...routeStatus('running', 'none'), ...opened })
                native.proofs.set('1', proofAt(before, 'issued', []))
                const read = store.readConversation.bind(store)
                const reading = deferred<void>(), answer = deferred<void>()
                store.readConversation = async (characterId, conversationId) => {
                    const value = await read(characterId, conversationId)
                    if (value?.revision === before && conversationId === opened.conversationId) {
                        reading.resolve()
                        await answer.promise
                    }
                    return value
                }
                const live = () => liveConversation(opened.conversationId, opened.characterId)
                const opening = opens === 'chat' ? runtime.activateConversation(opened.conversationId) : runtime.activateCharacter(opened.characterId)
                await reading.promise
                const finishOpening = async () => {
                    answer.resolve()
                    expect(await opening).toBe(true)
                    live().message[0] = { ...live().message[0], data: 'edited while the page is taken over' }
                    runtime.markPersistentDataDirty(1)
                }
                const key = JSON.stringify(['messages', target.characterId, target.conversationId])
                installStoredReceive(store, nativeReceiveIpc({
                    revision: async () => (await store.readRoot()).revision,
                    apply: async () => {
                        const start = (await store.readConversationMetadata(target.characterId, target.conversationId))!.value.totalMessages
                        const { revision } = await store.commit({ expectedRevision: before,
                            conversations: [{ type: 'replace-range', ...target, start, deleteCount: 0, messages: [row('received')] }] })
                        if (when === 'stored') await finishOpening()
                        return { revision, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
                    },
                }))
                let checks = 0
                store.readNativeReceiveEvidence = async lease => {
                    // The second check comes after everything of the page was read.
                    if (when === 'read' && lease.revision > before && ++checks === 2) await finishOpening()
                    return nativeReceiveEvidence(lease.revision)
                }
                await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'beside-an-opening', incomingKeys: [key] })
                const expected = [[opens === 'chat' ? 'n1' : 'a1', 'edited while the page is taken over'], ...(received === 'opened chat' ? [['received', 'received row']] : [])]
                expect(rows(live().message)).toEqual(expected)
                await runtime.flushPendingDataLocally('while the reply runs')

                const revision = (await store.readRoot()).revision
                const status = { ...routeStatus('cancelled', 'none', revision), ...opened }
                native.proofs.set('1', proofAt(revision, 'cancelled', []))
                native.publish(status)
                await expect(runtime.settleNativeGeneration(status)).resolves.toBe('released')
                releaseSend()
                await runtime.flushPendingDataLocally('after the reply')
                expect(rows((await read(opened.characterId, opened.conversationId))!.value.message)).toEqual(expected)
                expect(await selectedRows(runtime)).toEqual(expected)
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect([...saveFailures, ...backgroundErrors]).toEqual([])
            },
        )

        it.each((['its row is edited', 'its row is removed', 'a row is added above', 'another row is edited'] as const).flatMap(change => [false, true].map(beside => ({ change, beside }))))(
            'saves an open message editor after pages in which $change (an unsaved edit of another row beside each: $beside)', async ({ change, beside }) => {
                const { store, runtime, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
                expect(await selectedRows(runtime)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
                const editor = await openMessageEditor(store, runtime, 1)
                let page = 0, editBeside = () => {}
                const newIpc = () => nativeReceiveIpc({
                    revision: async () => (await store.readRoot()).revision,
                    apply: async () => {
                        const expectedRevision = (await store.readRoot()).revision
                        const [start, deleteCount, messages] = ({
                            'its row is edited': [1, 1, [row('m2', `received ${page}`)]], 'its row is removed': [1, 1, []],
                            'a row is added above': [0, 0, [row(`received ${page}`)]], 'another row is edited': [0, 1, [row('m1', `received ${page}`)]],
                        } satisfies Record<typeof change, [number, number, Message[]]>)[change]
                        const { revision } = await store.commit({ expectedRevision, conversations: [{ type: 'replace-range', ...TARGET, start, deleteCount, messages }] })
                        editBeside()
                        return { revision, affectedKeys: [MESSAGES_KEY], heldKeys: [], deferredKeys: [] }
                    },
                })
                store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
                carryUnchangedRows(store)
                for (page = 1; page <= (change === 'its row is removed' ? 1 : 2); page++) {
                    if (beside) {
                        const now = await selectedRows(runtime), at = now.findIndex(([id]) => id === 'm1'), before = row('m1', now[at][1])
                        const other = (await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, at, before))!
                        editBeside = () => {
                            expect(other.applyRange(0, 1, [row('m1', `edited m1 ${page}`)], 'edit')).toBe(true)
                            other.release()
                            runtime.markPersistentDataDirty(1)
                        }
                    }
                    installStoredReceive(store, newIpc())
                    await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: `beside-an-editor-${page}`, incomingKeys: [MESSAGES_KEY] })
                }
                for (const text of ['typed', 'typed again']) {
                    // A message that is gone cannot be edited any more.
                    expect(await editor.save(text)).toBe(change !== 'its row is removed')
                    await runtime.flushPendingDataLocally('after the editor')
                }
                editor.release()
                const expected = [
                    ...(change === 'a row is added above' ? [['received 2', 'received 2 row'], ['received 1', 'received 1 row']] : []),
                    ['m1', beside ? `edited m1 ${change === 'its row is removed' ? 1 : 2}` : change === 'another row is edited' ? 'received 2' : 'm1 row'],
                    ...(change === 'its row is removed' ? [] : [['m2', 'typed again']]),
                ]
                expect(await storedRows(store)).toEqual(expected)
                expect(await selectedRows(runtime)).toEqual(expected)
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect([...saveFailures, ...backgroundErrors]).toEqual([])
            },
        )

        it.each((['an editor', 'a window', 'a generation window'] as const).flatMap(opened => (['a page', 'two pages', 'a page that brings only a setting'] as const).flatMap(received => [false, true].map(changed => ({ opened, received, changed })))))(
            'keeps the last note and variables when $opened opened before $received is saved (changed here after the first page: $changed)', async ({ opened, received, changed }) => {
                const { store, runtime, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
                const setFields = (value: string) => {
                    const live = liveConversation()
                    live.note = value
                    live.scriptstate = { ...live.scriptstate, $count: value }
                    runtime.markPersistentDataDirty(1)
                }
                const fields = ({ note, scriptstate }: Chat) => ({ note, scriptstate: { ...scriptstate } })
                setFields('first')
                await runtime.flushPendingDataLocally('before the pages')
                await selectedRows(runtime)
                const openWindow = () => {
                    const chat = { ...cloneConversationMetadata(liveConversation()), message: [row('m1'), row('m2')] } as Chat
                    const captureWindowed = (window: Chat, start: number) =>
                        runtime.captureWindowedConversationMutationController(runtime.captureSelectedConversationTarget()!, window, start)
                    const initial = captureWindowed(chat, 0)!
                    const controller = opened === 'a window' ? initial : createHistoryWindowController({
                        captureWindowed, captureSession: () => null, getCurrentSession: () => null, readLiveMetadata: () => conversationFieldsOf(liveConversation()),
                    }, chat, 0, initial)
                    // Its owner writes this with the row.
                    chat.scriptstate!.$own = 'window'
                    return {
                        save: async (text: string) => await controller.refreshWindow!() && controller.applyRange(1, 1, [{ ...chat.message[1], data: text }], 'edit'),
                        release: () => controller.release(),
                    }
                }
                const open = opened === 'an editor' ? await openMessageEditor(store, runtime, 1) : openWindow()
                const keys = ['note', 'scriptstate'].map(field => JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, field]))
                store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
                carryUnchangedRows(store)
                const settingOnly = received === 'a page that brings only a setting', pages = received === 'two pages' ? 2 : 1
                let last = 'changed before the page'
                if (settingOnly) setFields(last)
                for (let page = 1; page <= pages; page++) {
                    await runtime.flushPendingDataLocally('before a page')
                    if (!settingOnly) last = `received ${page}`
                    installStoredReceive(store, nativeReceiveIpc({
                        revision: async () => (await store.readRoot()).revision,
                        apply: async () => {
                            const stored = (await store.readConversation(TARGET.characterId, TARGET.conversationId))!
                            if (settingOnly) {
                                const { revision } = await store.commit({ expectedRevision: stored.revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: true }] })
                                return { revision, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                            }
                            const { revision } = await store.commit({
                                expectedRevision: stored.revision,
                                unitMutations: [last, { ...stored.value.scriptstate, $count: last }].map((value, index) => ({ type: 'set', key: keys[index], value })),
                                // The second page moves the rows too.
                                conversations: page === 2 ? [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 0, messages: [row('received')] }] : [],
                            })
                            return { revision, affectedKeys: page === 2 ? [...keys, MESSAGES_KEY] : keys, heldKeys: [], deferredKeys: [] }
                        },
                    }))
                    await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: `fields-${page}`, incomingKeys: [] })
                    expect(fields(liveConversation())).toMatchObject({ note: last, scriptstate: { $count: last } })
                    if (changed && page === 1) setFields(last = 'changed here')
                }
                expect(await open.save('typed')).toBe(true)
                await runtime.flushPendingDataLocally('after the save')
                open.release()
                const expected = { note: last, scriptstate: { $count: last, ...(opened !== 'an editor' && { $own: 'window' }) } }
                expect(fields((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value)).toEqual(expected)
                expect(fields(liveConversation())).toEqual(expected)
                expect(await storedRows(store)).toEqual([...(pages === 2 ? [['received', 'received row']] : []), ['m1', 'm1 row'], ['m2', 'typed']])
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect([...saveFailures, ...backgroundErrors]).toEqual([])
            },
        )

        it('keeps a bookmark that a page brings while the name of another one is asked', async () => {
            const { store, runtime, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: true })
            await selectedRows(runtime)
            const received = { bookmarks: ['m1'], bookmarkNames: { m1: 'There' } }
            const keys = Object.keys(received).map(field => JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, field]))
            installStoredReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const { revision } = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                        unitMutations: Object.values(received).map((value, index) => ({ type: 'set', key: keys[index], value })) })
                    return { revision, affectedKeys: keys, heldKeys: [], deferredKeys: [] }
                },
            }))
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
            const button = await openMessageEditor(store, runtime, 1)
            const acquired = (await button.acquire())!
            expect(await toggleCapturedBookmark(acquired.target, button.context, {
                async requestName() {
                    await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'beside-a-name', incomingKeys: keys })
                    return 'Here'
                },
                createMessageId: () => 'unused', defaultName: () => 'unused',
            })).toBe(true)
            acquired.release()
            button.release()
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after the bookmark')
            const expected = { bookmarks: ['m1', 'm2'], bookmarkNames: { m1: 'There', m2: 'Here' } }
            expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value).toMatchObject(expected)
            expect(liveConversation()).toMatchObject(expected)
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each(['another device', 'the running reply'] as const)('keeps an edit of a message that %s removed only when the reply did not replace it', async by => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
            const replaced = by === 'the running reply'
            const releaseSend = replaced ? registerGeneratingConversation(TARGET) : null
            if (replaced) {
                runtime.installNativeGenerationGuard(ticket(), TARGET)
                native.publish(routeStatus('running', 'none'))
            }
            let revision = 0
            installStoredReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const { value } = (await store.readConversation(TARGET.characterId, TARGET.conversationId))!
                    revision = (await store.commit({ expectedRevision: runtime.revision, conversations: [{ type: 'replace-range', ...TARGET,
                        start: 0, deleteCount: value.message.length, messages: replaced ? [structuredClone(NATIVE_ROW)] : [] }] })).revision
                    if (replaced) native.proofs.set('1', { ...proofAt(revision, 'completed', [MESSAGES_KEY]), outputMessageId: NATIVE_ROW.chatId })
                    liveConversation().message[1].data = 'edited m2'
                    runtime.markPersistentDataDirty(1)
                    return { revision, affectedKeys: [MESSAGES_KEY], heldKeys: [], deferredKeys: [] }
                },
            }))
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
            await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'removed-row', incomingKeys: [MESSAGES_KEY] })
            if (replaced) {
                const status = routeStatus('completed', 'committed', revision)
                native.publish(status)
                await expect(runtime.settleNativeGeneration(status)).resolves.toBe('released')
                releaseSend!()
            }
            await runtime.flushPendingDataLocally('after the page')
            const expected = replaced ? [['native-out', 'native reply']] : [['m2', 'edited m2']]
            expect(liveRows()).toEqual(expected)
            expect(await storedRows(store)).toEqual(expected)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it.each([false, true])('takes a page over from what the screen shows after its adoption failed (a chat was opened meanwhile: %s)', async opens => {
            const opened = { characterId: TARGET.characterId, conversationId: 'b-chat-2' }
            const description = JSON.stringify(['character', TARGET.characterId, 'desc'])
            let failure: 'none' | 'armed' | 'failed' | 'over' = 'none'
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed: opens, prepareState(state) {
                const restoreSelection = state.restoreSelection!
                state.restoreSelection = (...input) => {
                    restoreSelection(...input)
                    if (failure !== 'armed') return
                    failure = 'failed'
                    throw new Error('Synthetic adoption failure')
                }
            } })
            const before = runtime.revision
            const releaseSend = holdNavigableSend(opened)
            runtime.installNativeGenerationGuard(ticket(), opened)
            native.publish({ ...routeStatus('running', 'none'), ...opened })
            native.proofs.set('1', proofAt(before, 'issued', []))
            const read = store.readConversation.bind(store)
            const reading = deferred<void>(), answer = deferred<void>()
            store.readConversation = async (characterId, conversationId) => {
                const value = await read(characterId, conversationId)
                if (value?.revision === before && conversationId === opened.conversationId) {
                    reading.resolve()
                    await answer.promise
                }
                return value
            }
            const opening = opens ? runtime.activateConversation(opened.conversationId) : null
            if (opens) await reading.promise
            const describeCharacter = async (value: string, removed?: string) => (await store.commit({ expectedRevision: (await store.readRoot()).revision,
                unitMutations: [{ type: 'set', key: description, value }], ...(removed && { deleteCharacterIds: [removed] }) })).revision
            const ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    failure = 'armed'
                    return { revision: await describeCharacter('received', 'char-a'), affectedKeys: [description, JSON.stringify(['exists', 'character', 'char-a'])], heldKeys: [], deferredKeys: [] }
                },
            })
            installStoredReceive(store, async (command, args) => {
                if (failure === 'failed') {
                    failure = 'over'
                    if (opens) {
                        answer.resolve()
                        expect(await opening).toBe(true)
                        const live = liveConversation(opened.conversationId)
                        live.message[0] = { ...live.message[0], data: 'edited while the page is taken over' }
                        runtime.markPersistentDataDirty(1)
                    }
                    await describeCharacter('stored later')
                }
                return ipc(command, args)
            })
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
            await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'failed-adoption', incomingKeys: [description] })
            expect(failure).toBe('over')
            expect(getDatabase().characters.map(({ chaId, desc }) => [chaId, desc])).toEqual([['char-b', 'stored later']])
            releaseSend()
            const revision = (await store.readRoot()).revision
            const status = { ...routeStatus('cancelled', 'none', revision), ...opened }
            native.proofs.set('1', proofAt(revision, 'cancelled', []))
            native.publish(status)
            await expect(runtime.settleNativeGeneration(status)).resolves.toBe('released')
            await runtime.flushPendingDataLocally('after the reply')
            expect((await store.readCharacter(TARGET.characterId))!.value.desc).toBe('stored later')
            const expected = opens ? [['n1', 'edited while the page is taken over']] : [['m1', 'm1 row'], ['m2', 'm2 row']]
            expect(await storedRows(store, opens ? opened.conversationId : TARGET.conversationId)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })

        it('keeps a windowed edit when a reply is stored and settles while the refresh finishes a stopped receive', async () => {
            const { store, runtime, native, saveFailures } = await nativeRuntime({ windowed: true })
            const before = runtime.revision
            const width = !getDatabase().classicMaxWidth
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const edit = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1'))
            const receive = installStoredReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const result = await store.commit({ expectedRevision: before, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                    expect(edit!.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
                    edit!.release()
                    return { ...result, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                },
            }))
            // The reply is only added below the rows of the baseline.
            store.rebaseConversationHistory = async ({ baseline, current, characterId, conversationId }) => {
                const [originalCount, currentCount] = await Promise.all([baseline, current].map(async (lease) =>
                    (await lease.readConversationMetadata(characterId, conversationId))!.value.totalMessages))
                return { kind: 'mapped', originalCount, currentCount, spans: [{ originalStart: 0, currentStart: 0, count: originalCount }] }
            }
            let projectionReads = 0, settled = '', unreadable = true
            store.readNativeReceiveEvidence = async lease => {
                if (unreadable && lease.revision === before + 1 && ++projectionReads % 2 === 0) throw new Error('Lost projection evidence')
                if (!unreadable && !settled) {
                    settled = 'settling'
                    const revision = await commitNativeRow(store)
                    const status = routeStatus('completed', 'committed', revision)
                    native.proofs.set('1', { ...proofAt(revision), outputMessageId: 'native-out' })
                    native.publish(status)
                    settled = await runtime.settleNativeGeneration(status)
                }
                return nativeReceiveEvidence(lease.revision)
            }
            await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'stored-generation', incomingKeys: ['["root","classicMaxWidth"]'] }))
                .rejects.toThrow('Lost projection evidence')

            unreadable = false
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(settled).toBe('fenced')
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            await runtime.flushPendingDataLocally('after-stopped-receive')
            const expected = [['m1', 'edited m1'], ...OUTPUT_ROWS.slice(1)]
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(await storedRows(store)).toEqual(expected)
            expect(getDatabase().classicMaxWidth).toBe(width)
            expect(await receive.recover()).toMatchObject([{ state: { phase: 'delivered' }, finished: true }])
            expect(saveFailures).toEqual([])
        })

        it('shows a stopped receive at the end of a reply and keeps the edit of a message that another writer replaced', async () => {
            const { store, runtime, native } = await nativeRuntime({ windowed: true })
            const before = runtime.revision
            const width = !getDatabase().classicMaxWidth
            const releaseSend = registerGeneratingConversation(TARGET)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const edit = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1'))
            const ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const result = await store.commit({ expectedRevision: before, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                    expect(edit!.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
                    edit!.release()
                    return { ...result, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                },
            })
            let replaced = Infinity
            installStoredReceive(store, async (command, args) => {
                const reply = await ipc(command, args)
                // Another writer replaces the edited message once the receive is shown.
                if (command === 'pds_native_receive_acknowledge_delivery') {
                    replaced = (await store.commit({ expectedRevision: (await store.readRoot()).revision,
                        conversations: [{ type: 'replace-range', ...TARGET, start: 0, deleteCount: 1, messages: [row('m1', 'replaced m1')] }] })).revision
                }
                return reply
            })
            store.rebaseConversationHistory = async ({ baseline, current, characterId, conversationId }) => {
                const [originalCount, currentCount] = await Promise.all([baseline, current].map(async (lease) =>
                    (await lease.readConversationMetadata(characterId, conversationId))!.value.totalMessages))
                const first = current.revision >= replaced ? 1 : 0
                return { kind: 'mapped', originalCount, currentCount, spans: [{ originalStart: first, currentStart: first, count: originalCount - first }] }
            }
            let unreadable = true
            store.readNativeReceiveEvidence = async lease => {
                if (unreadable && lease.revision > before) throw new Error('Lost projection evidence')
                return nativeReceiveEvidence(lease.revision)
            }
            await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'stored-generation', incomingKeys: ['["root","classicMaxWidth"]'] }))
                .rejects.toThrow('Lost projection evidence')
            unreadable = false
            const status = routeStatus('cancelled', 'none')
            native.publish(status)
            await expect(runtime.settleNativeGeneration(status)).resolves.toBe('fenced')
            native.forget('1')
            releaseSend()
            await vi.waitFor(() => expect(runtime.pendingWorkingSetRefreshRevision).toBeNull())
            expect(getDatabase().classicMaxWidth).toBe(width)
            await runtime.flushPendingDataLocally('after-stopped-receive')
            const expected = [['m1', 'edited m1'], ['m2', 'm2 row']]
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(await storedRows(store)).toEqual(expected)
        })

        it('leaves a reload that would drop an edit to a person when a reply ends behind a stopped receive', async () => {
            const { store, runtime, native } = await nativeRuntime()
            const before = runtime.revision
            const releaseSend = registerGeneratingConversation(TARGET)
            disposers.push(releaseSend)
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const receive = installStoredReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const committed = await store.commit({ expectedRevision: before, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: true }] })
                    editFirstRow()
                    runtime.markPersistentDataDirty(1)
                    return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                },
            }))
            let unreadable = true
            store.readNativeReceiveEvidence = async lease => {
                if (unreadable && lease.revision > before) throw new Error('Lost projection evidence')
                return nativeReceiveEvidence(lease.revision)
            }
            await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'stored-generation', incomingKeys: ['["root","classicMaxWidth"]'] }))
                .rejects.toThrow('Lost projection evidence')
            unreadable = false
            // What became of another reroll is unknown, so only the stored rows can tell.
            native.port.finishReroll = async () => { throw new Error('Lost reroll') }
            await expect(runtime.finishNativeReroll({ ticket: ticket('2'), action: 'release' }, runtime.getStorageAuthorityEpoch(), () => false)).rejects.toThrow('Lost reroll')
            const status = routeStatus('cancelled', 'none')
            native.publish(status)
            native.proofs.set('1', proofAt((await store.readRoot()).revision, 'cancelled', []))
            await expect(runtime.settleNativeGeneration(status)).resolves.toBe('fenced')
            releaseSend()
            await vi.waitFor(async () => expect(await receive.recover()).toMatchObject([{ finished: true }]))
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            for (let turn = 0; turn < 20; turn++) await new Promise(resolve => setTimeout(resolve, 0))
            expect(liveRows()).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
            expect(getDatabase().classicMaxWidth).toBe(true)
            expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        })

        it('keeps the edit of the open chat over a received change while the reply of a sibling runs, and adopts that reply', async () => {
            const { store, runtime, native, saveFailures } = await nativeRuntime({
                windowed: true, active: [routeStatus('running', 'none')],
            })
            const sibling = { characterId: TARGET.characterId, conversationId: 'b-chat-2' }
            await expect(runtime.activateConversation(sibling.conversationId)).resolves.toBe(true)
            await runtime.flushPendingDataLocally('navigation')
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])
            const edit = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('n1'))
            const key = JSON.stringify(['messages', sibling.characterId, sibling.conversationId])
            const ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async () => {
                    const result = await store.commit({ expectedRevision: runtime.revision, conversations: [{
                        type: 'replace-range', ...sibling, start: 0, deleteCount: 1, messages: [row('n1', 'received')],
                    }] })
                    expect(edit!.applyRange(0, 1, [row('n1', 'local')], 'edit')).toBe(true)
                    edit!.release()
                    getDatabase().username = 'Independent edit'
                    return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
                },
            })
            const receive = installStoredReceive(store, ipc)
            store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
            store.rebaseConversationHistory = async ({ baseline, current, characterId, conversationId }) => {
                expect({ characterId, conversationId }).toEqual(sibling)
                expect(rows((await baseline.readConversation(characterId, conversationId))!.value.message)).toEqual([['n1', 'n1 row']])
                expect(rows((await current.readConversation(characterId, conversationId))!.value.message)).toEqual([['n1', 'received']])
                return { kind: 'mapped', originalCount: 1, currentCount: 1, spans: [] } satisfies ConversationHistoryMapping
            }
            await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'sibling-overlap', incomingKeys: [key] })
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(await receive.recover()).toMatchObject([{ state: { phase: 'delivered' }, finished: true }])
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])

            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision))
            native.publish(routeStatus('completed', 'committed', revision))
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(runtime.captureSelectedConversationTarget()).toMatchObject(sibling)
            expect(await selectedRows(runtime)).toEqual([['n1', 'local']])
            await runtime.flushPendingDataLocally('after-sibling-overlap')
            expect((await store.readRoot()).value.username).toBe('Independent edit')
            expect(await storedRows(store, sibling.conversationId)).toEqual([['n1', 'local']])
            await expect(runtime.activateConversation(TARGET.conversationId)).resolves.toBe(true)
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
        })

        it.each([false, true])('recovers preparation effects and normalized IDs without an output row, preserving unsaved edits (reload=%s)', async reload => {
            const first = await nativeRuntime()
            await first.store.commit({ expectedRevision: (await first.store.readRoot()).revision,
                conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: 1,
                    messages: [{ role: 'char', data: 'needs an ID' }, row('shared', 'first'), { ...row('', 'disabled'), disabled: true }, row('shared', 'second')] }] })
            const { store, runtime, native } = await nativeRuntime({ store: first.store,
                active: reload ? [routeStatus('running', 'none')] : [] })
            if (!reload) runtime.installNativeGenerationGuard(ticket(), TARGET, EFFECT_KEYS)
            editFirstRow()
            runtime.markPersistentDataDirty(1)
            const { revision } = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                unitMutations: [{ type: 'set', key: EFFECT_KEYS[0], value: { ...getDatabase().statics, messages: 73 } }],
                conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: 1,
                    messages: [row('normalized-m2', 'needs an ID')] }] })
            const settled = routeStatus('cancelled', 'none', revision)
            native.publish(settled)
            if (!reload) await expect(runtime.settleNativeGeneration(settled)).resolves.toBe('fenced')
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'fenced' }]))
            await expect(runtime.flushPendingDataLocally('preparation-edit')).rejects.toBeInstanceOf(PersistentMutationFencedError)
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'fenced' }])
            expect(liveConversation().message[0].data).toBe('edited m1')
            native.proofs.set('1', proofAt(revision, 'cancelled', [MESSAGES_KEY, EFFECT_KEYS[0]]))
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(getDatabase().statics.messages).toBe(73)
            const expected = [['m1', 'edited m1'], ['normalized-m2', 'needs an ID'], ['shared', 'first'], ['', 'disabled'], ['shared', 'second']]
            expect(liveRows()).toEqual(expected)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            await runtime.flushPendingDataLocally('recovered-preparation')
            expect(await storedRows(store)).toEqual(expected)
        })

        it('fences a lost adoption without saving stale target rows, keeps it fenced while the proof stays lost, then adopts', async () => {
            const { store, runtime, native, sync, saveFailures, backgroundErrors } = await nativeRuntime({ sync: true })
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            editFirstRow()
            runtime.markPersistentDataDirty(1)
            const revision = await commitNativeRow(store)
            const settled = routeStatus('completed', 'committed', revision)
            await expect(runtime.settleNativeGeneration(settled)).resolves.toBe('fenced')
            await expect(runtime.flushPendingDataLocally('lost-adoption')).rejects.toBeInstanceOf(PersistentMutationFencedError)
            const committed = [['m1', 'm1 row'], ['m2', 'm2 row'], ['native-out', 'native reply']]
            expect(await storedRows(store)).toEqual(committed)
            expect(liveRows()).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])

            native.publish(settled)
            // A refresh while the proof cannot be read keeps the fence and the unsaved edit.
            for (const click of [1, 2]) {
                await expect(runtime.retryCommittedWorkingSetRefresh(), `refresh ${click}`).resolves.toMatchObject({ projection: 'refresh-required' })
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'fenced' }])
                expect(liveRows()).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
                expect(await storedRows(store)).toEqual(committed)
            }
            expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)
            expect(sync.announced).toEqual([])
            native.proofs.set('1', proofAt(revision))
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            // The reply adopted by the retry is published as a completed send once the fence is gone.
            await vi.waitFor(() => expect(sync.announced).toEqual([[runtime.revision, 'generation-complete']]))
            expect(sync.drains).toHaveLength(1)
            expect(native.cancels).toEqual([])
            await runtime.flushPendingDataLocally('lost-adoption-recovered')
            expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row'], ['native-out', 'native reply']])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(saveFailures).toEqual([])
            // The lost response is reported once, with the fence.
            expect(backgroundErrors).toEqual([expect.objectContaining({ message: 'Synthetic lost proof response' })])
        })

        it('adopts a recovered native reply after windowed selection creates pending activation changes', async () => {
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({
                windowed: true, initialSelection: false, active: [routeStatus('running', 'none')], settle: false,
            })
            expect(runtime.getSelectedConversationMode()).toBeNull()
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])
            const selectionRevision = runtime.revision
            const nativeInteraction = 1700
            const nativeMemory = 'recovered native memory'
            const nativeStatics = { messages: 73, imports: 3 }
            let outputRevision: DataRevision | undefined
            // The native boundary maps only this exact append, checked against real immutable leases.
            store.rebaseConversationHistory = async request => {
                expect([request.characterId, request.conversationId]).toEqual([TARGET.characterId, TARGET.conversationId])
                expect(request.baseline.revision).toBe(selectionRevision)
                expect(request.current.revision).toBe(outputRevision)
                const original = await request.baseline.readConversation(TARGET.characterId, TARGET.conversationId)
                const current = await request.current.readConversation(TARGET.characterId, TARGET.conversationId)
                expect(original?.revision).toBe(selectionRevision)
                expect(current?.revision).toBe(outputRevision)
                expect(original?.value.id).toBe(TARGET.conversationId)
                expect(current?.value.id).toBe(TARGET.conversationId)
                expect(rows(original!.value.message)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
                expect(rows(current!.value.message)).toEqual(OUTPUT_ROWS)
                expect((await request.baseline.readCharacter(TARGET.characterId))!.value.lastInteraction).not.toBe(nativeInteraction)
                expect((await request.current.readCharacter(TARGET.characterId))!.value.lastInteraction).toBe(nativeInteraction)
                expect(current!.value.lastMemory).toBe(nativeMemory)
                return { kind: 'mapped', originalCount: original!.value.message.length,
                    currentCount: current!.value.message.length,
                    spans: [{ originalStart: 0, currentStart: 0, count: original!.value.message.length }] } satisfies ConversationHistoryMapping
            }
            const { characterFormatUpdate } = await import('../characters')
            await expect(runtime.activateCharacter(TARGET.characterId, {
                normalize: candidate => characterFormatUpdate(candidate, { updateInteraction: true }),
            })).resolves.toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            const activationInteraction = getDatabase().characters.find(character => character.chaId === TARGET.characterId)!.lastInteraction
            expect(activationInteraction).toBeDefined()
            expect((await store.readCharacter(TARGET.characterId))!.value.lastInteraction).not.toBe(activationInteraction)
            expect(await selectedRows(runtime)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])

            const revision = await commitNativeRow(store, {
                commit: input => store.commit({ ...input, unitMutations: [
                    { type: 'set', key: EFFECT_KEYS[0], value: nativeStatics },
                    { type: 'set', key: EFFECT_KEYS[1], value: nativeInteraction },
                    { type: 'set', key: EFFECT_KEYS[2], value: nativeMemory },
                ] }),
            })
            outputRevision = revision
            native.proofs.set('1', proofAt(revision, 'completed', [MESSAGES_KEY, ...EFFECT_KEYS]))
            native.publish(routeStatus('completed', 'committed', revision))
            await vi.waitFor(() => {
                expect(backgroundErrors).toEqual([])
                expect(runtime.getNativeGenerationGuards()).toEqual([])
            })
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(getDatabase().statics).toEqual(nativeStatics)
            expect(liveConversation().lastMemory).toBe(nativeMemory)
            expect(getDatabase().characters.find(character => character.chaId === TARGET.characterId)!.lastInteraction).toBe(activationInteraction)
            await runtime.flushPendingDataLocally('recovered-windowed-activation')
            expect((await store.readRoot()).value.statics).toEqual(nativeStatics)
            expect((await store.readConversation(TARGET.characterId, TARGET.conversationId))!.value.lastMemory).toBe(nativeMemory)
            expect((await store.readCharacter(TARGET.characterId))!.value.lastInteraction).toBe(activationInteraction)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('guards a ticket native still runs after a reload and adopts it when the status settles', async () => {
            const first = await nativeRuntime()
            const running = routeStatus('running', 'none')
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ store: first.store, active: [running] })
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])
            editFirstRow()
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('reloaded-edit')
            expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])

            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision))
            native.publish(routeStatus('cancelled', 'committed', revision))
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            expect(liveRows()).toEqual([['m1', 'edited m1'], ['m2', 'm2 row'], ['native-out', 'native reply']])
            expect(await storedRows(store)).toEqual(liveRows())
            expect(native.cancels).toEqual([])
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([
            { end: 'completed', reroll: false }, { end: 'completed', reroll: true }, { end: 'cancelled', reroll: false },
        ] as const)('shows a send that outlived its page as running until it settles ($end, reroll=$reroll)', async ({ end, reroll }) => {
            notifyGenerationCompletion.mockClear()
            const play = vi.spyOn(HTMLMediaElement.prototype, 'play').mockResolvedValue()
            const { store } = await nativeRuntime()
            const { runtime, native, backgroundErrors } = await nativeRuntime({
                store, active: [routeStatus('running', 'none')], initialSelection: false, page: true,
            })
            // The busy state refuses another send and message edits, and shows Stop.
            expect(get(doingChat)).toBe(true)
            expect(reserveGeneration()).toBeNull()
            getDatabase().playMessage = true
            // The reloaded page has no selection, so the conversation can still be opened.
            selectedCharID.set(1)
            expect(await runtime.activateCharacter(TARGET.characterId)).toBe(true)

            if (end === 'cancelled') {
                vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
                const unwatch = watchNativeLiveReplyTarget(TARGET.characterId, TARGET.conversationId)
                get(generationCancellation)!()
                unwatch()
                expect(native.cancels).toEqual(['1:user:onScreen'])
                expect(get(doingChat)).toBe(true)
            }
            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision, end))
            if (reroll) native.port.finishReroll = async () => ({ kind: 'released', revision } as never)
            native.publish({ ...routeStatus(end, 'committed', revision), messageId: NATIVE_ROW.chatId, ...(reroll && { rerollPending: true as const }) })
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            if (end === 'completed' && !reroll) {
                await vi.waitFor(() => expect(play).toHaveBeenCalledOnce())
                expect(notifyGenerationCompletion.mock.calls).toEqual([['native reply']])
            } else {
                await tick()
                expect(notifyGenerationCompletion).not.toHaveBeenCalled()
            }
            expect(backgroundErrors).toEqual([])
        })

        it.each([['none', 0], ['unavailable', 0], ['none', 1]] as const)('goes on in another library once native ends a stalled send of the replaced one (output %s, %i failed reads)', async (output, failures) => {
            const stalled = { ...routeStatus('running', 'unavailable'), pendingCommit: true, recovering: true as const, dispatch: 'issued' as const }
            const { runtime, native, store, backgroundErrors } = await nativeRuntime({ active: [stalled], page: true })
            let library = 'synthetic-native-library'
            store.readLibraryIdentity = async () => library
            native.publish({ ...stalled })
            await expect(runtime.waitForStalledNativeRecovery(TARGET)).resolves.toBe('stalled')
            const replacement = await store.materializeDatabase()
            replacement.characters[1].chats[0].message[0].data = 'Message of the other library'
            await expect(runtime.replacePersistentDatabase(replacement, 'synthetic-library-replacement', { authoritative: true }))
                .resolves.toMatchObject({ projection: 'applied' })
            library = 'synthetic-replacement-library'
            for (let count = 0; count < failures; count++) {
                vi.spyOn(store, 'readLibraryIdentity').mockRejectedValueOnce(new Error('Synthetic identity read failure'))
            }

            // Native has no proof for a send of a library that is gone.
            native.publish(routeStatus('stale', output))
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            getDatabase().username = 'Edited in the other library'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('synthetic-edit')
            expect((await store.readRoot()).value.username).toBe('Edited in the other library')
            expect((await storedRows(store))[0][1]).toBe('Message of the other library')
            expect(backgroundErrors).toHaveLength(failures)
        })

        it('holds only its own conversation while a send of an ended process cannot be settled', async () => {
            const { store } = await nativeRuntime()
            const stalled = { ...routeStatus('running', 'none'), recovering: true as const }
            const handoff = vi.fn(async () => {})
            const { runtime, native, backgroundErrors } = await nativeRuntime({ store, active: [stalled], page: true,
                prepare(value) { value.port.handoffRestoredHost = handoff } })
            expect(get(doingChat)).toBe(false)
            const reported = vi.fn()
            void runtime.waitForStalledNativeRecovery({ ...TARGET, conversationId: 'b-chat-2' }).then(reported)
            const held = runtime.waitForNativeGenerationTarget(TARGET)
            const refusal = runtime.waitForStalledNativeRecovery(TARGET)
            // The list only names the send. Native tries to settle it for the first status.
            expect(await Promise.race([refusal, tick().then(() => 'unreported')])).toBe('unreported')
            native.publish({ ...stalled })
            await expect(refusal).resolves.toBe('stalled')
            expect(get(doingChat)).toBe(false)

            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision, 'interrupted'))
            native.publish({ ...routeStatus('interrupted', 'committed', revision), messageId: NATIVE_ROW.chatId })
            await expect(held).resolves.toBe('released')
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            await expect(Promise.race([runtime.waitForNativeGenerationTarget(TARGET), runtime.waitForStalledNativeRecovery(TARGET)]))
                .resolves.toBe('released')
            expect(reported).not.toHaveBeenCalled()
            expect(native.cancels).toEqual([])
            // Nothing runs that could still ask this page for a plugin's work.
            expect(handoff).not.toHaveBeenCalled()
            expect(backgroundErrors).toEqual([])
        })

        it.each([false, true])('projects a reply recovered after the startup working set was loaded (windowed=%s)', async windowed => {
            const { store } = await nativeRuntime({ windowed })
            const { revision } = await store.readRoot()
            const recovering = deferred<void>()
            const allowRecovery = deferred<void>()
            const { runtime, native, backgroundErrors } = await nativeRuntime({
                store, windowed, active: [routeStatus('running', 'none')], settle: false,
                prepare(native) {
                    native.port.status = async () => {
                        recovering.resolve()
                        await allowRecovery.promise
                        const recovered = await commitNativeRow(store)
                        native.proofs.set('1', proofAt(recovered, 'interrupted'))
                        return routeStatus('interrupted', 'committed', recovered)
                    }
                },
            })
            try {
                await recovering.promise
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])
                expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS.slice(0, -1))
            } finally {
                allowRecovery.resolve()
            }
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
            expect(native.cancels).toEqual([])
            expect(backgroundErrors).toEqual([])
            expect(runtime.revision).toBe(revision + 1)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()

            const reopened = await nativeRuntime({ store, windowed })
            expect(reopened.runtime.revision).toBe(revision + 1)
            expect(await selectedRows(reopened.runtime)).toEqual(OUTPUT_ROWS)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS)
        })

        it('adopts a detached reroll already in the startup revision before draining deferred replies', async () => {
            const { store, answer, project } = await rerollCheckpoints()
            const { status, proof } = await answer()
            const atDrain: ReturnType<typeof liveRows>[] = []
            const { runtime, sync, native, backgroundErrors } = await nativeRuntime({
                store, active: [{ ...status, rerollDetached: true }],
                prepare(native) {
                    native.proofs.set('1', proof)
                    native.port.finishReroll = async request => {
                        expect(request).toEqual({ ticket: ticket(), action: 'recover' })
                        return project()
                    }
                },
                boundBeforeLoad: {
                    deferredRows: [row('remote')],
                    protects() {
                        atDrain.push(liveRows())
                        return !!liveConversation().rerollRecovery
                    },
                },
            })
            const projected = [['m1', 'm1 row'], ['m2', 'native reply']]
            expect(atDrain).toEqual([projected])
            expect(liveConversation().rerollRecovery).toBeUndefined()
            expect(liveConversation().message[1].responseVariants?.candidates.map(choice => rows(choice.messages)))
                .toEqual([[['m2', 'm2 row']], [['native-out', 'native reply']]])
            expect(liveRows()).toEqual([...projected, ['remote', 'remote row']])
            await vi.waitFor(() => expect(sync.announced).toEqual([[proof.revision + 2, 'generation-complete']]))
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(native.cancels).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('holds windowed reroll recovery until a running ticket projects its late answer', async () => {
            const { store, answer, project } = await rerollCheckpoints()
            const { runtime, native, sync, backgroundErrors } = await nativeRuntime({
                store, windowed: true, active: [routeStatus('running', 'none')], sync: true,
            })
            const held = runtime.waitForNativeGenerationTarget(TARGET)
            const requested = deferred<void>()
            const proceed = deferred<void>()
            native.port.finishReroll = async request => {
                expect(request).toEqual({ ticket: ticket(), action: 'recover' })
                requested.resolve()
                await proceed.promise
                return project()
            }
            const { status, proof } = await answer()
            native.proofs.set('1', proof)
            native.publish(status)
            try {
                expect(await Promise.race([held, requested.promise.then(() => 'recover')])).toBe('recover')
                expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET }])
                expect(sync.announced).toEqual([])
            } finally {
                proceed.resolve()
            }
            await expect(held).resolves.toBe('released')
            expect(liveConversation().rerollRecovery).toBeUndefined()
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            const projected = [['m1', 'm1 row'], ['m2', 'native reply']]
            expect(await selectedRows(runtime)).toEqual(projected)
            await vi.waitFor(() => expect(sync.announced).toEqual([[proof.revision + 1, 'generation-complete']]))
            await runtime.flushPendingDataLocally('after-reroll-recovery')
            expect((await store.readRoot()).revision).toBe(proof.revision + 1)
            expect(await storedRows(store)).toEqual(projected)
            expect(native.cancels).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('leaves an interrupted reroll with committed partial output for ordinary rollback', async () => {
            const { store, answer } = await rerollCheckpoints()
            const { runtime, native } = await nativeRuntime({ store, active: [routeStatus('running', 'none')] })
            const held = runtime.waitForNativeGenerationTarget(TARGET)
            const { status, proof } = await answer('interrupted')
            native.proofs.set('1', proof)
            native.port.finishReroll = async () => { throw new Error('No complete reroll to finish') }
            native.publish(status)
            await expect(held).resolves.toBe('released')
            expect(liveRows()).toEqual([['m1', 'm1 row'], ['native-out', 'native reply']])
            await rollbackReroll(runtime)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS.slice(0, 2))
            expect(liveConversation().rerollRecovery).toBeUndefined()
        })

        it.each([false, true])('keeps a retained reroll before its original after an intervening insert (resend=%s)', async resend => {
            const outputs = resend ? [row('parent'), NATIVE_ROW] : [NATIVE_ROW]
            const { store, answer, read, key } = await rerollCheckpoints(outputs)
            const { proof } = await answer()
            const edited = await store.commit({
                expectedRevision: proof.revision,
                conversations: [{ type: 'replace-range', ...TARGET, start: 1, deleteCount: 0, messages: [{ ...row('insert'), role: 'user' }] }],
            })
            const { runtime, native } = await nativeRuntime({ store })
            native.port.finishReroll = async () => {
                // Native keeps the first output as the anchor and clears the copies, so no paid row counts as replaceable.
                const recovery = (await read()).value.rerollRecovery!
                recovery.startIndex = 2
                recovery.outputs = {}
                const { revision } = await store.commit({
                    expectedRevision: edited.revision, unitMutations: [{ type: 'set', key, value: recovery }],
                })
                return { kind: 'retained', ...TARGET, revision, affectedUnitKeys: [key] }
            }
            await expect(runtime.finishNativeReroll({ ticket: ticket(), action: 'commit' }, runtime.getStorageAuthorityEpoch(), () => true))
                .resolves.toEqual({ kind: 'released' })
            expect(runtime.revision).toBe(edited.revision + 1)
            expect(liveConversation().rerollRecovery).toMatchObject({ startIndex: 2, firstOutput: { id: outputs[0].chatId, offset: 0 } })
            await rollbackReroll(runtime)
            const [first, ...later] = rows(outputs)
            expect(await storedRows(store)).toEqual([['m1', 'm1 row'], ['insert', 'insert row'], ['m2', first[1]], ...later])
            const saved = (await read()).value
            expect(saved.message[2].responseVariants?.candidates.map(({ messages }) => messages.map(({ data }) => data)))
                .toEqual([['m2 row'], [first[1]]])
            expect(saved.rerollRecovery).toBeUndefined()
        })

        it('fences a lost reroll acknowledgement until refresh adopts the one durable candidate', async () => {
            const { store, answer, project, read } = await rerollCheckpoints()
            const { runtime, native, sync } = await nativeRuntime({
                store, active: [routeStatus('running', 'none')], sync: true,
            })
            const held = runtime.waitForNativeGenerationTarget(TARGET)
            const { status, proof } = await answer()
            native.proofs.set('1', proof)
            let receipt: Awaited<ReturnType<typeof project>> | undefined
            native.port.finishReroll = async () => {
                receipt ??= await project()
                throw new Error('Synthetic lost reroll acknowledgement')
            }
            native.publish(status)
            await expect(held).resolves.toBe('fenced')
            expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)
            expect(sync.announced).toEqual([])
            // The original receipt stays unchanged. The projected ticket has left the active list.
            expect((await read()).value.rerollRecovery).toBeUndefined()
            native.port.active = async () => []
            native.port.finishReroll = async () => receipt!
            native.publish(routeStatus('completed', 'committed', proof.revision))
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(liveConversation().rerollRecovery).toBeUndefined()
            expect(liveRows()).toEqual([['m1', 'm1 row'], ['m2', 'native reply']])
            expect(liveConversation().message[1].responseVariants?.candidates).toHaveLength(2)
            await vi.waitFor(() => expect(sync.announced).toEqual([[proof.revision + 1, 'generation-complete']]))
            expect((await read()).revision).toBe(proof.revision + 1)
        })

        it.each([false, true])('keeps a reroll pending if the page leaves during the final save (failed=%s)', async failed => {
            const { store, answer, read } = await rerollCheckpoints()
            await answer()
            const { runtime, native } = await nativeRuntime({ store })
            const requests: NativeGenerationFinishRerollRequest[] = []
            native.port.finishReroll = async request => {
                requests.push(request)
                return { kind: 'released' }
            }
            const writing = deferred<void>()
            const resume = deferred<void>()
            const commit = store.commit.bind(store)
            vi.spyOn(store, 'commit').mockImplementationOnce(async input => {
                writing.resolve()
                await resume.promise
                if (failed) throw new Error('Synthetic final save failure')
                return commit(input)
            })
            let attached = true
            getDatabase().username = 'Edited before leaving'
            runtime.markPersistentDataDirty(1)
            const finishing = runtime.finishNativeReroll({ ticket: ticket(), action: 'commit' },
                runtime.getStorageAuthorityEpoch(), () => attached ? true : 'detached')
            try {
                expect(await Promise.race([writing.promise.then(() => 'saving'), finishing])).toBe('saving')
                attached = false
            } finally {
                resume.resolve()
            }
            await expect(finishing).resolves.toEqual({ kind: 'pending' })
            expect(requests).toEqual([])
            await runtime.flushPendingDataLocally('retry-final-edit')
            expect((await store.readRoot()).value.username).toBe('Edited before leaving')
            expect((await read()).value.rerollRecovery?.outputs['native-out']).toEqual(NATIVE_ROW)
        })

        it('leaves an attached reroll to its owner and releases it when the selection goes stale', async () => {
            const { store, answer, read } = await rerollCheckpoints()
            const { status, proof } = await answer()
            const requests: NativeGenerationFinishRerollRequest[] = []
            const { runtime } = await nativeRuntime({
                store, active: [status],
                prepare(native) {
                    native.proofs.set('1', proof)
                    native.port.finishReroll = async request => {
                        requests.push(request)
                        return { kind: 'released' }
                    }
                },
            })
            await expect(runtime.waitForNativeGenerationTarget(TARGET)).resolves.toBe('released')
            expect(requests).toEqual([])
            const epoch = runtime.getStorageAuthorityEpoch()
            const selected = () => runtime.captureSelectedConversationTarget()?.conversationId === TARGET.conversationId
            await expect(runtime.activateConversation('b-chat-2')).resolves.toBe(true)
            await expect(runtime.finishNativeReroll({ ticket: ticket(), action: 'commit' }, epoch, selected))
                .resolves.toEqual({ kind: 'released' })
            expect(requests).toEqual([{ ticket: ticket(), action: 'release' }])
            expect((await read()).value.rerollRecovery?.phase).toBe('generating')
            expect(await selectedRows(runtime)).toEqual([['n1', 'n1 row']])
        })

        it.each([
            'before reload', 'while buffered', 'after provider stream', 'before provider stream', 'before buffered provider reply',
        ] as const)('handles a ban edit %s on a restored ticket', async when => {
            const { store } = await nativeRuntime()
            const database = await store.materializeDatabase()
            database.banCharacterset = when === 'before reload' ? [] : ['Hang']
            const { revision } = await store.replaceFromDatabase(database)
            let providerStart: (() => (streaming: boolean) => void) | undefined
            let hostSignal: AbortSignal | undefined
            const { runtime, native } = await nativeRuntime({
                store, initialSelection: false,
                active: [{ ...routeStatus('running', 'none'), dispatch: 'issued', banCharacterset: ['Hang'] }],
                prepare(value) {
                    value.port.handoffRestoredHost = async (_ticket, signal, onStart) => {
                        providerStart = onStart
                        hostSignal = signal
                    }
                },
            })
            try {
                if (when !== 'before reload') {
                    expect(native.cancels).toEqual([])
                    if (when === 'after provider stream') providerStart!()(true)
                    const pending = when === 'before provider stream' || when === 'before buffered provider reply'
                    const reply = pending ? providerStart!() : undefined
                    getDatabase().banCharacterset.splice(0, 1)
                    await tick()
                    if (reply) {
                        expect(native.cancels).toEqual([])
                        expect(hostSignal?.aborted).toBe(false)
                        reply(when === 'before provider stream')
                        expect(hostSignal?.aborted).toBe(when === 'before buffered provider reply')
                    }
                }
                const streamed = when === 'after provider stream' || when === 'before provider stream'
                expect(native.cancels, 'restored ban edit stops only a buffered request').toEqual(streamed ? [] : ['1:user:beforeReply'])
            } finally {
                native.proofs.set('1', proofAt(revision, 'cancelled', []))
                native.publish(routeStatus('cancelled', 'none', revision))
                await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            }
        })

        it('reattaches a running stream on reload and releases it when Stop stored no reply', async () => {
            const first = await nativeRuntime()
            const { revision } = await first.store.readRoot()
            const active: NativeGenerationRouteStatus = {
                ...routeStatus('running', 'none'),
                streaming: true, dispatch: 'issued', messageId: NATIVE_ROW.chatId,
                messageTime: 1_760_000_000_000, generationInfo: { model: 'synthetic-model' }, deferStreamingDisplay: true,
            }
            const { runtime, native, store } = await nativeRuntime({ store: first.store, initialSelection: false, active: [active] })
            const reply = () => getNativeLiveReply(TARGET.characterId, TARGET.conversationId)
            try {
                expect(reply()).toMatchObject({
                    messageId: NATIVE_ROW.chatId, time: active.messageTime, generationInfo: active.generationInfo, sequence: '0', deferDisplay: true,
                })
                expect(runtime.captureSelectedConversationTarget()).toBeNull()
            } finally {
                native.proofs.set('1', proofAt(revision, 'cancelled', []))
                native.publish(routeStatus('cancelled', 'none', revision))
                await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            }
            expect(reply()).toBeUndefined()
            expect(await storedRows(store)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
            expect(native.cancels).toEqual([])
        })

        it.each([
            { sent: 'here', windowed: false }, { sent: 'here', windowed: true }, { sent: 'before a reload', windowed: false },
        ] as const)('reads the text of a reply at once and shows it below the rows that its request left (sent $sent, windowed=$windowed)', async ({ sent, windowed }) => {
            const here = sent === 'here'
            const preparing: NativeGenerationRouteStatus = { ...routeStatus('running', 'none'), dispatch: 'none' }
            const { runtime, native, store, backgroundErrors } = await nativeRuntime({ windowed, active: here ? [] : [preparing] })
            vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
            const reads: (string | undefined)[] = []
            native.port.stream = (_ticket, have) => {
                reads.push(have)
                return have ? new Promise(() => {}) : Promise.resolve({ sequence: '1', keep: 0, append: 'Streamed', closed: false })
            }
            const takeOver = deferred<void>()
            native.port.proof = async value => {
                await takeOver.promise
                return native.proofs.get(value.sequence)!
            }
            if (here) runtime.installNativeGenerationGuard(ticket(), TARGET)
            const unwatch = watchNativeLiveReplyTarget(TARGET.characterId, TARGET.conversationId)
            const reply = () => getNativeLiveReply(TARGET.characterId, TARGET.conversationId)
            const shown = await selectedRows(runtime)
            const { revision } = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                conversations: [{ type: 'replace-range', ...TARGET, start: 2, deleteCount: 0, messages: [row('trigger-row')] }] })
            native.proofs.set('1', proofAt(revision, 'issued'))
            const running: NativeGenerationRouteStatus = { ...routeStatus('running', 'none', revision), dispatch: 'issued', streaming: true, messageId: NATIVE_ROW.chatId }
            try {
                const adopted = here ? native.port.proof(ticket()).then(proof => runtime.adoptNativeGenerationCommit(proof)) : undefined
                if (here) runtime.followNativeGenerationStream(running)
                else native.publish(running)
                await vi.waitFor(() => expect(reads).toEqual([undefined]))
                await new Promise(resolve => setTimeout(resolve, 20))
                expect(await selectedRows(runtime)).toEqual(shown)
                expect(reply()).toMatchObject({ sequence: '0', text: '' })

                takeOver.resolve()
                await adopted
                await vi.waitFor(() => expect(reply()).toMatchObject({ sequence: '1', text: 'Streamed' }))
                expect(await selectedRows(runtime)).toEqual([...shown, ['trigger-row', 'trigger-row row']])
            } finally {
                takeOver.resolve()
                unwatch()
                native.proofs.set('1', proofAt(revision, 'cancelled', []))
                if (here) await runtime.settleNativeGeneration(routeStatus('cancelled', 'none', revision))
                else native.publish(routeStatus('cancelled', 'none', revision))
                await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            }
            expect(reply()).toBeUndefined()
            expect(backgroundErrors).toEqual([])
        })

        it.each(['replacement', 'activation', 'external refresh'] as const)('drops the old preview on library %s with the same conversation IDs', async operation => {
            const first = await nativeRuntime()
            let library = 'synthetic-native-library'
            first.store.readLibraryIdentity = async () => library
            const active: NativeGenerationRouteStatus = {
                ...routeStatus('running', 'none'), streaming: true, dispatch: 'issued', messageId: NATIVE_ROW.chatId,
            }
            const { runtime, native, store } = await nativeRuntime({ store: first.store, initialSelection: false, active: [active] })
            const reply = () => getNativeLiveReply(TARGET.characterId, TARGET.conversationId)
            try {
                expect(reply()?.messageId).toBe(NATIVE_ROW.chatId)
                const replacement = await store.materializeDatabase()
                replacement.characters[1].chats[0].message[0].data = 'Replacement library message'
                if (operation === 'replacement') {
                    await expect(runtime.replacePersistentDatabase(replacement, 'synthetic-library-replacement', { authoritative: true }))
                        .resolves.toMatchObject({ projection: 'applied' })
                } else if (operation === 'activation') {
                    await runtime.withPausedPersistentWrites('synthetic-library-activation', async token => {
                        const guard = runtime.beginActivatedLibraryGuard(token)
                        await store.replaceFromDatabase(replacement, token.revision)
                        await expect(runtime.refreshActivatedLibraryUnderPause(token)).resolves.toMatchObject({ projection: 'applied' })
                        guard.complete()
                    })
                } else {
                    const { revision } = await store.replaceFromDatabase(replacement)
                    library = 'synthetic-replacement-library'
                    await expect(runtime.refreshActiveWorkingSetFromStore(revision)).resolves.toMatchObject({ projection: 'applied' })
                }
                expect(await storedRows(store)).toEqual([['m1', 'Replacement library message'], ['m2', 'm2 row']])
                expect(reply()).toBeUndefined()
            } finally {
                native.publish(routeStatus('cancelled', 'none'))
                await vi.waitFor(() => expect(runtime.getNativeGenerationGuards().every(guard => guard.state === 'fenced')).toBe(true))
            }
        })

        it.each(['running', 'failed'] as const)('reports a recovered failure once only after following a running ticket (initial=%s)', async initial => {
            const report = vi.fn()
            const first = await nativeRuntime()
            const { revision } = await first.store.readRoot()
            const failed = routeStatus('failed', 'none', revision)
            const { native, runtime } = await nativeRuntime({
                store: first.store,
                active: [initial === 'running' ? routeStatus('running', 'none') : failed],
                prepare: (value) => {
                    value.proofs.set('1', proofAt(revision, 'failed', []))
                    value.port.reportRestoredHostFailure = report
                },
            })
            if (initial === 'running') {
                expect(report).not.toHaveBeenCalled()
                native.publish(failed)
            }
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            expect(report.mock.calls).toEqual(initial === 'running' ? [[failed]] : [])
        })

        it('fences a reloaded ticket whose status stays unreadable, and reloads its target once native no longer knows it', async () => {
            const first = await nativeRuntime()
            const { store, runtime, native, sync, saveFailures, backgroundErrors } = await nativeRuntime({
                store: first.store, active: [routeStatus('running', 'none')], settle: false, sync: true,
                prepare: (value) => { value.failing.status = true },
            })
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'fenced' }]))
            expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
            expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)
            // The fence reports why the status could not be read, once.
            expect(backgroundErrors).toEqual([expect.objectContaining({ message: 'Synthetic status failure' })])
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'fenced' }])
            expect(sync.drains).toEqual([])
            expect(sync.announced).toEqual([])

            // Native committed the reply and then dropped the ticket.
            await commitNativeRow(store)
            native.forget('1')
            native.failing.status = false
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(liveRows()).toEqual(OUTPUT_ROWS)
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(native.cancels).toEqual([])
            // What the released ticket committed is published as an edit once its reloaded target takes writes.
            await vi.waitFor(() => expect(sync.announced).toEqual([[runtime.revision, 'edit']]))
            expect(sync.drains).toHaveLength(1)
            expect(backgroundErrors).toHaveLength(1)
            editFirstRow()
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-unknown-ticket')
            expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row'], ['native-out', 'native reply']])
            expect(saveFailures).toEqual([])
        })

        it.each([
            { windowed: false, withOutput: false }, { windowed: false, withOutput: true },
            { windowed: true, withOutput: false }, { windowed: true, withOutput: true },
        ])("pauses editing while native's ticket list cannot be read after a reload, then guards the ticket it lists (windowed=$windowed, output=$withOutput)", async ({ windowed, withOutput }) => {
            const first = await nativeRuntime()
            const handoffs: string[] = []
            let restoredHostSignal: AbortSignal | undefined
            const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({
                store: first.store, windowed, active: [routeStatus('running', 'none')], settle: false,
                prepare: (value) => {
                    value.failing.active = true
                    value.port.handoffRestoredHost = async (ticket, signal) => {
                        handoffs.push(ticket.sequence)
                        restoredHostSignal = signal
                    }
                },
            })
            expect(handoffs).toEqual([])
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
            expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)
            expect(backgroundErrors).toEqual([expect.objectContaining({ message: 'Synthetic active list failure' })])
            // A refresh while the list still cannot be read keeps editing paused.
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
            expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)

            native.failing.active = false
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])
            expect(handoffs).toEqual(['1'])
            expect(restoredHostSignal?.aborted).toBe(false)
            if (windowed) {
                store.rebaseConversationHistory = async () => ({ kind: 'mapped', originalCount: 2,
                    currentCount: withOutput ? 3 : 2, spans: [{ originalStart: 0, currentStart: 0, count: 2 }] })
                const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row('m1'))
                expect(controller!.applyRange(0, 1, [row('m1', 'edited m1')], 'edit')).toBe(true)
                controller!.release()
            } else {
                editFirstRow()
                runtime.markPersistentDataDirty(1)
            }
            await runtime.flushPendingDataLocally('reinstalled-edit')
            expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ['m2', 'm2 row']])
            const revision = withOutput ? await commitNativeRow(store) : (await store.readRoot()).revision
            native.proofs.set('1', proofAt(revision, 'cancelled', withOutput ? [MESSAGES_KEY] : []))
            native.publish(routeStatus('cancelled', withOutput ? 'committed' : 'none', revision))
            await vi.waitFor(() => expect(restoredHostSignal?.aborted).toBe(true))
            await vi.waitFor(() => expect(runtime.getNativeGenerationGuards()).toEqual([]))
            const expected = [['m1', 'edited m1'], ['m2', 'm2 row'], ...(withOutput ? [['native-out', 'native reply']] : [])]
            expect(await storedRows(store)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            if (windowed) expect((await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))?.value.conversation.isStreaming).toBe(false)
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(saveFailures).toEqual([])
        })

        it('persists windowed reload normalization without a message edit or native output', async () => {
            const first = await nativeRuntime()
            const { store, runtime, native, saveFailures } = await nativeRuntime({
                store: first.store, windowed: true, active: [routeStatus('running', 'none')], settle: false,
                prepare: (value) => { value.failing.active = true },
            })
            expect((await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))?.value.conversation.isStreaming).toBeUndefined()
            native.failing.active = false
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(liveConversation().isStreaming).toBe(false)
            store.rebaseConversationHistory = async () => ({ kind: 'mapped', originalCount: 2,
                currentCount: 2, spans: [{ originalStart: 0, currentStart: 0, count: 2 }] })
            const revision = (await store.readRoot()).revision
            native.proofs.set('1', proofAt(revision, 'cancelled', []))
            const status = routeStatus('cancelled', 'none', revision)
            native.publish(status)
            await expect(runtime.settleNativeGeneration(status)).resolves.toBe('released')
            await runtime.flushPendingDataLocally('reload-normalization-without-edit')
            expect((await store.readConversationMetadata(TARGET.characterId, TARGET.conversationId))?.value.conversation.isStreaming).toBe(false)
            const expected = [['m1', 'm1 row'], ['m2', 'm2 row']]
            expect(await storedRows(store)).toEqual(expected)
            expect(await selectedRows(runtime)).toEqual(expected)
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(saveFailures).toEqual([])
        })
    })

    it.each(['library-change', 'replacement'] as const)('does not bless an old native ticket through a refresh after %s', async kind => {
        const { store, runtime, native, sync } = await nativeRuntime({ sync: true })
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        const original = await store.materializeDatabase()
        if (kind === 'library-change') {
            vi.spyOn(store, 'readLibraryIdentity').mockResolvedValue('different-synthetic-library')
        } else {
            original.username = 'Authoritative replacement'
            await expect(runtime.replacePersistentDatabase(original, 'replacement-with-old-ticket', { authoritative: true }))
                .resolves.toMatchObject({ projection: 'applied' })
        }
        const revision = (await store.readRoot()).revision
        await expect(runtime.refreshActiveWorkingSetFromStore(revision)).resolves.toMatchObject({ projection: 'applied' })
        native.proofs.set('1', proofAt(revision, 'cancelled', []))
        await expect(runtime.settleNativeGeneration(routeStatus('cancelled', 'none', revision))).resolves.toBe('fenced')
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'fenced' }])
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        expect(await storedRows(store)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
        expect(getDatabase().username).toBe(original.username)
        expect(sync.announced).toEqual([])

        // A refresh that reloads the target stops guarding the fenced ticket, which is then published as an edit.
        await expect(runtime.refreshActiveWorkingSetFromStore(revision)).resolves.toMatchObject({ projection: 'applied' })
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        await vi.waitFor(() => expect(sync.announced).toEqual([[runtime.revision, 'edit']]))
        expect(sync.drains).toHaveLength(1)
    })

    it('closes the chat of an unsaved edit that is gone behind the output, and keeps saving', async () => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        editFirstRow()
        runtime.markPersistentDataDirty(1)
        const revision = await commitNativeRow(store)
        // Another writer deletes the chat before the page adopts the reply.
        await store.commit({ expectedRevision: revision, conversations: [{ type: 'delete', ...TARGET }] })
        native.proofs.set('1', proofAt(revision))
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(getDatabase().characters[1].chats.map((value) => value.id)).toEqual(['b-chat-2'])
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        getDatabase().username = 'Edited afterwards'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-deleted-chat')
        expect((await store.readRoot()).value.username).toBe('Edited afterwards')
        expect((await store.materializeDatabase()).characters[1].chats.map((value) => value.id)).toEqual(['b-chat-2'])
        expect([...saveFailures, ...backgroundErrors]).toEqual([])
    })

    it.each([
        { reply: 'before', windowed: true }, { reply: 'before', windowed: false }, { reply: 'after', windowed: false },
    ])('closes the open character that a receive archived over an unsaved edit, and adopts a reply stored $reply it (windowed=$windowed)', async ({ reply, windowed }) => {
        const { store, runtime, native, saveFailures } = await nativeRuntime({ windowed })
        const target = { characterId: 'char-a', conversationId: 'a-chat' }
        const key = JSON.stringify(['archive', 'char-b'])
        // The summary of an archived character stays, its chats are gone, and its detail is refused.
        let archivedFrom = Infinity
        const acquire = store.acquireRevision.bind(store)
        store.acquireRevision = async (revision) => {
            const lease = await acquire(revision)
            const mark = <T extends { id: string }>(value: T) => revision >= archivedFrom && value.id === 'char-b'
                ? { ...value, conversationCount: 0, archived: { archivedAt: 1, conversationCount: 2, messageCount: 3 } } : value
            const summary = lease.readCharacterSummary.bind(lease), query = lease.queryCharacters.bind(lease)
            const detail = lease.readCharacter.bind(lease), metadata = lease.readConversationMetadata.bind(lease)
            lease.readCharacter = async (id) => {
                if (revision >= archivedFrom && id === 'char-b') throw new ArchivedCharacterError(id)
                return detail(id)
            }
            lease.readConversationMetadata = async (owner, id) => revision >= archivedFrom && owner === 'char-b' ? null : metadata(owner, id)
            lease.readCharacterSummary = async (id) => {
                const value = await summary(id)
                return value && mark(value)
            }
            lease.queryCharacters = async (input) => {
                const page = await query(input)
                return { ...page, items: page.items.map(mark) }
            }
            return lease
        }
        let revision = 0
        const commitReply = async () => {
            ({ revision } = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                conversations: [{ type: 'replace-range', ...target, start: 1, deleteCount: 0, messages: [structuredClone(NATIVE_ROW)] }] }))
        }
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                if (reply === 'before') await commitReply()
                const result = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                    unitMutations: [{ type: 'set', key: '["character","char-b","creatorNotes"]', value: 'archived' }] })
                archivedFrom = result.revision
                liveConversation('b-chat-2').note = 'Edit of the other chat'
                runtime.markPersistentDataDirty(1)
                return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
            },
        }) })
        disposers.push(() => vi.unstubAllGlobals())
        Object.assign(store, { nativeReceive: new SqlitePersistentDataStore().nativeReceive })
        store.lwwBindingState = async () => ({ targetAuthority: '1' })
        store.readNativeReceiveEvidence = async (lease) => nativeReceiveEvidence(lease.revision)
        runtime.installNativeGenerationGuard(ticket(), target)
        await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'archive', incomingKeys: [key] })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        if (reply === 'after') await commitReply()
        const settled = { ...routeStatus('completed', 'committed', revision), ...target }
        native.proofs.set('1', { ...proofAt(revision, 'completed', [JSON.stringify(['messages', target.characterId, target.conversationId])]), outputMessageId: 'native-out' })
        native.publish(settled)
        await expect(runtime.settleNativeGeneration(settled)).resolves.toBe('released')
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        // The archived character is closed, so nothing is typed into it that the store would refuse.
        expect(isWorkingSetCharacterStub(getDatabase().characters[1])).toBe(true)
        expect(runtime.captureSelectedConversationTarget()).toBeNull()
        getDatabase().username = 'Edited after reload'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-reload')
        expect((await store.readRoot()).value.username).toBe('Edited after reload')
        expect(await storedRows(store, target.conversationId, target.characterId)).toEqual([['a1', 'a1 row'], ['native-out', 'native reply']])
        expect(saveFailures).toEqual([])
    })

    it('fences a ticket that does not settle within the close bound, and a refresh stops it and reloads the target', async () => {
        const { store, runtime, native } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        await expect(runtime.closeNativeGenerations(20)).resolves.toEqual({ released: [], fenced: [ticket()] })
        expect(native.cancels).toEqual(['1:lifecycle'])
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'fenced', cancelled: true }])
        getDatabase().username = 'Edited after close'
        expect(() => runtime.markPersistentDataDirty(1)).toThrow(PersistentMutationFencedError)
        await expect(runtime.flushPendingDataLocally('after-close')).rejects.toBeInstanceOf(PersistentMutationFencedError)
        expect((await store.readRoot()).value.username).not.toBe('Edited after close')
        expect(getDatabase().username).toBe('Edited after close')

        // Native still runs the ticket after the retry bound.
        native.publish(routeStatus('running', 'none'))
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        expect(native.cancels).toEqual(['1:lifecycle', '1:authority'])
        expect(runtime.getNativeGenerationGuards()).toEqual([])
        expect(getDatabase().username).toBe((await store.readRoot()).value.username)
        getDatabase().username = 'Edited after refresh'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-refresh')
        expect((await store.readRoot()).value.username).toBe('Edited after refresh')
    })

    it('releases a ticket that settles within the close bound', async () => {
        const { store, runtime, native, saveFailures } = await nativeRuntime()
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        const closing = runtime.closeNativeGenerations(60_000)
        expect(native.cancels).toEqual(['1:lifecycle'])
        const revision = await commitNativeRow(store)
        native.proofs.set('1', proofAt(revision))
        await expect(runtime.settleNativeGeneration(routeStatus('cancelled', 'committed', revision))).resolves.toBe('released')
        await expect(closing).resolves.toEqual({ released: [ticket()], fenced: [] })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(liveRows()).toEqual(OUTPUT_ROWS)
        getDatabase().username = 'Edited after close'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-close')
        expect((await store.readRoot()).value.username).toBe('Edited after close')
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('NAV: navigates during the wait and adopts the reply into the old conversation only (windowed=%s)', async (windowed) => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ windowed })
        await runtime.withPausedPersistentWrites('native-send', async (token) => {
            runtime.installNativeGenerationGuard(ticket(), TARGET, EFFECT_KEYS)
            const { revision } = await store.commit({
                expectedRevision: token.revision,
                unitMutations: [{ type: 'set', key: EFFECT_KEYS[1], value: 1700 }],
            })
            await runtime.adoptNativeGenerationCommitInQueue(token, proofAt(revision, 'issued', EFFECT_KEYS))
        })
        await expect(runtime.activateConversation('b-chat-2')).resolves.toBe(true)
        await runtime.flushPendingDataLocally('navigation')
        expect(native.cancels).toEqual([])
        expect((await store.readCharacter('char-b'))!.value.chatPage).toBe(1)

        const key = JSON.stringify(['conversation', TARGET.characterId, TARGET.conversationId, 'toolCalls'])
        const tools = { rolled: { call: { id: 'rolled', name: 'rollDice', arg: { notation: '1d6' } }, response: [] } }
        const revision = await commitNativeRow(store, {
            commit: input => store.commit({ ...input, unitMutations: [{ type: 'set', key, value: tools }, { type: 'set', key: VARIABLES_KEY, value: {} }] }),
        })
        native.proofs.set('1', proofAt(revision, 'completed', [MESSAGES_KEY, key, VARIABLES_KEY]))
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        expect(liveConversation('b-chat-2').toolCalls).toBeUndefined()
        getDatabase().username = 'Edited after the reply'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-reply')
        expect((await store.readRoot()).value.username).toBe('Edited after the reply')
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-2' })
        expect(await selectedRows(runtime)).toEqual([['n1', 'n1 row']])
        expect(await storedRows(store, 'b-chat-2')).toEqual([['n1', 'n1 row']])
        expect(await storedRows(store)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row'], ['native-out', 'native reply']])
        await expect(runtime.activateConversation('b-chat-1')).resolves.toBe(true)
        expect(liveConversation().toolCalls).toEqual(tools)
        expect(await selectedRows(runtime)).toEqual([['m1', 'm1 row'], ['m2', 'm2 row'], ['native-out', 'native reply']])
        expect(native.cancels).toEqual([])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    describe('sync announcement', () => {
        const DRAINED_ROWS = [...OUTPUT_ROWS, ['remote-1', 'deferred remote row']]

        it('drains at once for a completed reply whose conversation no send lists, then announces generation-complete once', async () => {
            const { store, runtime, native, sync, saveFailures, backgroundErrors } = await nativeRuntime({ sync: true })
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision))
            sync.deferredRows.push(row('remote-1', 'deferred remote row'))
            const releaseDrain = sync.holdDrains()
            // The adoption resolves while the drain it started still waits.
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
            await vi.waitFor(() => expect(sync.drains).toEqual([expect.objectContaining({ bindingAuthority: 'synthetic-target' })]))
            expect(liveRows()).toEqual(OUTPUT_ROWS)
            expect(sync.announced).toEqual([])

            releaseDrain()
            await vi.waitFor(() => expect(sync.announced).toEqual([[revision + 1, 'generation-complete']]))
            expect(sync.pushes).toEqual([{ revision: revision + 1, targetMessages: true }])
            expect(liveRows()).toEqual(DRAINED_ROWS)
            editFirstRow()
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-native-announcement')
            expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ...DRAINED_ROWS.slice(1)])
            expect(sync.drains).toHaveLength(1)
            expect(sync.announced).toHaveLength(1)
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('pushes a completed reply only after its send releases the conversation, and pushes it then', async () => {
            const { store, runtime, native, sync, backgroundErrors } = await nativeRuntime({ sync: true })
            const releaseSend = registerGeneratingConversation(TARGET)
            let released = false
            try {
                runtime.installNativeGenerationGuard(ticket(), TARGET)
                const revision = await commitNativeRow(store)
                native.proofs.set('1', proofAt(revision))
                sync.deferredRows.push(row('remote-1', 'deferred remote row'))
                await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
                // The send still lists the conversation, so nothing is drained or pushed yet.
                await runtime.flushPendingDataLocally('while-generating')
                expect(sync.drains).toEqual([])
                expect(sync.pushes).toEqual([])
                expect(liveRows()).toEqual(OUTPUT_ROWS)

                releaseSend()
                released = true
                await vi.waitFor(() => expect(sync.pushes).toEqual([{ revision: revision + 1, targetMessages: true }]))
                expect(sync.announced).toEqual([[revision + 1, 'generation-complete']])
                expect(sync.drains).toEqual([expect.objectContaining({ generating: [] })])
                expect(await storedRows(store)).toEqual(DRAINED_ROWS)
            } finally {
                if (!released) releaseSend()
            }
            expect(backgroundErrors).toEqual([])
        })

        it.each(['cancelled', 'failed'] as const)('announces a %s ticket that kept its committed reply as a completed generation', async (phase) => {
            const { store, runtime, native, sync, backgroundErrors } = await nativeRuntime({ sync: true })
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision, phase))
            await expect(runtime.settleNativeGeneration(routeStatus(phase, 'committed', revision))).resolves.toBe('released')
            await vi.waitFor(() => expect(sync.announced).toEqual([[revision, 'generation-complete']]))
            expect(liveRows()).toEqual(OUTPUT_ROWS)
            expect(backgroundErrors).toEqual([])
        })

        it('ends a report still waiting for its conversation when the library is replaced', async () => {
            const { store, runtime, native, sync, backgroundErrors } = await nativeRuntime({ sync: true })
            const releaseSend = registerGeneratingConversation(TARGET)
            try {
                runtime.installNativeGenerationGuard(ticket(), TARGET)
                const revision = await commitNativeRow(store)
                native.proofs.set('1', proofAt(revision))
                await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
                // A later ticket reports under the authority a refresh installed while this report waits.
                const authority = runtime.getStorageAuthorityEpoch()
                await expect(runtime.refreshActiveWorkingSetFromStore(revision)).resolves.toMatchObject({ projection: 'applied' })
                expect(runtime.getStorageAuthorityEpoch()).not.toBe(authority)
                runtime.installNativeGenerationGuard(ticket('2'), TARGET)
                native.proofs.set('2', { ...proofAt(revision, 'cancelled', []), ticket: ticket('2') })
                await expect(runtime.settleNativeGeneration(routeStatus('cancelled', 'none', revision, '2'))).resolves.toBe('released')
                const replacement = await store.materializeDatabase()
                await expect(runtime.replacePersistentDatabase(replacement, 'synthetic-reset-while-generating', { authoritative: true }))
                    .resolves.toMatchObject({ projection: 'applied' })
            } finally {
                releaseSend()
            }
            // The release finds no report left waiting for it.
            await runtime.flushPendingDataLocally('after-reset-release')
            expect(sync.drains).toEqual([])
            expect(sync.announced).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('adopts a preparation cancelled during active listing before one startup drain and announcement', async () => {
            const { store } = await nativeRuntime()
            const key = JSON.stringify(['persona', 'persona', 'personaPrompt'])
            const promptsAtDrain: string[] = []
            const { runtime, sync, backgroundErrors, saveFailures } = await nativeRuntime({
                store,
                prepare(native) {
                    native.port.active = async () => {
                        const { revision } = await store.commit({
                            expectedRevision: (await store.readRoot()).revision,
                            unitMutations: [{ type: 'set', key, value: 'Prepared before Stop.' }],
                        })
                        native.port.proof = async () => {
                            // The proof command has to read the store after the list returns.
                            const head = await store.readRoot()
                            return proofAt(head.revision, 'cancelled', [key])
                        }
                        return [routeStatus('cancelled', 'none', revision)]
                    }
                },
                boundBeforeLoad: {
                    deferredRows: [row('remote-1', 'deferred remote row')],
                    protects() {
                        promptsAtDrain.push(getDatabase().personas[0].personaPrompt)
                        return false
                    },
                },
            })
            await vi.waitFor(() => expect(sync.announced).toEqual([[runtime.revision, 'edit']]))
            expect(promptsAtDrain).toEqual(['Prepared before Stop.'])
            expect(liveRows()).toEqual([...OUTPUT_ROWS.slice(0, 2), ['remote-1', 'deferred remote row']])
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(backgroundErrors).toEqual([])
            expect(saveFailures).toEqual([])
        })

        it('drains and announces a ticket resumed after a reload once it settles', async () => {
            const first = await nativeRuntime()
            const { store, runtime, native, sync, backgroundErrors } = await nativeRuntime({
                store: first.store, active: [routeStatus('running', 'none')], sync: true,
            })
            expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding' }])
            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision))
            sync.deferredRows.push(row('remote-1', 'deferred remote row'))
            expect(sync.drains).toEqual([])

            native.publish(routeStatus('completed', 'committed', revision))
            await vi.waitFor(() => expect(sync.announced).toEqual([[revision + 1, 'generation-complete']]))
            expect(sync.drains).toHaveLength(1)
            expect(liveRows()).toEqual(DRAINED_ROWS)
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it.each([
            { output: 'none', cause: 'edit' },
            { output: 'committed', cause: 'generation-complete' },
        ] as const)("drains the rows deferred before a crash once recovery settles the dead session's ticket at the first status read (output=$output)", async ({ output, cause }) => {
            const first = await nativeRuntime()
            const recovery = deferred<void>()
            let recovered = false
            const { store, runtime, sync, backgroundErrors } = await nativeRuntime({
                store: first.store, active: [routeStatus('running', 'none')],
                boundBeforeLoad: { deferredRows: [row('remote-1', 'deferred remote row')], protects: () => !recovered },
                prepare(native) {
                    // Recovery settles a record the dead session left running when the first status read reaches it.
                    native.port.status = async () => {
                        await recovery.promise
                        const revision = output === 'committed' ? await commitNativeRow(first.store) : (await first.store.readRoot()).revision
                        native.proofs.set('1', proofAt(revision, 'interrupted', output === 'committed' ? [MESSAGES_KEY] : []))
                        recovered = true
                        return routeStatus('interrupted', output, revision)
                    }
                },
            })
            // The startup drain ran while the journal still protected the conversation.
            expect(sync.drains).toHaveLength(1)
            expect(sync.deferredRows).toHaveLength(1)
            expect(await storedRows(store)).toEqual(OUTPUT_ROWS.slice(0, 2))
            recovery.resolve()
            const expected = [...OUTPUT_ROWS.slice(0, output === 'committed' ? 3 : 2), ['remote-1', 'deferred remote row']]
            await vi.waitFor(() => expect(sync.announced).toEqual([[runtime.revision, cause]]))
            expect(await storedRows(store)).toEqual(expected)
            expect(liveRows()).toEqual(expected)
            expect(sync.deferredRows).toEqual([])
            expect(runtime.getNativeGenerationGuards()).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

        it('pins the revision a native reply committed for official publication', async () => {
            const { publish, pin } = officialPublisherFake()
            const { store, runtime, native, backgroundErrors } = await nativeRuntime({ officialPublisher: { pin } })
            expect(pin).not.toHaveBeenCalled()
            runtime.installNativeGenerationGuard(ticket(), TARGET)
            const revision = await commitNativeRow(store)
            native.proofs.set('1', proofAt(revision))
            await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
            await vi.waitFor(() => expect(publish).toHaveBeenCalledOnce())
            expect(pin.mock.calls).toEqual([[revision]])
            expect(backgroundErrors).toEqual([])
        })
    })
})

describe('the save after a take-over', () => {
    type Fields = Record<string, unknown>
    const lore = { key: 'a', secondkey: '', insertorder: 100, comment: 'a', content: 'Synthetic', mode: 'normal', alwaysActive: false, selective: false }
    const TEXT = [undefined, '', 'text'], LIST = [undefined, [], ['x']], MAP = [undefined, {}, { a: '1' }], FLAG = [undefined, false, true]
    // Each field as it is missing, empty and filled. A chat never loses its tool calls.
    const SHAPES: Record<'chat' | 'character' | 'root', Record<string, unknown[]>> = {
        chat: {
            note: TEXT, folderId: TEXT, lastMemory: TEXT, supaMemoryData: TEXT, bindedPersona: TEXT, promptPresetId: TEXT, lastDate: [undefined, 0, 5],
            useLocallySetGlobalVariables: FLAG, modules: LIST, bookmarks: LIST, suggestMessages: LIST, localLore: [undefined, [], [lore]],
            scriptstate: [undefined, {}, { $a: '1' }], toolCalls: [{}, {}, { one: toolRecord('one', '1d6') }],
            bookmarkNames: MAP, GLGlobalVariables: MAP, savedToggleValues: MAP, hypaV3Data: [undefined, { summaries: [] }, { summaries: [{ text: 's', chatMemos: ['m1'], isImportant: false }] }],
        },
        character: {
            desc: TEXT, notes: TEXT, additionalText: TEXT, backgroundHTML: TEXT, largePortrait: FLAG, tags: LIST, alternateGreetings: LIST,
            globalLore: [undefined, [], [lore]], customscript: [undefined, [], [{ comment: 'c', in: 'a', out: 'b', type: 'editdisplay' }]], extentions: MAP,
        },
        root: {
            openAIKey: TEXT, customBackground: TEXT, autoTranslate: FLAG, hotkeys: [undefined, [], []], translatorPresetId: [undefined, 0, 1],
            chatLoadInitialPages: [undefined, 0, 7], risunestInlayFormat: [undefined, '', 'png'],
        },
    }
    const shape = (kind: keyof typeof SHAPES, index: number): Fields =>
        Object.fromEntries(Object.entries(SHAPES[kind]).filter(([, values]) => values[index] !== undefined).map(([field, values]) => [field, structuredClone(values[index])]))
    const ROUTES = ['a send', 'a script', 'a staged receive', 'a stored receive'] as const
    const CHATS = { 'is open': 'b-chat-1', 'was left': 'b-chat-1', 'was never opened': 'b-chat-2', 'is of another character': 'a-chat' }
    const PLACES = [['is open', false], ['is open', true], ['was left', false], ['was left', true], ['was never opened', true], ['is of another character', true]] as const

    it.each(ROUTES.flatMap(route => PLACES.flatMap(([place, windowed]) => ([[0, 1], [1, 2], [2, 1], [2, 0]] as const).map(([from, to]) => [route, place, windowed, from, to] as const))))(
        'writes nothing back and stores the next edit after %s reached a chat that %s (windowed=%s, shape %s to %s)', async (route, place, windowed, from, to) => {
            const target = { characterId: place === 'is of another character' ? 'char-a' : 'char-b', conversationId: CHATS[place] }
            const initial = { ...normalizeDatabaseDefaults({} as Database), ...shape('root', from) } as Database
            initial.botPresets[0].id = 'preset'
            initial.personas[0].id = 'persona'
            const character = (chaId: string, chats: Chat[]) => ({ type: 'character', chaId, name: chaId, chatPage: 0, chatFolders: [], globalLore: [], chats })
            initial.characters = [character('char-a', [chat('a-chat', [row('a1')])]),
                character('char-b', [chat('b-chat-1', [row('m1'), row('m2')]), chat('b-chat-2', [row('n1')])])] as unknown as Database['characters']
            const owner = initial.characters.find(value => value.chaId === target.characterId)!
            Object.assign(owner, shape('character', from))
            Object.assign(owner.chats.find(value => value.id === target.conversationId)!, shape('chat', from))
            const store = new IndexedDbPersistentDataStore(`take-over-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
            await store.open()
            await store.replaceFromDatabase(initial)
            const { runtime, native, saveFailures, backgroundErrors } = await nativeRuntime({ store, windowed })
            store.lwwBindingState = async () => ({ targetAuthority: '1' })
            const save = async () => {
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingDataLocally('take-over')
            }
            if (route === 'a send') runtime.installNativeGenerationGuard(ticket(), target)
            if (place === 'was left') expect(await runtime.activateConversation('b-chat-2')).toBe(true)
            await save()

            const units = (Object.keys(SHAPES) as (keyof typeof SHAPES)[]).flatMap(kind => {
                const prefix = kind === 'root' ? ['root'] : kind === 'character' ? ['character', target.characterId] : ['conversation', target.characterId, target.conversationId]
                const after = shape(kind, to)
                return Object.keys(SHAPES[kind]).map(field => ({ key: JSON.stringify([...prefix, field]),
                    ...(Object.hasOwn(after, field) ? { type: 'set' as const, value: after[field] } : { type: 'delete' as const }) }))
            })
            const affectedKeys = [...units.map(unit => unit.key), JSON.stringify(['messages', target.characterId, target.conversationId])]
            const write = async () => {
                const start = (await store.readConversationMetadata(target.characterId, target.conversationId))!.value.totalMessages
                return store.commit({ expectedRevision: (await store.readRoot()).revision, unitMutations: units,
                    conversations: [{ type: 'replace-range', ...target, start, deleteCount: 0, messages: [NATIVE_ROW] }] })
            }
            const receive = async () => ({ ...await write(), affectedKeys, heldKeys: [], deferredKeys: [] })
            if (route === 'a send') {
                const { revision } = await write()
                native.proofs.set('1', proofAt(revision, 'completed', affectedKeys))
                expect(await runtime.settleNativeGeneration({ ...routeStatus('completed', 'committed', revision), ...target })).toBe('released')
            } else if (route === 'a script') {
                const { adoption } = await runNativeScriptCommand(runtime, target,
                    async () => ({ kind: 'committed' as const, revision: (await write()).revision, affectedUnitKeys: affectedKeys }))
                expect(adoption).toMatchObject({ kind: 'adopted' })
            } else if (route === 'a staged receive') {
                Object.assign(store, { lwwStageReceive: async () => undefined, lwwFinishReceive: async () => undefined, lwwApplyReceive: receive })
                await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'take-over', changes: [], progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
            } else {
                vi.stubGlobal('__TAURI_INTERNALS__', { invoke: nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply: receive }) })
                Object.assign(store, { nativeReceive: new SqlitePersistentDataStore().nativeReceive })
                store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
                try { await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'take-over', incomingKeys: affectedKeys }) }
                finally { vi.unstubAllGlobals() }
            }

            const taken = await store.readRoot()
            await save()
            expect(await store.readRoot()).toEqual(taken)
            if (place === 'is open') {
                const stored = (await store.readConversationMetadata(target.characterId, target.conversationId))!.value.conversation
                // The page shows an empty list for lore that is missing.
                expect({ localLore: [], ...liveConversation() }).toMatchObject({ localLore: [], ...stored })
            }
            getDatabase().customCSS = 'edited after it'
            await save()
            expect((await store.readRoot()).value.customCSS).toBe('edited after it')
            expect([...saveFailures, ...backgroundErrors]).toEqual([])
        })
})

describe('native script commit adoption', () => {
    const SCRIPT_ROW: Message = { role: 'user', data: 'script input', chatId: 'script-in' }
    const SCRIPT_ROWS = [['m1', 'm1 row'], ['m2', 'm2 row'], ['script-in', 'script input']]
    const EDITED_SCRIPT_ROWS = [['m1', 'edited m1'], ['m2', 'm2 row'], ['script-in', 'script input']]
    /** A runtime over a store that reads its sync binding, as the native store does. */
    async function scriptRuntime(options: Parameters<typeof nativeRuntime>[0] = {}) {
        const harness = await nativeRuntime(options)
        harness.store.lwwBindingState ??= async () => ({ targetAuthority: 'synthetic-target' })
        return harness
    }
    /** What a script command was called with, read after a flush, for a commit adopted without the port. */
    const scriptCall = async (runtime: PersistentDataRuntime, store: PersistentDataStore, target = TARGET): Promise<NativeScriptCall> => ({
        ...target, expectedRevision: runtime.revision, libraryIdentity: (await store.readLibraryIdentity!())!,
        bindingAuthority: 'synthetic-target', authorityEpoch: runtime.getStorageAuthorityEpoch(),
    })
    /** Native's commit for the command: the conversation's variables replaced and `rows` appended. */
    async function commitScript(store: PersistentDataStore, call: NativeScriptCall,
        variables: Record<string, unknown> = { $mood: 'bright' }, rows: Message[] = [SCRIPT_ROW]): Promise<NativeScriptCommitted> {
        const { characterId, conversationId } = call
        const variablesKey = JSON.stringify(['conversation', characterId, conversationId, 'scriptstate'])
        const start = (await store.readConversationMetadata(characterId, conversationId))!.value.totalMessages
        const { revision } = await store.commit({
            expectedRevision: call.expectedRevision,
            unitMutations: [{ type: 'set', key: variablesKey, value: variables }],
            ...(rows.length ? { conversations: [{ type: 'replace-range' as const, characterId, conversationId, start, deleteCount: 0, messages: structuredClone(rows) }] } : {}),
        })
        return { kind: 'committed', revision, affectedUnitKeys: [...(rows.length ? [JSON.stringify(['messages', characterId, conversationId])] : []), variablesKey] }
    }
    /** Runs a script command through the port: native commits as `commitScript` does, and `after` runs before its reply returns. */
    const runScript = (runtime: PersistentDataRuntime, store: PersistentDataStore, options: {
        target?: typeof TARGET
        variables?: Record<string, unknown>
        rows?: Message[]
        after?(committed: NativeScriptCommitted, call: NativeScriptCall): void
    } = {}) => runNativeScriptCommand(runtime, options.target ?? TARGET, async (call) => {
        const committed = await commitScript(store, call, options.variables, options.rows)
        options.after?.(committed, call)
        return committed
    })
    /** The first `count` adoptions meet a journal that keeps changing, which a save settles. */
    const refuseAdoptions = (runtime: PersistentDataRuntime, count: number) => {
        const adopt = vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue')
        for (let index = 0; index < count; index++) adopt.mockRejectedValueOnce(new ConversationJournalConflictError('journal-changed'))
        return adopt
    }
    /** Hooks into each pause the port opens after the command's own: `before` runs ahead of it, `inside` after its opening save. */
    function hookAdoptionRetries(runtime: PersistentDataRuntime, hooks: { before?(retry: number): Promise<void>; inside?(retry: number): Promise<void> }) {
        const pause = runtime.withPausedPersistentWrites
        let calls = 0
        vi.spyOn(runtime, 'withPausedPersistentWrites').mockImplementation(async <T>(reason: string, operation: (token: PersistentMutationToken) => Promise<T>) => {
            const retry = calls++ - 1
            if (retry < 0) return pause(reason, operation)
            await hooks.before?.(retry)
            return pause(reason, async (token) => {
                await hooks.inside?.(retry)
                return operation(token)
            })
        })
    }
    const storedRevision = async (store: PersistentDataStore) => (await store.readRoot()).revision
    /** Opens an edit of a row of the windowed conversation; the returned function makes it, holding it in the journal. */
    async function openWindowedEdit(runtime: PersistentDataRuntime, index = 0) {
        const id = `m${index + 1}`
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, index, row(id))
        return () => {
            expect(controller!.applyRange(index, index + 1, [row(id, `edited ${id}`)], 'edit')).toBe(true)
            controller!.release()
        }
    }
    /** Records recency of the windowed target, which only a save places. */
    const recordRecency = (runtime: PersistentDataRuntime) =>
        expect(runtime.recordSelectedCharacterLastInteraction(runtime.captureSelectedConversationAuthority()!, getDatabase().characters[1].lastInteraction, 1234)).toBe(true)
    /** A chat variable of the fixture conversation as a script reads it: through the session, which a windowed conversation has not. */
    const readVariable = (runtime: PersistentDataRuntime, key: string) => {
        const session = runtime.getActiveConversationSession()
        return session ? session.readChatVariable(key) : liveConversation().scriptstate?.[`$${key}`]
    }

    it.each([false, true])('shows the rows and variables a script committed, and the next save commits nothing (windowed=%s)', async (windowed) => {
        const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime({ windowed })
        const basis = { ...TARGET, expectedRevision: runtime.revision, libraryIdentity: 'synthetic-native-library',
            bindingAuthority: 'synthetic-target', authorityEpoch: runtime.getStorageAuthorityEpoch() }
        const calls: NativeScriptCall[] = []

        const { reply, adoption } = await runScript(runtime, store, { after: (_, call) => { calls.push(call) } })
        expect(calls).toEqual([basis])
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        expect(runtime.revision).toBe(reply.revision)
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        await runtime.flushPendingDataLocally('after-script-commit')
        expect(await storedRevision(store)).toBe(reply.revision)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    /** Runs a script command that answers its commit with the reads of its adoption, as the native commands do. */
    const runAnswered = ({ store, runtime, takeovers }: Awaited<ReturnType<typeof scriptRuntime>>, options: {
        rows?: Message[]
        variables?: Record<string, unknown>
        /** Runs between the commit and the answer. */
        committed?(): Promise<void>
        /** Runs once the answer arrived, before its adoption. */
        answered?(): Promise<void>
    } = {}) => runNativeScriptCommand(runtime, TARGET, async (call, ask) => {
        const reply = await ask(async (takeover) => {
            const committed = await commitScript(store, call, options.variables, options.rows)
            await options.committed?.()
            return { ...committed, ...await takeovers!.answer(takeover, committed.revision) }
        })
        await options.answered?.()
        return reply
    })

    it.each([false, true])('takes a commit over with one command, which has every read of the adoption (windowed=%s)', async (windowed) => {
        const harness = await scriptRuntime({ windowed })
        const { store, runtime, saveFailures, backgroundErrors } = harness
        const takeovers = harness.takeovers!
        const changes = indexChanges(store)
        // The place of an unsaved row is looked up by its ID.
        const edit = windowed ? await openWindowedEdit(runtime) : null
        const commands: string[] = []
        const { reply, adoption } = await runAnswered(harness, {
            async committed() {
                changes.push({ revision: await storedRevision(store), key: { kind: 'conversation', key1: TARGET.characterId, key2: TARGET.conversationId } })
            },
            async answered() {
                edit?.()
                for (const command of ['acquireCurrentRevision', 'acquireRevision', 'readLibraryIdentity'] as const) {
                    vi.spyOn(store, command).mockImplementation(async () => { commands.push(command); throw new Error('Synthetic command failure') })
                }
            },
        })
        vi.restoreAllMocks()
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        expect(commands).toEqual([])
        expect(await selectedRows(runtime)).toEqual(windowed ? EDITED_SCRIPT_ROWS : SCRIPT_ROWS)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        if (windowed) {
            // A summary, the changes and the rows of an open window: none is read by a command of its own.
            expect(takeovers.reads.map((read) => read.read)).toEqual(expect.arrayContaining(['workingSetChanges', 'conversationMetadata', 'conversationWindow']))
            expect(takeovers.missed).toEqual([])
        }
        expect(takeovers.open.size).toBe(0)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('shows and saves while the cursor and the release behind a takeover wait, and the cursor only goes on', async () => {
        const harness = await scriptRuntime({ windowed: true })
        const { store, runtime, saveFailures, backgroundErrors } = harness
        const takeovers = harness.takeovers!
        const cursors: DataRevision[] = []
        const [slow, again] = [deferred<void>(), deferred<void>()]
        const warned = vi.spyOn(console, 'warn').mockImplementation(() => {})
        store.commitWorkingSetChangeCursor = async (revision) => {
            cursors.push(revision)
            if (cursors.length === 1) await slow.promise
            if (cursors.length === 3) await again.promise
        }
        const releases: string[] = []
        const { heldRevisions } = store
        vi.spyOn(heldRevisions!, 'open').mockImplementation((answer) => ({ ...takeovers.open.get(answer.lease)!, release: async () => {
            releases.push(answer.lease)
        } }))

        const first = await runAnswered(harness)
        const second = await runAnswered(harness, { variables: { $mood: 'calm' }, rows: [row('script-2', 'second')] })
        const third = await runAnswered(harness, { variables: { $mood: 'late' }, rows: [row('script-3', 'third')] })
        expect([first, second, third].map(({ adoption }) => adoption?.kind)).toEqual(['adopted', 'adopted', 'adopted'])
        const expected = [...SCRIPT_ROWS, ['script-2', 'second'], ['script-3', 'third']]
        expect(await selectedRows(runtime)).toEqual(expected)
        // Hiding or closing the app saves what is pending without them.
        ;(await openWindowedEdit(runtime))()
        await runtime.flushPendingDataLocally('hide')
        expect(await storedRows(store)).toEqual([['m1', 'edited m1'], ...expected.slice(1)])
        expect(cursors).toEqual([first.reply.revision])
        // The release can hold up what the display asks the store for, so it goes last.
        expect(releases).toEqual([])

        // A refused one is behind the next at worst.
        slow.reject(new Error('Synthetic cursor failure'))
        await vi.waitFor(() => expect(releases).toEqual(takeovers.requests.map(({ lease }) => lease)))
        expect(cursors).toEqual([first.reply.revision, third.reply.revision])
        const next = await runAnswered(harness, { variables: { $mood: 'next' }, rows: [] })
        await vi.waitFor(() => expect(cursors.at(-1)).toBe(next.reply.revision))
        // A save commits the cursor itself, above the one that a takeover left waiting.
        await runAnswered(harness, { variables: { $mood: 'passed' }, rows: [] })
        await runtime.commitPersistentUnitIntent('direct-cursor', [{ type: 'set', key: JSON.stringify(['root', 'customCSS']), value: '.synthetic {}' }])
        const saved = runtime.revision
        again.resolve()
        const last = await runAnswered(harness, { variables: { $mood: 'last' }, rows: [] })
        await vi.waitFor(() => expect(cursors.at(-1)).toBe(last.reply.revision))
        expect(cursors).toEqual([first, third, next].map(({ reply }) => reply.revision).concat(saved, last.reply.revision))
        expect(warned).toHaveBeenCalledOnce()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([false, true])('takes a proof over from the current revision when a save passed its answer in the queue (windowed=%s)', async (windowed) => {
        const { store, runtime, native, takeovers, saveFailures, backgroundErrors } = await scriptRuntime({ windowed })
        const changes = indexChanges(store)
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        const issued = await commitNativeRow(store)
        changes.push({ revision: issued, key: { kind: 'conversation', key1: TARGET.characterId, key2: TARGET.conversationId } })
        native.proofs.set('1', proofAt(issued, 'issued'))
        const css = '.synthetic { color: red; }'
        await runtime.withNativeGenerationProof(ticket(), (ask) => ask((takeover) => native.port.proof(ticket(), takeover)), async (proof) => {
            getDatabase().customCSS = css
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('before-adoption')
            const saved = await storedRevision(store)
            expect(saved).toBeGreaterThan(issued)
            await runtime.adoptNativeGenerationCommit(proof)
            expect(runtime.revision).toBe(saved)
        })
        expect(await selectedRows(runtime)).toEqual(OUTPUT_ROWS)
        expect(getDatabase().customCSS).toBe(css)
        expect(takeovers!.open.size).toBe(0)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('takes a commit over from the current revision when the working set passed the answer of its command', async () => {
        const harness = await scriptRuntime({ windowed: true })
        const { store, runtime, saveFailures, backgroundErrors } = harness
        const edit = await openWindowedEdit(runtime)
        // The save between the two attempts stores the edit above the commit.
        refuseAdoptions(runtime, 1)
        const { reply, adoption } = await runAnswered(harness, { answered: async () => edit() })
        expect(await storedRows(store)).toEqual(EDITED_SCRIPT_ROWS)
        expect(adoption).toEqual({ kind: 'adopted', revision: await storedRevision(store) })
        expect(runtime.revision).toBeGreaterThan(reply.revision)
        expect(await selectedRows(runtime)).toEqual(EDITED_SCRIPT_ROWS)
        expect(harness.takeovers!.open.size).toBe(0)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('merges what another writer committed after the answer of a command, as after a commit behind the adoption', async () => {
        const harness = await scriptRuntime({ windowed: true })
        const { store, runtime, saveFailures, backgroundErrors } = harness
        const changes = indexChanges(store)
        const note = 'Note another writer committed'
        const change = async (conversationId: string) =>
            changes.push({ revision: await storedRevision(store), key: { kind: 'conversation', key1: TARGET.characterId, key2: conversationId } })
        const { reply, adoption } = await runAnswered(harness, {
            committed: async () => { await change('b-chat-1') },
            async answered() {
                await store.commit({ expectedRevision: await storedRevision(store),
                    unitMutations: [{ type: 'set', key: JSON.stringify(['conversation', 'char-b', 'b-chat-2', 'note']), value: note }] })
                await change('b-chat-2')
            },
        })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        ;(await openWindowedEdit(runtime))()
        await runtime.flushPendingDataLocally('after-foreign-commit')
        expect(await storedRows(store)).toEqual(EDITED_SCRIPT_ROWS)
        expect(await selectedRows(runtime)).toEqual(EDITED_SCRIPT_ROWS)
        expect((await store.readConversation('char-b', 'b-chat-2'))!.value.note).toBe(note)
        expect(runtime.revision).toBe(await storedRevision(store))
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each(['the command rejects after its commit', 'the adoption is refused', 'the open chat changes',
        'the answer has no reads'] as const)('ends the lease of a takeover when %s', async (event) => {
        const harness = await scriptRuntime({ windowed: true })
        const { store, runtime } = harness
        const takeovers = harness.takeovers!
        const refused = new Error('Synthetic refusal')
        if (event === 'the adoption is refused') vi.spyOn(runtime, 'adoptNativeScriptCommitInQueue').mockRejectedValue(refused)
        let sent = 0
        const result = runNativeScriptCommand(runtime, TARGET, async (call, ask) => {
            let committed: NativeScriptCommitted | undefined
            const send = () => ask(async (takeover) => {
                sent++
                committed ??= await commitScript(store, call)
                const answer = await takeovers.answer(takeover, committed.revision)
                if (event === 'the command rejects after its commit' && sent === 1) throw refused
                if (event === 'the answer has no reads') return { ...committed }
                return { ...committed, ...answer }
            })
            const reply = await send().catch(send)
            if (event === 'the open chat changes') void runtime.activateConversation('b-chat-2')
            return reply
        })
        const { reply, adoption } = await result
        expect(adoption).toMatchObject({ kind: event === 'the adoption is refused' ? 'refresh-required' : 'adopted' })
        expect(sent).toBe(event === 'the command rejects after its commit' ? 2 : 1)
        // Each try has a lease of its own name, so a late one cannot end up under the name in use.
        expect(new Set(takeovers.requests.map(({ lease }) => lease)).size).toBe(sent)
        await vi.waitFor(() => expect(takeovers.open.size).toBe(0))
        if (event === 'the adoption is refused') return
        expect(await storedRows(store)).toEqual(SCRIPT_ROWS)
        expect(runtime.revision).toBeGreaterThanOrEqual(reply.revision)
        if (event === 'the open chat changes') {
            await vi.waitFor(() => expect(getDatabase().characters[1].chatPage).toBe(1))
            await runtime.activateConversation('b-chat-1')
        }
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
    })

    it('returns any other reply unchanged, adopting nothing', async () => {
        const { store, runtime } = await scriptRuntime()
        const refused = { kind: 'stale' }
        const result = await runNativeScriptCommand(runtime, TARGET, async () => refused)
        expect(result.reply).toBe(refused)
        expect(result.adoption).toBeNull()
        expect(runtime.revision).toBe(await storedRevision(store))
    })

    it.each(['an unopened character', 'an unopened conversation of the open character'] as const)(
        'advances past a commit to %s, which then opens with the stored rows', async (unopened) => {
        const { store, runtime, backgroundErrors } = await scriptRuntime()
        const character = unopened === 'an unopened character'
        const target = character ? { characterId: 'char-a', conversationId: 'a-chat' } : { characterId: 'char-b', conversationId: 'b-chat-2' }
        const catalog = JSON.stringify(getDatabase().characters[0])
        const counted = getConversationSummaryStub(liveConversation('b-chat-2'))!.messageCount

        const { reply, adoption } = await runScript(runtime, store, { target })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        expect(runtime.revision).toBe(reply.revision)
        if (character) expect(JSON.stringify(getDatabase().characters[0])).toBe(catalog)
        else {
            // The chat list's summary counts the new row without loading the conversation.
            expect(liveConversation('b-chat-2').message).toEqual([])
            expect(getConversationSummaryStub(liveConversation('b-chat-2'))?.messageCount).toBe(counted + 1)
        }
        await runtime.flushPendingDataLocally('after-unopened-script')
        expect(await storedRevision(store)).toBe(reply.revision)
        await expect(character ? runtime.activateCharacter('char-a') : runtime.activateConversation('b-chat-2')).resolves.toBe(true)
        expect(await selectedRows(runtime)).toEqual([[character ? 'a1' : 'n1', character ? 'a1 row' : 'n1 row'], ['script-in', 'script input']])
        expect(readVariable(runtime, 'mood')).toBe('bright')
        expect(backgroundErrors).toEqual([])
    })

    it.each(['library', 'authority', 'token'] as const)('refuses a commit after a %s change, adopting nothing', async (change) => {
        const { store, runtime, sync } = await scriptRuntime({ sync: true })
        const call = await scriptCall(runtime, store)
        if (change === 'authority') {
            await expect(runtime.refreshActiveWorkingSetFromStore(runtime.revision)).resolves.toMatchObject({ projection: 'applied' })
        }
        const committed = await commitScript(store, call)
        if (change === 'library') vi.spyOn(store, 'readLibraryIdentity').mockResolvedValue('different-synthetic-library')
        // A token whose pause ended adopts nothing either.
        const ended = change === 'token' ? await runtime.withPausedPersistentWrites('ended-script-pause', async (token) => token) : null

        await expect(ended ? runtime.adoptNativeScriptCommitInQueue(ended, { ...call, ...committed })
            : runtime.withPausedPersistentWrites('script-adoption', (token) => runtime.adoptNativeScriptCommitInQueue(token, { ...call, ...committed })))
            .rejects.toThrow(change === 'library'
                ? expect.objectContaining({ name: 'NativeGenerationAdoptionError', reason: 'library-changed' }) : PersistentMutationFencedError)
        expect(runtime.revision).toBe(call.expectedRevision)
        expect(liveRows()).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
        expect(liveConversation().scriptstate?.$mood).toBeUndefined()
        expect(sync.announced).toEqual([])
    })

    it('leaves a commit to a library this WebView no longer shows to that library', async () => {
        const { store, runtime, sync } = await scriptRuntime({ sync: true })
        const { adoption } = await runScript(runtime, store, {
            after: () => { vi.spyOn(store, 'readLibraryIdentity').mockResolvedValue('different-synthetic-library') },
        })
        expect(adoption).toEqual({ kind: 'stale' })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(liveRows()).toEqual([['m1', 'm1 row'], ['m2', 'm2 row']])
        expect(sync.announced).toEqual([])
    })

    it.each(['a save queued during the command', 'no save'] as const)('places a held row edit of a complete target on the commit, with %s', async (save) => {
        const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime()
        // A save that conflicts with the commit is merged through the change index, as on the native store.
        const changes = indexChanges(store)
        let queued: Promise<void> | undefined
        const { reply, adoption } = await runScript(runtime, store, { after: (committed) => {
            changes.push({ revision: committed.revision, key: { kind: 'conversation', key1: 'char-b', key2: 'b-chat-1' } })
            editFirstRow()
            runtime.markPersistentDataDirty(1)
            // It waits for the pause to end, so the command does not await it.
            if (save === 'a save queued during the command') queued = runtime.flushPendingDataLocally('edit-during-script')
        } })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        await (queued ?? runtime.flushPendingDataLocally('after-held-row-edit'))
        expect(await storedRows(store)).toEqual(EDITED_SCRIPT_ROWS)
        expect(liveRows()).toEqual(EDITED_SCRIPT_ROWS)
        expect(await storedRevision(store)).toBe(reply.revision + 1)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('keeps an edit on its message when a script adds another one with the same ID', async () => {
        const { store, runtime } = await scriptRuntime()
        const { reply, adoption } = await runScript(runtime, store, { rows: [row('m1', 'script copy')], after: () => {
            editFirstRow()
            runtime.markPersistentDataDirty(1)
        } })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        const expected = [['m1', 'edited m1'], ['m2', 'm2 row'], ['m1', 'script copy']]
        expect(liveRows()).toEqual(expected)
        await runtime.flushPendingDataLocally('after-script-copy')
        expect(await storedRows(store)).toEqual(expected)
    })

    it('keeps a message added during the command below the rows of the script', async () => {
        const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime()
        const { reply, adoption } = await runScript(runtime, store, { after: () => {
            liveConversation().message.push(row('added', 'row added during the command'))
            runtime.markPersistentDataDirty(1)
        } })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        const expected = [...SCRIPT_ROWS, ['added', 'row added during the command']]
        expect(liveRows()).toEqual(expected)
        await runtime.flushPendingDataLocally('after-added-row')
        expect(await storedRows(store)).toEqual(expected)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('requires a refresh when the library cannot be read after the commit, and announces the commit after it', async () => {
        const { store, runtime, sync } = await scriptRuntime({ sync: true })
        const continued: DataRevision[] = []
        // Another operation waits for the next refresh under the current storage authority.
        registerCommittedWorkingSetContinuation(runtime.revision, runtime, runtime.getStorageAuthorityEpoch(), () => { continued.push(runtime.revision) })
        const identity = vi.spyOn(store, 'readLibraryIdentity')
        const failure = new Error('Synthetic library identity read failure')
        const { reply, adoption } = await runScript(runtime, store, { after: () => { identity.mockRejectedValue(failure) } })
        expect(adoption).toEqual({ kind: 'refresh-required', error: failure })
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()

        expect(sync.announced).toEqual([])

        identity.mockRestore()
        const continuationErrors: unknown[] = []
        await expect(retryCommittedWorkingSetRefreshWithContinuation(runtime, (error) => continuationErrors.push(error)))
            .resolves.toMatchObject({ projection: 'applied' })
        expect(continued).toEqual([reply.revision])
        expect(continuationErrors).toEqual([])
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
        await vi.waitFor(() => expect(sync.announced).toEqual([[reply.revision, 'edit']]))
    })

    it('adopts a commit under a windowed edit made during the command, and saves the edit onto it', async () => {
        const { store, runtime, sync, saveFailures, backgroundErrors } = await scriptRuntime({ windowed: true, sync: true, announceSaves: true })
        const edit = await openWindowedEdit(runtime)
        const rows = watchDisplayRows(['mood'])
        let result!: Awaited<ReturnType<typeof runScript>>
        try {
            // The edit lands between native's commit and its adoption.
            result = await runScript(runtime, store, { after: () => edit() })
            await vi.waitFor(() => expect(rows.rendered()).toEqual([true]))
        } finally {
            rows.dispose()
        }
        const { reply, adoption } = result
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        expect(await selectedRows(runtime)).toEqual(EDITED_SCRIPT_ROWS)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        expect(sync.announced).toEqual([[reply.revision, 'edit']])
        await runtime.flushPendingDataLocally('after-windowed-edit')
        expect(await storedRows(store)).toEqual(EDITED_SCRIPT_ROWS)
        expect(await storedRevision(store)).toBe(reply.revision + 1)
        expect(sync.announced).toEqual([[reply.revision, 'edit'], [reply.revision + 1, 'edit']])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('saves again when the target changes before the next attempt, then adopts the commit', async () => {
        const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime({ windowed: true })
        const edit = await openWindowedEdit(runtime)
        refuseAdoptions(runtime, 2)
        const note = 'Note another writer committed'
        // After the first retry's save, another writer commits and the target's recency changes, so that attempt is refused as well.
        hookAdoptionRetries(runtime, { inside: async (retry) => {
            if (retry > 0) return
            await store.commit({ expectedRevision: await storedRevision(store),
                unitMutations: [{ type: 'set', key: JSON.stringify(['conversation', 'char-b', 'b-chat-2', 'note']), value: note }] })
            recordRecency(runtime)
        } })
        const { adoption } = await runScript(runtime, store, { after: () => edit() })
        expect(adoption).toMatchObject({ kind: 'adopted' })
        expect(await storedRows(store)).toEqual(EDITED_SCRIPT_ROWS)
        expect(await selectedRows(runtime)).toEqual(EDITED_SCRIPT_ROWS)
        expect((await store.readCharacter('char-b'))!.value.lastInteraction).toBe(1234)
        expect((await store.readConversation('char-b', 'b-chat-2'))!.value.note).toBe(note)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('adopts a commit a refresh between two attempts already loaded, without another refresh', async () => {
        const { store, runtime, sync, saveFailures, backgroundErrors } = await scriptRuntime({ windowed: true, sync: true })
        const adopt = refuseAdoptions(runtime, 1)
        hookAdoptionRetries(runtime, { before: async () => {
            await expect(runtime.refreshActiveWorkingSetFromStore(runtime.revision)).resolves.toMatchObject({ projection: 'applied' })
        } })
        const { adoption } = await runScript(runtime, store, { after: () => recordRecency(runtime) })
        expect(adoption).toEqual({ kind: 'adopted', revision: runtime.revision })
        expect(adopt.mock.calls.length).toBeGreaterThan(1)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        expect(sync.announced).toEqual([[runtime.revision, 'edit']])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('adopts a commit beside a running generation under an edit made during the command', async () => {
        const { store, runtime, native, sync, saveFailures, backgroundErrors } = await scriptRuntime({ windowed: true, sync: true })
        runtime.installNativeGenerationGuard(ticket(), TARGET)
        const edit = await openWindowedEdit(runtime)
        const { reply, adoption } = await runScript(runtime, store, { after: () => edit() })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        expect(await selectedRows(runtime)).toEqual(EDITED_SCRIPT_ROWS)
        await runtime.flushPendingDataLocally('beside-generation')
        expect(await storedRows(store)).toEqual(EDITED_SCRIPT_ROWS)
        expect(runtime.getNativeGenerationGuards()).toMatchObject([{ ...TARGET, state: 'holding', cancelled: false }])

        const revision = await commitNativeRow(store)
        native.proofs.set('1', proofAt(revision))
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        const expected = [...EDITED_SCRIPT_ROWS, ['native-out', 'native reply']]
        expect(await storedRows(store)).toEqual(expected)
        expect(await selectedRows(runtime)).toEqual(expected)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        expect(native.cancels).toEqual([])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        await vi.waitFor(() => expect(sync.announced.at(-1)).toEqual([revision, 'generation-complete']))
        expect(sync.announced[0]).toEqual([reply.revision, 'edit'])
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each(['a held row edit', 'pending recency'] as const)('adopts a commit into a target a generation guards, whose reply then lands with %s', async (pending) => {
        const { store, runtime, native, saveFailures, backgroundErrors } = await scriptRuntime({ windowed: true })
        // The native store maps the baseline the adoption moved onto the history with the reply appended.
        store.rebaseConversationHistory = async () =>
            ({ kind: 'mapped', originalCount: 3, currentCount: 4, spans: [{ originalStart: 0, currentStart: 0, count: 3 }] }) satisfies ConversationHistoryMapping
        await runtime.withPausedPersistentWrites('native-send', async (token) => {
            runtime.installNativeGenerationGuard(ticket(), TARGET, EFFECT_KEYS)
            const { revision } = await store.commit({ expectedRevision: token.revision, unitMutations: [{ type: 'set', key: EFFECT_KEYS[1], value: 1700 }] })
            await runtime.adoptNativeGenerationCommitInQueue(token, proofAt(revision, 'issued', EFFECT_KEYS))
        })
        const { reply, adoption } = await runScript(runtime, store)
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })

        // Made after the adoption, while the generation still runs: the reply is placed on the baseline the adoption moved.
        if (pending === 'a held row edit') (await openWindowedEdit(runtime))()
        else expect(runtime.recordSelectedCharacterLastInteraction(runtime.captureSelectedConversationAuthority()!, 1700, 4321)).toBe(true)
        const flush = pending === 'a held row edit' ? runtime.flushPendingDataLocally('held-after-script') : undefined
        const revision = await commitNativeRow(store)
        native.proofs.set('1', proofAt(revision))
        await expect(runtime.settleNativeGeneration(routeStatus('completed', 'committed', revision))).resolves.toBe('released')
        await (flush ?? runtime.flushPendingDataLocally('recency-after-script'))
        const expected = [['m1', pending === 'a held row edit' ? 'edited m1' : 'm1 row'], ['m2', 'm2 row'], ['script-in', 'script input'], ['native-out', 'native reply']]
        if (pending === 'pending recency') expect((await store.readCharacter('char-b'))!.value.lastInteraction).toBe(4321)
        expect(await storedRows(store)).toEqual(expected)
        expect(await selectedRows(runtime)).toEqual(expected)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('keeps pending recency of a windowed target over the commit and saves it afterwards', async () => {
        const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime({ windowed: true })
        const { reply, adoption } = await runScript(runtime, store, { after: () => recordRecency(runtime) })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        expect(getDatabase().characters[1].lastInteraction).toBe(1234)
        await runtime.flushPendingDataLocally('recency-after-commit')
        expect((await store.readCharacter('char-b'))!.value.lastInteraction).toBe(1234)
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it('keeps edits of other units made before the adoption, and the next save stores them once', async () => {
        const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime()
        const { reply, adoption } = await runScript(runtime, store, { after: () => {
            liveConversation().note = 'Note edited before the adoption'
            liveConversation('b-chat-2').note = 'Other note edited before the adoption'
            runtime.markPersistentDataDirty(1)
        } })
        expect(adoption).toMatchObject({ kind: 'adopted' })
        expect(liveConversation().note).toBe('Note edited before the adoption')
        expect(liveConversation('b-chat-2').note).toBe('Other note edited before the adoption')
        await runtime.flushPendingDataLocally('after-script-with-edits')
        await runtime.flushPendingDataLocally('nothing-left')
        expect(await storedRevision(store)).toBe(reply.revision + 1)
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value).toMatchObject({ note: 'Note edited before the adoption', scriptstate: { $mood: 'bright' } })
        expect((await store.readConversation('char-b', 'b-chat-2'))!.value.note).toBe('Other note edited before the adoption')
        expect(await storedRows(store)).toEqual(SCRIPT_ROWS)
        expect(liveRows()).toEqual(SCRIPT_ROWS)
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each(['another writer committed under it', 'a save ran before the adoption'] as const)(
        'adopts a commit that is not the direct successor of the working set when %s', async (order) => {
            const { store, runtime, saveFailures, backgroundErrors } = await scriptRuntime()
            let call = await scriptCall(runtime, store)
            let committed: NativeScriptCommitted
            const note = 'Note written next to the commit'
            const css = '.synthetic { color: red; }'
            if (order === 'another writer committed under it') {
                // Native built the command on a revision with a received note and setting the working set has not seen.
                const { revision } = await store.commit({ expectedRevision: call.expectedRevision,
                    rootMutations: [{ type: 'set', key: 'customCSS', value: css }],
                    unitMutations: [{ type: 'set', key: JSON.stringify(['conversation', 'char-b', 'b-chat-1', 'note']), value: note }] })
                call = { ...call, expectedRevision: revision }
                committed = await commitScript(store, call)
            } else {
                committed = await commitScript(store, call)
                liveConversation().note = note
                getDatabase().customCSS = css
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingDataLocally('before-script-adoption')
            }
            const head = await storedRevision(store)

            await expect(runtime.withPausedPersistentWrites('script-adoption', (token) => runtime.adoptNativeScriptCommitInQueue(token, { ...call, ...committed })))
                .resolves.toBe(head)
            expect(liveConversation().note).toBe(note)
            expect((await store.readConversation('char-b', 'b-chat-1'))!.value.note).toBe(note)
            expect(getDatabase().customCSS).toBe(css)
            expect((await store.readRoot()).value.customCSS).toBe(css)
            expect(liveRows()).toEqual(SCRIPT_ROWS)
            expect(liveConversation().scriptstate).toEqual({ $mood: 'bright' })
            await runtime.flushPendingDataLocally('after-successor-adoption')
            expect(await storedRevision(store)).toBe(head)
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(saveFailures).toEqual([])
            expect(backgroundErrors).toEqual([])
        })

    it('announces the adopted commit to sync as an edit once and defers its official publication', async () => {
        const { publish, pin } = officialPublisherFake()
        const { store, runtime, sync, backgroundErrors } = await scriptRuntime({ sync: true, officialPublisher: { pin } })

        const { reply } = await runScript(runtime, store)
        expect(sync.announced).toEqual([[reply.revision, 'edit']])
        await vi.waitFor(() => expect(publish).toHaveBeenCalledOnce())
        expect(pin.mock.calls).toEqual([[reply.revision]])
        await runtime.flushPendingDataLocally('after-script-announcement')
        expect(sync.announced).toHaveLength(1)
        expect(sync.drains).toEqual([])
        expect(backgroundErrors).toEqual([])
    })

    it.each([false, true])('adopts a commit while a replacement waits behind the command (windowed=%s)', async (windowed) => {
        const { store, runtime, saveFailures } = await scriptRuntime({ windowed })
        const token = await runtime.capturePersistentMutationToken('replacement')
        let fence: Promise<unknown> | undefined
        const { reply, adoption } = await runScript(runtime, store, { after: () => {
            fence = runtime.acquireDestructiveReplacementFence(token)
            fence.catch(() => {})
        } })
        expect(adoption).toEqual({ kind: 'adopted', revision: reply.revision })
        await expect(fence).rejects.toBeInstanceOf(RevisionConflictError)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        expect(saveFailures).toEqual([])
    })

    it.each([false, true])('requires a refresh when one starts during the command, and announces the commit once it loaded it (windowed=%s)', async (windowed) => {
        const { store, runtime, sync } = await scriptRuntime({ windowed, sync: true })
        let refresh: Promise<CommittedApplyOutcome> | undefined
        const { reply, adoption } = await runScript(runtime, store, { after: () => { refresh = runtime.refreshActiveWorkingSetFromStore(runtime.revision) } })
        expect(adoption).toMatchObject({ kind: 'refresh-required', error: expect.any(PersistentMutationFencedError) })

        await expect(refresh).resolves.toMatchObject({ projection: 'applied' })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(await selectedRows(runtime)).toEqual(SCRIPT_ROWS)
        expect(readVariable(runtime, 'mood')).toBe('bright')
        await vi.waitFor(() => expect(sync.announced).toEqual([[reply.revision, 'edit']]))
        await runtime.flushPendingDataLocally('after-script-refresh')
        // The next save keeps the commit; a windowed refresh's own normalization is all it writes.
        expect(await storedRevision(store)).toBe(reply.revision + (windowed ? 1 : 0))
        expect(await storedRows(store)).toEqual(SCRIPT_ROWS)
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.scriptstate).toEqual({ $mood: 'bright' })
    })

    it.each([false, true])('renders again the rows that read a chat variable the commit changed (windowed=%s)', async (windowed) => {
        const { store, runtime, backgroundErrors } = await scriptRuntime({ windowed })
        liveConversation().scriptstate = { $mood: 'dim', $steady: 'same' }
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('initial-variables')
        await selectedRows(runtime)
        const steady = runtime.getActiveConversationViewportSource()!.snapshot().rowAt(1)!
        const rows = watchDisplayRows(['mood', 'steady', 'added'])
        try {
            const { adoption } = await runScript(runtime, store, { variables: { $mood: 'bright', $steady: 'same', $added: 1 }, rows: [] })
            expect(adoption).toMatchObject({ kind: 'adopted' })
            await vi.waitFor(() => expect(rows.rendered()[0]).toBe(true))
            expect(rows.rendered()).toEqual([true, false, true])
            expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(1)).toBe(steady)
        } finally {
            rows.dispose()
        }
        expect(backgroundErrors).toEqual([])
    })
})
