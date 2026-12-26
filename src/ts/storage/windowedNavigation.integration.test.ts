import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { flushSync } from 'svelte'
import { get } from 'svelte/store'

vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
vi.mock('../process/modules', () => ({ moduleUpdate: vi.fn() }))
vi.mock('../process/scripts', () => ({ resetScriptCache: vi.fn() }))
vi.mock('../../lib/SideBars/Toggles.svelte', () => ({ default: () => {} }))
vi.mock('../../lib/SideBars/ModuleScopeButton.svelte', () => ({ default: () => {} }))

import { characterFormatUpdate } from '../characters'
import { selectedCharID, selIdState } from '../stores.svelte'
import type { Chat, Database, Message, character } from './database.svelte'
import { getDatabase, setDatabaseLite } from './database.svelte'
import { IndexedDbPersistentDataStore } from './indexedDbPersistentDataStore'
import { CONVERSATION_RANGE_MAX_LIMIT } from './persistentDataStore'
import { createPersistentDataRuntime } from './persistentDataRuntime'
import { createProductionStateAdapter } from './persistentDataRuntime.svelte'
import { workingSetResidency } from './workingSetResidency'
import { clearStreamingConversation, setStreamingConversation } from './streamingConversationRegistry'
import { indexSideChatListRows } from '../../lib/SideBars/sideChatListRows'
import { moveAlternateGreeting } from '../../lib/ChatScreens/conversationStartMutations'
import { observePersistentSaveChanges } from './persistentSaveObserver.svelte'
import { cloneConversationMetadata } from './activeConversationSession'

afterEach(() => {
    workingSetResidency.clear()
    workingSetResidency.setEvictionAllowed(true)
    selectedCharID.set(-1)
})

function makeLargeLegacyDatabase(): {
    database: Database
    messages: Message[]
} {
    // One row more than a single range read can return.
    const messages = Array.from({ length: CONVERSATION_RANGE_MAX_LIMIT + 1 }, (_, index) => ({
        role: index % 2 === 0 ? 'user' : 'char',
        data: `synthetic-message-${index}`,
        chatId: `synthetic-id-${index}`,
        time: 1_800_000_000_000 + index,
    })) as Message[]
    const conversation = {
        id: 'legacy-chat',
        name: 'Legacy metadata',
        note: 'Original note',
        message: messages,
        scriptstate: { arbitrary: ['metadata', 7] },
        lastDate: 1_800_000_010_000,
    } as unknown as Chat
    const legacyCharacter = {
        type: 'character',
        chaId: 'legacy-character',
        name: 'Legacy character',
        image: '',
        firstMessage: 'Hello',
        desc: 'Synthetic legacy fixture',
        notes: '',
        chats: [conversation],
        chatFolders: [],
        chatPage: 0,
        viewScreen: 'none',
        bias: [],
        emotionImages: [],
        globalLore: [
            {
                key: 'legacy lore',
                content: '<char> @@@end',
                activationPercent: 25,
            },
        ],
        postHistoryInstructions: 'Migrated instruction',
        replaceGlobalNote: '',
        firstMsgIndex: 7,
        lastInteraction: 1,
        newGenData: {},
        syntheticCharacterField: { preserved: true },
    } as unknown as character
    return {
        database: {
            username: 'Synthetic user',
            botPresets: [],
            plugins: [],
            characters: [legacyCharacter],
        } as unknown as Database,
        messages,
    }
}

function syntheticCharacter(id: string, history: Message[]): character {
    return {
        type: 'character',
        chaId: id,
        name: `Synthetic ${id}`,
        image: '',
        firstMessage: '',
        desc: 'Synthetic description',
        notes: '',
        chats: [{ id: `${id}-chat`, name: 'Synthetic chat', note: '', localLore: [], message: history }],
        chatFolders: [],
        chatPage: 0,
        viewScreen: 'none',
        bias: [],
        emotionImages: [],
        globalLore: [],
    } as unknown as character
}

function syntheticLibrary(type: 'character'): Database {
    const history: Message[] = [{ role: 'char', data: 'Synthetic existing history' }]
    const characters: Database['characters'] = [syntheticCharacter('second-character', structuredClone(history))]
    characters.unshift(syntheticCharacter('edited-owner', history))
    return { streamingDisplayOptimizationMode: 'balanced', characters } as unknown as Database
}

// A fresh module graph gives each boot its own production runtime, stores and coordinator.
async function bootProductionApp(indexedDB: IDBFactory, seed?: Database) {
    vi.resetModules()
    Object.assign(globalThis, { indexedDB, IDBKeyRange })
    const svelte = await import('svelte')
    const stores = await import('../stores.svelte')
    const databaseModule = await import('./database.svelte')
    const runtimeModule = await import('./persistentDataRuntime.svelte')
    const factory = await import('./persistentDataStoreFactory')
    const { bootstrapPersistentDatabase } = await import('./persistentBootstrap')
    const preparation = await import('./databasePreparation')
    const catalog = await import('./workingSetCatalog')
    const { workingSetResidency: residency } = await import('./workingSetResidency')
    const characters = await import('../characters')
    const globalApi = await import('../globalApi.svelte')
    const generation = await import('../process/generationState')
    const { createSelectedConversationOperations } = await import('../selectedConversationOperations')
    const { saveCapturedChatMessage } = await import('../chatMessageUi')
    const mutations = await import('../conversationMutations')
    const { appendDefaultChatInput } = await import('../../lib/ChatScreens/defaultChatInput')
    const { default: Harness } = await import('../../lib/SideBars/BoundCharacterEditorHarness.test.svelte')
    const chatListRows = await import('../../lib/SideBars/sideChatListRows')

    if (seed) {
        const raw = factory.getRawPersistentDataStore()
        await raw.open()
        const database = await preparation.prepareDatabaseForBootstrap(seed)
        await raw.replaceFromDatabase(database, 0)
    }
    // Mirrors bootstrap's local-only persistent working-set installation.
    const runtime = runtimeModule.getPersistentDataRuntime()
    const local = await bootstrapPersistentDatabase({
        store: runtime.store,
        prepareDatabase: preparation.prepareDatabaseForBootstrap,
        prepareRoot: preparation.preparePersistentRootForWorkingSet,
        projectScalableWorkingSet: (input) => catalog.projectCatalogWorkingSet(
            input.root,
            input.characters,
            catalog.createCatalogPresetWorkingSet(input.presetCatalog, input.activePreset),
        ),
    })
    runtimeModule.configurePersistentDataRuntime({
        projectWorkingSet(database, selectedCharacterId, selectedConversationId, activeCharacterIds, forceScalableProjection) {
            if (forceScalableProjection === false) return database
            const projected = catalog.isCatalogPresetWorkingSet(database.botPresets)
                ? database
                : catalog.projectCompleteScalableWorkingSet(
                    database, selectedCharacterId, runtime.revision, activeCharacterIds, selectedConversationId,
                )
            for (const character of projected.characters) {
                if (catalog.isWorkingSetCharacterStub(character)) residency.markCharacterReleased(character.chaId)
                else residency.reconcileConversationResidency(character)
            }
            return projected
        },
    })
    residency.clear()
    for (const character of local.database.characters) {
        if (catalog.isWorkingSetCharacterStub(character)) residency.markCharacterReleased(character.chaId)
    }
    databaseModule.setDatabase(local.database)
    await runtimeModule.initializeActiveWorkingSet(databaseModule.getDatabase())
    stores.selectedCharID.set(-1)
    await globalApi.saveDb()
    return {
        svelte, stores, runtime, characters, generation, mutations, residency, Harness, chatListRows,
        getCatalogConversationCount: catalog.getCatalogConversationCount,
        getDatabase: databaseModule.getDatabase,
        localSaveFailure: runtimeModule.persistentLocalSaveFailure,
        appendDefaultChatInput, saveCapturedChatMessage, createSelectedConversationOperations,
    }
}

type ProductionApp = Awaited<ReturnType<typeof bootProductionApp>>

const ownerId = 'edited-owner'
const selectedId = ownerId + '-chat'

function storedHistory(): Message[] {
    return Array.from({ length: 260 }, (_, index) => ({
        role: index % 2 === 0 ? 'user' : 'char', data: `Synthetic message ${index}`, chatId: `row-${index}`,
    }))
}

async function openWindowedWriters(indexedDB: IDBFactory, history: Message[]) {
    const library = syntheticLibrary('character')
    library.characters[0].chats[0].message = history
    library.characters[0].chats.push(syntheticCharacter('sibling', []).chats[0])
    const app = await bootProductionApp(indexedDB, library)
    expect(await app.characters.changeChar(0)).toBe(true)
    expect(app.runtime.getSelectedConversationMode()).toBe('windowed')
    await app.runtime.flushPendingData('settle-selection')
    const reopen = async () => {
        const connection = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        await connection.open()
        return connection
    }
    const other = await reopen()
    const splice = async (start: number, deleteCount: number, messages: Message[]) => {
        const { revision } = await other.readRoot()
        return other.commit({ expectedRevision: revision, conversations: [
            { type: 'replace-range', characterId: ownerId, conversationId: selectedId, start, deleteCount, messages },
        ] })
    }
    const window = (start: number, messages: Message[]) => {
        const target = app.runtime.captureSelectedConversationTarget()!
        const shell = app.getDatabase().characters[0].chats[0]
        const chat = { ...cloneConversationMetadata(shell), message: structuredClone(messages) } as Chat
        const controller = app.runtime.captureWindowedConversationMutationController(target, chat, start)
        expect(controller).not.toBeNull()
        return controller!
    }
    const saveFailures: unknown[] = []
    const unsubscribe = app.localSaveFailure.subscribe(failure => { if (failure !== null) saveFailures.push(failure) })
    return { app, other, reopen, splice, window, history, saveFailures, unsubscribe }
}

async function withWindowedWriters(
    run: (fixture: Awaited<ReturnType<typeof openWindowedWriters>>) => Promise<void>,
    history = storedHistory(),
) {
    const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
    try {
        const fixture = await openWindowedWriters(new IDBFactory(), history)
        try { await run(fixture) } finally { fixture.unsubscribe() }
    } finally {
        Object.assign(globalThis, previousGlobals)
    }
}

function settleWithin<T>(promise: Promise<T>, label: string, trace: unknown[]): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    return Promise.race([
        promise,
        new Promise<never>((_, reject) => {
            timer = setTimeout(() => reject(new Error(`${label} did not settle: ${JSON.stringify(trace)}`)), 5000)
        }),
    ]).finally(() => clearTimeout(timer))
}

function selectedConversationOperations(app: ProductionApp) {
    const { runtime, stores } = app
    return app.createSelectedConversationOperations({
        captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
        acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
        captureCurrent: () => {
            const character = stores.DBState.db.characters[get(stores.selectedCharID)]
            const conversation = character?.chats[character.chatPage]
            return character && conversation ? { character, conversation } : null
        },
        getCurrentSession: () => runtime.getActiveConversationSession(),
        getCurrentViewportSource: () => runtime.getActiveConversationViewportSource(),
    })
}

// DefaultChatScreen's send path up to the provider. The provider stand-in returns an
// ordinary failed result, so no response is applied or acknowledged.
async function sendUserTurnWithFailedProvider(app: ProductionApp, input: string): Promise<boolean | null> {
    const { runtime, stores, generation, mutations } = app
    if (get(generation.doingChat)) return null
    return selectedConversationOperations(app).withCompleteSelectedConversation('send-message', async (context) => {
        const requireTarget = () => {
            const authority = context.requireCurrent()
            return mutations.captureConversationMutationTarget(
                authority.character, authority.conversation, authority.session,
            )
        }
        const target = requireTarget()
        const createMessage = (data: string): Message => ({ role: 'user', data, time: Date.now(), name: null })
        if (target.character.type === 'character') {
            const appended = await app.appendDefaultChatInput({
                target,
                recaptureTarget: requireTarget,
                runInputTrigger: async () => null,
                processInput: async () => input,
                isTargetCurrent: (candidate) => {
                    context.requireCurrent()
                    const character = stores.DBState.db.characters[get(stores.selectedCharID)]
                    return mutations.isConversationMutationTargetCurrent(
                        candidate, character, character?.chats[character.chatPage], runtime.getActiveConversationSession(),
                    )
                },
                createMessage,
            })
            context.requireCurrent()
            if (!appended) return false
        } else {
            mutations.appendConversationMessage(target, createMessage(input))
        }
        await new Promise((resolve) => setTimeout(resolve, 10))
        context.requireCurrent()
        const reservation = generation.reserveGeneration()
        if (!reservation) return false
        let lease: Awaited<ReturnType<typeof runtime.acquireCompleteConversation>> | null = null
        try {
            const selection = runtime.captureSelectedConversationTarget()
            if (selection) lease = await runtime.acquireCompleteConversation('generation', selection)
            await Promise.resolve()
            return false
        } finally {
            lease?.release()
            reservation.release({ preserveBusy: false })
            generation.doingChat.set(false)
        }
    })
}

describe('windowed navigation integration', () => {
    it.each([
        ['character', 'immediate'],
        ['character', 'autosave'],
        ['character', 'failed-request'],
        ['character', 'failed-request-closed-editor'],
    ] as const)('keeps %s edits from the bound editor through %s production navigation and reboot', async (type, timing) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const ownerId = 'edited-owner'
        const conversationId = `${ownerId}-chat`
        const typedName = '수정 🙂'
        const typedDescription = 'Synthetic edited description'
        const editedHistory = 'Synthetic edited history'
        const userTurn = 'Synthetic user turn'
        const trace: unknown[] = []
        const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
        const target = document.createElement('div')
        document.body.append(target)
        let editor: ReturnType<ProductionApp['svelte']['mount']> | null = null
        let app: ProductionApp | null = null
        const reader = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        try {
            app = await bootProductionApp(indexedDB, syntheticLibrary(type))
            const { svelte, stores, runtime, characters } = app
            const commit = runtime.store.commit.bind(runtime.store)
            vi.spyOn(runtime.store, 'commit').mockImplementation(async (request) => {
                const entry: Record<string, unknown> = {
                    stage: 'commit',
                    expected: request.expectedRevision,
                    keys: Object.keys(request).filter((key) => key !== 'expectedRevision').sort(),
                }
                trace.push(entry)
                try {
                    const result = await commit(request)
                    entry.revision = result.revision
                    return result
                } catch (error) {
                    entry.error = error instanceof Error ? error.name : typeof error
                    throw error
                }
            })
            let dirtyMarks = 0
            const markDirty = runtime.markPersistentDataDirty.bind(runtime)
            vi.spyOn(runtime, 'markPersistentDataDirty').mockImplementation((bytes) => {
                dirtyMarks++
                markDirty(bytes)
            })
            const activate = runtime.activateCharacter.bind(runtime)
            vi.spyOn(runtime, 'activateCharacter').mockImplementation(async (id, options) => {
                const result = await activate(id, options)
                trace.push({ stage: 'activate', id, result, revision: runtime.revision, dirtyMarks })
                return result
            })
            const navigate = (id: string) => settleWithin(
                characters.changeChar(stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === id)),
                `changeChar(${id})`,
                trace,
            )
            const selected = () => stores.DBState.db.characters[get(stores.selectedCharID)]
            const readEditor = () => ({
                name: target.querySelector('input'),
                description: target.querySelector('textarea'),
            })

            editor = svelte.mount(app.Harness, { target })
            svelte.flushSync()
            expect(stores.DBState.db).toBe(app.getDatabase())
            expect(await navigate(ownerId), JSON.stringify(trace)).toBe(true)
            const inputs = await vi.waitFor(() => {
                const found = readEditor()
                expect(found.name).not.toBeNull()
                return found
            })
            const beforeEdit = dirtyMarks
            inputs.name!.value = typedName
            inputs.name!.dispatchEvent(new Event('input', { bubbles: true }))
            if (inputs.description) {
                inputs.description.value = typedDescription
                inputs.description.dispatchEvent(new Event('input', { bubbles: true }))
            }
            await svelte.tick()
            trace.push({
                stage: 'edited',
                selected: selected()?.chaId,
                nameEqual: selected()?.name === typedName,
                selectedTargetIsOwner: runtime.captureSelectedConversationTarget()?.characterId === ownerId,
                dirtyMarksSinceEdit: dirtyMarks - beforeEdit,
            })
            expect(selected()?.name).toBe(typedName)
            expect(dirtyMarks).toBeGreaterThan(beforeEdit)

            const operations = selectedConversationOperations(app)
            const acquired = await operations.acquireCompleteMessageTarget(0, 'edit-message')
            expect(acquired).not.toBeNull()
            try {
                const context = {
                    captureCurrent: () => {
                        const character = selected()
                        const conversation = character?.chats[character.chatPage]
                        return character && conversation ? { character, conversation } : null
                    },
                    getCurrentSession: () => runtime.getActiveConversationSession(),
                }
                expect(app.saveCapturedChatMessage(acquired!.target, context, editedHistory).saved).toBe(true)
            } finally {
                acquired!.release()
            }

            if (timing === 'failed-request-closed-editor') {
                await svelte.unmount(editor)
                editor = null
            }
            if (timing.startsWith('failed-request')) {
                expect(await settleWithin(sendUserTurnWithFailedProvider(app, userTurn), 'send', trace)).toBe(false)
                expect(get(app.generation.doingChat)).toBe(false)
                const session = runtime.getActiveConversationSession()
                trace.push({
                    stage: 'request-failed',
                    mode: runtime.getSelectedConversationMode(),
                    messages: session?.totalMessages,
                    version: session?.version,
                    persistedVersion: session?.persistedVersion,
                })
            }
            await reader.open()
            if (timing === 'autosave') {
                await vi.waitFor(async () => {
                    expect((await reader.readCharacter(ownerId))?.value.name).toBe(typedName)
                    expect((await reader.readConversation(ownerId, conversationId))?.value.message[0].data)
                        .toBe(editedHistory)
                }, { timeout: 3000 })
            }

            expect(await navigate('second-character'), JSON.stringify(trace)).toBe(true)
            expect(selected()?.chaId).toBe('second-character')
            expect(await navigate(ownerId), JSON.stringify(trace)).toBe(true)
            expect(selected()?.name).toBe(typedName)
            if (editor) await vi.waitFor(() => expect(readEditor().name?.value).toBe(typedName))
            const expectedMessages = [
                editedHistory,
                ...(timing.startsWith('failed-request') ? [userTurn] : []),
            ]
            if (editor) {
                const session = runtime.getActiveConversationSession()
                expect(session?.readRange(0, 8).messages.map((message) => message.data)).toEqual(expectedMessages)
            }
            // changeChar retries once after an observer invalidation; a second refusal is a lost click.
            const activations = trace.filter((entry): entry is { stage: 'activate', id: string, result: boolean } =>
                (entry as { stage?: string }).stage === 'activate')
            activations.forEach((entry, index) => {
                if (!entry.result) {
                    expect(activations[index + 1], JSON.stringify(trace)).toMatchObject({ id: entry.id, result: true })
                }
            })
            expect(consoleError.mock.calls.map((args) => args.map((value) =>
                value instanceof Error ? `${value.name}: ${value.message}` : String(value).slice(0, 200))),
            JSON.stringify(trace)).toEqual([])

            const persistedCharacter = await reader.readCharacter(ownerId)
            expect(persistedCharacter?.value.name).toBe(typedName)
            if (type === 'character') expect(persistedCharacter?.value).toMatchObject({ desc: typedDescription })
            expect((await reader.readConversation(ownerId, conversationId))?.value.message.map((message) => message.data))
                .toEqual(expectedMessages)
            expect((await reader.readRoot()).revision).toBe(runtime.revision)
            if (editor) await svelte.unmount(editor)
            editor = null

            // Module reset cannot stop this instance's debounce timer as a process exit would,
            // so run the production exit drain before another instance opens the same store.
            await runtime.flushPendingData('exit')
            expect((await reader.readRoot()).revision).toBe(runtime.revision)
            const rebooted = await bootProductionApp(indexedDB)
            app = rebooted
            expect(await settleWithin(rebooted.characters.changeChar(
                rebooted.stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === ownerId),
            ), 'reboot changeChar', trace)).toBe(true)
            const reopened = rebooted.stores.DBState.db.characters[get(rebooted.stores.selectedCharID)]
            expect(reopened?.name).toBe(typedName)
            const lease = await rebooted.runtime.acquireCompleteConversation('reboot-check')
            try {
                expect(lease.session.readRange(0, 8).messages.map((message) => message.data)).toEqual(expectedMessages)
            } finally {
                lease.release()
            }
            await rebooted.runtime.flushPendingData('exit')
            expect(consoleError.mock.calls.length, JSON.stringify(trace)).toBe(0)
        } finally {
            if (editor && app) await app.svelte.unmount(editor)
            target.remove()
            consoleError.mockRestore()
            Object.assign(globalThis, previousGlobals)
        }
    })

    it.each(['immediate', 'autosave'])('preserves cold-selection editor changes and a user-only turn through %s navigation', async (timing) => {
        const indexedDB = new IDBFactory()
        const databaseName = `cold-selection-${timing}`
        const store = new IndexedDbPersistentDataStore(databaseName, indexedDB, IDBKeyRange)
        await store.open()
        const { database } = makeLargeLegacyDatabase()
        const first = database.characters[0] as character
        first.chats[0].message = [{ role: 'char', data: 'Synthetic existing history' }]
        const second = structuredClone(first)
        second.chaId = 'second-character'
        second.chats[0].id = 'second-chat'
        database.characters.push(second)
        await store.replaceFromDatabase(database)
        setDatabaseLite(structuredClone(database))
        selectedCharID.set(-1)
        const state = createProductionStateAdapter()
        expect(state.canonicalCapture!.character()).toBeNull()
        const runtime = createPersistentDataRuntime({ store, state, prepareDatabase: async (value) => value })
        await runtime.initializeActiveWorkingSet(getDatabase())
        const navigate = async (id: string) => {
            const expectedGeneration = runtime.getNavigationGeneration() + 1
            if (await runtime.activateCharacter(id)) return true
            if (runtime.getNavigationGeneration() !== expectedGeneration) return false
            // Match changeChar's single retry after observer invalidation.
            return runtime.activateCharacter(id)
        }
        const dispose = observePersistentSaveChanges({
            readDatabase: getDatabase,
            readSelectedCharacter: () => getDatabase().characters[selIdState.selId] ?? null,
            markDirty: (bytes) => runtime.markPersistentDataDirty(bytes),
        })
        try {
            flushSync()
            expect(await navigate(first.chaId)).toBe(true)
            const lease = await runtime.acquireCompleteConversation('synthetic-bound-editor')
            try {
                const live = getDatabase().characters[selIdState.selId] as character
                live.name = '수정 🙂'
                live.desc = 'Synthetic edited description'
                live.chats[0].note = 'Synthetic edited note'
                lease.session.append({ role: 'user', data: 'Synthetic user-only turn' })
                flushSync()
                if (timing === 'autosave') {
                    await vi.waitFor(async () => {
                        expect((await store.readCharacter(first.chaId))?.value.name).toBe('수정 🙂')
                        expect((await store.readConversation(first.chaId, 'legacy-chat'))?.value.message).toHaveLength(2)
                    }, { timeout: 3000 })
                }
            } finally {
                lease.release()
            }
            expect(await navigate(second.chaId)).toBe(true)
            expect(await navigate(first.chaId)).toBe(true)
            expect(getDatabase().characters[selIdState.selId].name).toBe('수정 🙂')
            const reopened = new IndexedDbPersistentDataStore(databaseName, indexedDB, IDBKeyRange)
            await reopened.open()
            expect((await reopened.readCharacter(first.chaId))?.value).toMatchObject({
                name: '수정 🙂', desc: 'Synthetic edited description',
            })
            expect((await reopened.readConversation(first.chaId, 'legacy-chat'))?.value).toMatchObject({
                note: 'Synthetic edited note',
                message: [
                    { role: 'char', data: 'Synthetic existing history' },
                    { role: 'user', data: 'Synthetic user-only turn' },
                ],
            })
        } finally {
            dispose()
        }
    })

    it.each<{folders: character['chatFolders'] | undefined}>([{folders: undefined}, {folders: []}, {folders: [{id: 'folder', name: 'Folder', folded: false}]}])(
        'projects ordinary empty conversation folders into the windowed compatibility view ($folders)', async ({folders}) => {
            const database = syntheticLibrary('character')
            const owner = database.characters[0]
            if (folders === undefined) delete (owner as Partial<character>).chatFolders
            else owner.chatFolders = folders
            const store = new IndexedDbPersistentDataStore(`received-folder-view-${JSON.stringify(folders)}`, new IDBFactory(), IDBKeyRange)
            await store.open()
            const {revision} = await store.replaceFromDatabase(database)
            setDatabaseLite(structuredClone(database))
            selectedCharID.set(-1)
            workingSetResidency.setEvictionAllowed(true)
            const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
            await runtime.initializeActiveWorkingSet(getDatabase())
            const commit = vi.spyOn(store, 'commit')
            expect(await runtime.activateCharacter(owner.chaId)).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            const live = getDatabase().characters[0]
            expect(live.chatFolders).toEqual(folders ?? [])
            expect(indexSideChatListRows(live.chats, live.chatFolders).folders).toHaveLength(folders?.length ?? 0)
            await runtime.flushPendingDataLocally('received-folder-view-no-op')
            expect(commit).not.toHaveBeenCalled()
            expect((await store.readRoot()).revision).toBe(revision)
            const stored = (await store.readCharacter(owner.chaId))!.value
            if (folders === undefined) expect(Object.hasOwn(stored, 'chatFolders')).toBe(false)
            else expect(stored.chatFolders).toEqual(folders)
            const target = runtime.captureSelectedConversationTarget()!
            const added = {id: 'added-folder', name: 'Added folder', folded: false}
            expect(runtime.editWindowedChatList(target, (candidate) => {
                candidate.chatFolders.push(added)
                return null
            }).kind).toBe('applied')
            await runtime.flushPendingDataLocally('explicit-folder-edit')
            expect(commit).toHaveBeenCalledOnce()
            expect((await store.readCharacter(owner.chaId))!.value.chatFolders).toEqual([...(folders ?? []), added])
        },
    )

    it.each(['lorebook entry without text fields', 'saved streaming flag'] as const)(
        'opens a character whose selected chat has no first message index and a %s', async (state) => {
            await withWindowedWriters(async ({ app, reopen, saveFailures }) => {
                const { runtime, characters } = app
                const { chaId } = app.getDatabase().characters[1]
                const chatId = (await runtime.store.queryConversations({ characterId: chaId, order: 'configured', limit: 1 })).items[0].id
                const field = (name: string) => JSON.stringify(['conversation', chaId, chatId, name])
                const entry = { key: 'word', content: 'Lore', mode: 'normal' }
                await runtime.commitPersistentUnitIntent('plugin-setCharacter', [
                    { key: field('fmIndex'), type: 'delete' },
                    state === 'saved streaming flag'
                        ? { key: field('isStreaming'), type: 'set', value: true }
                        : { key: field('localLore'), type: 'set', value: [entry] },
                ], [], [])

                expect(await characters.changeChar(1)).toBe(true)
                expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: chaId, conversationId: chatId })
                expect(runtime.getSelectedConversationMode()).toBe('windowed')
                expect(app.getDatabase().characters[1].chats[0].isStreaming ?? false).toBe(false)
                expect(app.getDatabase().characters[1].chats[0].fmIndex).toBe(-1)
                await runtime.flushPendingDataLocally('opened-incomplete-chat')
                expect(saveFailures).toEqual([])
                const stored = (await (await reopen()).readConversationMetadata(chaId, chatId))!.value.conversation
                // The shown index is only a default, while the entry was changed to be readable.
                expect(stored).not.toHaveProperty('fmIndex')
                expect(stored).toMatchObject(state === 'saved streaming flag'
                    ? { isStreaming: true }
                    : { localLore: [{ ...entry, secondkey: '', comment: '' }] })
            })
        },
    )

    it('starts a chat after a lorebook entry without text fields reached the open character', async () => {
        await withWindowedWriters(async ({ app, reopen, saveFailures }) => {
            const { runtime, characters } = app
            const entry = { key: 'word', content: 'Lore', mode: 'normal' }
            await runtime.commitPersistentUnitIntent('plugin-setCharacter', [
                { key: JSON.stringify(['character', ownerId, 'globalLore']), type: 'set', value: [entry] },
            ], [], [])
            const owner = app.getDatabase().characters[0]
            const chats = owner.chats.length

            expect(await characters.addNewChat(owner)).toBe(true)
            await runtime.flushPendingDataLocally('new-chat-after-bare-lore')
            expect(saveFailures).toEqual([])
            const reader = await reopen()
            expect((await reader.queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })).items).toHaveLength(chats + 1)
            expect((await reader.readCharacter(ownerId))!.value.globalLore).toEqual([{ ...entry, secondkey: '', comment: '' }])
        })
    })

    it.each([null, {invalid: true}])('rejects a non-array folder projection without defaulting it (%j)', async (folders) => {
        const database = syntheticLibrary('character')
        database.characters[0].chatFolders = folders as unknown as character['chatFolders']
        const store = new IndexedDbPersistentDataStore(`invalid-folder-view-${JSON.stringify(folders)}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(database)
        setDatabaseLite(structuredClone(database))
        selectedCharID.set(-1)
        workingSetResidency.setEvictionAllowed(true)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const commit = vi.spyOn(store, 'commit')
        await expect(runtime.activateCharacter(database.characters[0].chaId)).rejects.toThrow('returned invalid conversation folders')
        expect(commit).not.toHaveBeenCalled()
        expect((await store.readCharacter(database.characters[0].chaId))!.value.chatFolders).toEqual(folders)
    })

    it.each([false, true])('takes the streaming state of a saved conversation from running generations only (running: %s)', async (running) => {
        // A checkpoint saves the streaming flag, but a later document has no generation behind it.
        const database = syntheticLibrary('character')
        const owner = database.characters[0]
        const conversationId = owner.chats[0].id!
        Object.assign(owner.chats[0], { isStreaming: true, activeStreamingDisplayOptimizationMode: 'balanced' })
        const store = new IndexedDbPersistentDataStore(`recovered-streaming-${running}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(database)
        const live = structuredClone(database)
        delete live.characters[0].chats[0].isStreaming
        delete live.characters[0].chats[0].activeStreamingDisplayOptimizationMode
        setDatabaseLite(live)
        selectedCharID.set(-1)
        workingSetResidency.setEvictionAllowed(true)
        if (running) setStreamingConversation(conversationId, 'balanced')
        try {
            const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
            await runtime.initializeActiveWorkingSet(getDatabase())
            const expectStreaming = () => {
                const chat = getDatabase().characters[0].chats[0]
                expect(chat.isStreaming ?? false).toBe(running)
                expect(chat.activeStreamingDisplayOptimizationMode).toBe(running ? 'balanced' : undefined)
            }
            expect(await runtime.activateCharacter(owner.chaId)).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expectStreaming()
            const lease = await runtime.acquireCompleteConversation('recovered-streaming', runtime.captureSelectedConversationTarget())
            try {
                expect(runtime.getSelectedConversationMode()).toBe('complete')
                expectStreaming()
            } finally {
                lease.release()
            }
        } finally {
            clearStreamingConversation(conversationId)
        }
    })

    it.each([false, true, 'alternate', 'original'] as const)('normalizes through the production Svelte adapter and survives immediate promotion and restart (edit before save=%s)', async (edit) => {
        const indexedDB = new IDBFactory()
        const databaseName = 'windowed-navigation-normalize-promote-restart'
        const store = new IndexedDbPersistentDataStore(
            databaseName,
            indexedDB,
            IDBKeyRange,
        )
        await store.open()
        const { database, messages } = makeLargeLegacyDatabase()
        if (edit) (database.characters[0] as character).ttsMode = 'openai'
        const firstMsgIndex = edit === 'alternate' ? -1 : edit === 'original' ? 0 : 7
        const expectedGreeting = edit === 'alternate' ? 0 : edit === 'original' ? -1 : 7
        if (typeof edit === 'string') {
            const owner = database.characters[0] as character
            owner.firstMsgIndex = firstMsgIndex
            owner.alternateGreetings = ['Alternate greeting']
        }
        const imported = await store.replaceFromDatabase(database)

        setDatabaseLite(structuredClone(database))
        selectedCharID.set(0)
        workingSetResidency.setEvictionAllowed(false)
        const runtime = createPersistentDataRuntime({
            store,
            state: createProductionStateAdapter(),
            prepareDatabase: async (value) => value,
        })
        await runtime.initializeActiveWorkingSet(getDatabase())
        workingSetResidency.setEvictionAllowed(true)

        const readConversation = vi.spyOn(store, 'readConversation')
        expect(
            await runtime.activateCharacter('legacy-character', {
                normalize: (candidate) =>
                    characterFormatUpdate(candidate, {
                        updateInteraction: true,
                    }),
            }),
        ).toBe(true)

        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        expect(readConversation).not.toHaveBeenCalled()
        const windowedCharacter = getDatabase().characters[0] as character
        const windowedConversation = windowedCharacter.chats[0]
        expect(windowedCharacter).toMatchObject({
            chaId: 'legacy-character',
            postHistoryInstructions: null,
            firstMsgIndex,
            syntheticCharacterField: { preserved: true },
        })
        expect(windowedCharacter.lastInteraction).toBeGreaterThan(1)
        expect(windowedCharacter.globalLore[0]).toMatchObject({
            bookVersion: 2,
            activationPercent: null,
            content: '@@probability 25\n{{char}} @@depth 0',
        })
        expect(windowedConversation).toMatchObject({
            id: 'legacy-chat',
            note: 'Original note\nMigrated instruction',
            fmIndex: firstMsgIndex,
            localLore: [],
            scriptstate: { arbitrary: ['metadata', 7] },
        })

        if (edit) {
            windowedCharacter.oaiTTSConfig = { enabled: false, format: 'mp3' }
            windowedCharacter.desc = 'Edited during activation'
            windowedCharacter.backgroundHTML = '<p>Edited background</p>'
            windowedCharacter.largePortrait = true
            windowedCharacter.globalLore[0].content = 'Edited global entry'
            windowedConversation.localLore.push({ ...windowedCharacter.globalLore[0], content: 'Selected chat entry' })
            windowedConversation.note += '\nAuthor edit'
            if (typeof edit === 'string') {
                const chat = { ...cloneConversationMetadata(windowedConversation), message: [] } as unknown as Chat
                const controller = runtime.captureWindowedConversationMutationController(
                    runtime.captureSelectedConversationTarget()!, chat, messages.length,
                )!
                try {
                    moveAlternateGreeting(chat, null, windowedCharacter.alternateGreetings.length, 1)
                    expect(controller.applyRange(0, 0, [], 'update-metadata')).toBe(true)
                } finally {
                    controller.release()
                }
                expect(windowedConversation.fmIndex).toBe(expectedGreeting)
            }
            runtime.markPersistentDataDirty(1)
            // A repeated metadata prefix may reopen the same revision without another commit.
            const acquire = store.acquireRevision.bind(store)
            let attempts = 0
            const leases = vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
                if (++attempts > 16) throw new Error('Windowed activation did not settle')
                return acquire(revision)
            })
            try {
                await expect(runtime.flushPendingDataLocally('edit-before-activation-save')).resolves.toBeUndefined()
            } finally {
                leases.mockRestore()
            }
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(readConversation).not.toHaveBeenCalled()
        }

        const target = runtime.captureSelectedConversationTarget()
        expect(target).not.toBeNull()
        const completeLease = await runtime.acquireCompleteConversation(
            'integration-immediate-promotion',
            target,
        )
        try {
            expect(runtime.getSelectedConversationMode()).toBe('complete')
            expect(readConversation).toHaveBeenCalledTimes(1)
            expect(completeLease.session.totalMessages).toBe(messages.length)
            expect(completeLease.session.readRange(0, 128).messages).toEqual(
                messages.slice(0, 128),
            )
            expect(completeLease.session.readLatest(128).messages).toEqual(
                messages.slice(-128),
            )

            const reopened = new IndexedDbPersistentDataStore(
                databaseName,
                indexedDB,
                IDBKeyRange,
            )
            await reopened.open()
            const detail = await reopened.readCharacter('legacy-character')
            const persisted = await reopened.readConversation(
                'legacy-character',
                'legacy-chat',
            )
            expect(detail).toMatchObject({
                revision: imported.revision + 1,
                value: {
                    ...(edit ? {
                        oaiTTSConfig: { enabled: false, format: 'mp3' },
                        backgroundHTML: '<p>Edited background</p>', largePortrait: true,
                    } : {}),
                    desc: edit ? 'Edited during activation' : 'Synthetic legacy fixture',
                    globalLore: [{ content: edit ? 'Edited global entry' : '@@probability 25\n{{char}} @@depth 0' }],
                    postHistoryInstructions: null,
                    firstMsgIndex,
                    syntheticCharacterField: { preserved: true },
                },
            })
            expect(persisted).toMatchObject({
                revision: imported.revision + 1,
                value: {
                    note: edit ? 'Original note\nMigrated instruction\nAuthor edit' : 'Original note\nMigrated instruction',
                    ...(typeof edit === 'string' ? { fmIndex: expectedGreeting } : {}),
                    ...(edit ? { localLore: [{ content: 'Selected chat entry' }] } : {}),
                    scriptstate: { arbitrary: ['metadata', 7] },
                },
            })
            if (!edit) expect(persisted?.value).not.toHaveProperty('localLore')
            // The character still holds the greeting the chat shows.
            if (typeof edit !== 'string') expect(persisted?.value).not.toHaveProperty('fmIndex')
            expect(persisted?.value.message).toEqual(messages)
            expect(
                persisted?.value.note.match(/Migrated instruction/g),
            ).toHaveLength(1)
        } finally {
            completeLease.release()
        }
    })

    // Server sync pulls when a conversation opens and applies the page under paused writes,
    // so the receive reaches the coordinator queue while the bound editor promotes the chat.
    it.each([
        ['a sync receive is queued', async (app: ProductionApp) => {
            await app.runtime.withPausedPersistentWrites('lww-receive', () => new Promise((resolve) => setTimeout(resolve, 20)))
        }],
        ['a save moves the revision', async (app: ProductionApp) => {
            app.stores.DBState.db.username = 'Synthetic renamed user'
            app.runtime.markPersistentDataDirty(1)
        }],
    ] as const)('loads the bound editor for the next character when %s during its promotion', async (_name, interrupt) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const target = document.createElement('div')
        document.body.append(target)
        let editor: ReturnType<ProductionApp['svelte']['mount']> | null = null
        let app: ProductionApp | null = null
        const trace: unknown[] = []
        try {
            app = await bootProductionApp(indexedDB, syntheticLibrary('character'))
            const { svelte, stores, runtime, characters } = app
            const navigate = (id: string) => settleWithin(
                characters.changeChar(stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === id)),
                `changeChar(${id})`,
                trace,
            )
            editor = svelte.mount(app.Harness, { target })
            svelte.flushSync()
            expect(await navigate('edited-owner')).toBe(true)
            await vi.waitFor(() => expect(target.querySelector('input')?.value).toBe('Synthetic edited-owner'))

            const acquire = runtime.acquireCompleteConversation.bind(runtime)
            vi.spyOn(runtime, 'acquireCompleteConversation').mockImplementation(async (reason, selection) => {
                try {
                    return await acquire(reason, selection)
                } catch (error) {
                    trace.push({ stage: 'acquire-failed', reason, error: error instanceof Error ? error.message : String(error) })
                    throw error
                }
            })
            const read = runtime.store.readConversation.bind(runtime.store)
            let interrupted: Promise<void> | null = null
            vi.spyOn(runtime.store, 'readConversation').mockImplementation(async (characterId, conversationId) => {
                const value = await read(characterId, conversationId)
                if (characterId === 'second-character' && !interrupted) interrupted = interrupt(app!)
                return value
            })
            expect(await navigate('second-character')).toBe(true)
            await vi.waitFor(() => expect(target.querySelector('input')?.value).toBe('Synthetic second-character'))
            await interrupted
            expect(target.querySelector('[role="alert"]'), JSON.stringify(trace)).toBeNull()
            expect(trace).toEqual([])
            expect(runtime.captureSelectedConversationTarget()?.characterId).toBe('second-character')
            expect(runtime.getSelectedConversationMode()).toBe('complete')
        } finally {
            if (editor && app) await app.svelte.unmount(editor)
            target.remove()
            Object.assign(globalThis, previousGlobals)
        }
    })

    // A tap on another character fences the open promotion seconds before that character
    // publishes on a phone. A fence can also end without moving the selection.
    it.each([
        ['another character is selected', 'edited-owner'],
        ['a navigation fence keeps the selection', 'second-character'],
    ] as const)('never shows the bound editor failure when %s during its promotion', async (_name, expected) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const target = document.createElement('div')
        document.body.append(target)
        let editor: ReturnType<ProductionApp['svelte']['mount']> | null = null
        let app: ProductionApp | null = null
        const trace: unknown[] = []
        const painted: string[] = []
        const collect = (records: MutationRecord[]) => {
            for (const record of records) {
                for (const node of record.addedNodes) {
                    if (!(node instanceof Element)) continue
                    const alert = node.matches('[role="alert"]') ? node : node.querySelector('[role="alert"]')
                    if (alert) painted.push(alert.textContent ?? '')
                }
            }
        }
        const observer = new MutationObserver(collect)
        try {
            app = await bootProductionApp(indexedDB, syntheticLibrary('character'))
            const { svelte, stores, runtime, characters } = app
            const navigate = (id: string) => settleWithin(
                characters.changeChar(stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === id)),
                `changeChar(${id})`,
                trace,
            )
            editor = svelte.mount(app.Harness, { target })
            svelte.flushSync()
            expect(await navigate('edited-owner')).toBe(true)
            await vi.waitFor(() => expect(target.querySelector('input')?.value).toBe('Synthetic edited-owner'))
            observer.observe(target, { childList: true, subtree: true })

            let refusalSeen!: () => void
            const refused = new Promise<void>((resolve) => { refusalSeen = resolve })
            const acquire = runtime.acquireCompleteConversation.bind(runtime)
            vi.spyOn(runtime, 'acquireCompleteConversation').mockImplementation(async (reason, selection) => {
                try {
                    return await acquire(reason, selection)
                } catch (error) {
                    const name = error instanceof Error ? error.name : String(error)
                    trace.push({ stage: 'acquire-failed', reason, characterId: selection?.characterId, error: name })
                    refusalSeen()
                    throw error
                }
            })
            let interrupted = false
            let overlapping: Promise<boolean> | null = null
            const laterReads: string[] = []
            const readConversation = runtime.store.readConversation.bind(runtime.store)
            vi.spyOn(runtime.store, 'readConversation').mockImplementation(async (characterId, conversationId) => {
                if (interrupted) laterReads.push(characterId)
                else if (characterId === 'second-character') {
                    interrupted = true
                    if (expected === 'edited-owner') overlapping = navigate('edited-owner')
                    else runtime.fenceNavigation()
                }
                return readConversation(characterId, conversationId)
            })
            // The next character publishes only after the refusal reached the editor, as on the phone.
            const readCharacter = runtime.store.readCharacter.bind(runtime.store)
            vi.spyOn(runtime.store, 'readCharacter').mockImplementation(async (id) => {
                if (interrupted && id === 'edited-owner') await refused
                return readCharacter(id)
            })
            await navigate('second-character')
            await vi.waitFor(() => expect(interrupted).toBe(true))
            if (expected === 'edited-owner') expect(await overlapping).toBe(true)
            await vi.waitFor(() => expect(target.querySelector('input')?.value).toBe(`Synthetic ${expected}`))
            collect(observer.takeRecords())
            expect(painted, JSON.stringify(trace)).toEqual([])
            expect(trace).toContainEqual({
                stage: 'acquire-failed',
                reason: 'bound-editor',
                characterId: 'second-character',
                error: 'SelectedConversationPromotionStaleError',
            })
            // The superseded promotion is not started again while the next character loads.
            if (expected === 'edited-owner') expect(laterReads).not.toContain('second-character')
            expect(runtime.captureSelectedConversationTarget()?.characterId).toBe(expected)
            expect(runtime.getSelectedConversationMode()).toBe('complete')
        } finally {
            observer.disconnect()
            if (editor && app) await app.svelte.unmount(editor)
            target.remove()
            Object.assign(globalThis, previousGlobals)
        }
    })
})

describe('selected chat list edits', () => {
    it.each(['character'] as const)('adds, duplicates, reorders and removes %s chats beside the bound editor', async (type) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const ownerId = 'edited-owner'
        const originalId = `${ownerId}-chat`
        const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
        const target = document.createElement('div')
        document.body.append(target)
        let editor: ReturnType<ProductionApp['svelte']['mount']> | null = null
        let app: ProductionApp | null = null
        const reader = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        try {
            app = await bootProductionApp(indexedDB, syntheticLibrary(type))
            const { svelte, stores, runtime, characters, chatListRows } = app
            const selected = () => stores.DBState.db.characters[get(stores.selectedCharID)]
            const selectedChatId = () => selected().chats[selected().chatPage]?.id
            const chatIds = () => selected().chats.map((chat) => chat.id)
            editor = svelte.mount(app.Harness, { target })
            svelte.flushSync()
            expect(await characters.changeChar(
                stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === ownerId),
            )).toBe(true)
            await vi.waitFor(() => expect(target.querySelector('input')).not.toBeNull())

            // Consecutive clicks land while the editor is still reacquiring the new selection.
            expect(await characters.addNewChat(selected())).toBe(true)
            const first = chatIds()[0]
            expect(selectedChatId()).toBe(first)
            expect(await characters.addNewChat(selected())).toBe(true)
            const second = chatIds()[0]
            expect(selectedChatId()).toBe(second)
            expect(chatIds()).toEqual([second, first, originalId])

            expect(await characters.duplicateChat(ownerId, originalId)).toBe(true)
            const duplicate = chatIds()[0]
            expect(selectedChatId()).toBe(duplicate)
            expect(selected().chats[0].name).toBe('Synthetic chat (Copy)')

            const reversed = [...chatIds()].reverse()
            expect(await characters.editSelectedChatList(ownerId, 'reorder-chats', (character) => {
                const chats = chatListRows.orderChatsByDroppedRows(
                    character.chats,
                    reversed.map((id) => ({ id, folderId: null })),
                )
                if (!chats) return false
                character.chats = chats
                return null
            })).toBe(true)
            expect(chatIds()).toEqual(reversed)
            expect(selectedChatId()).toBe(duplicate)

            expect(await characters.removeChat(selected(), duplicate)).toBe(true)
            expect(chatIds()).not.toContain(duplicate)
            expect(selectedChatId()).toBe(chatIds()[0])
            expect(await characters.removeChat(selected(), second)).toBe(true)
            expect(chatIds()).toEqual([originalId, first])
            expect(selectedChatId()).toBe(originalId)
            expect(app.getCatalogConversationCount(selected())).toBe(2)

            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(consoleError.mock.calls.map((args) => args.map((value) =>
                value instanceof Error ? `${value.name}: ${value.message}` : String(value).slice(0, 200)))).toEqual([])

            await svelte.unmount(editor)
            editor = null
            await runtime.flushPendingData('exit')
            await reader.open()
            expect((await reader.readRoot()).revision).toBe(runtime.revision)
            const created = await reader.readConversation(ownerId, first)
            expect(created?.value.name).toBe('New Chat 2')
            expect(created?.value.message.map((message) => message.saying ?? null))
                .toEqual([])
            expect(await reader.readConversation(ownerId, duplicate)).toBeNull()
            expect(await reader.readConversation(ownerId, second)).toBeNull()

            const rebooted = await bootProductionApp(indexedDB)
            app = rebooted
            expect(await rebooted.characters.changeChar(
                rebooted.stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === ownerId),
            )).toBe(true)
            const reopened = rebooted.stores.DBState.db.characters[get(rebooted.stores.selectedCharID)]
            expect(reopened.chats.map((chat) => chat.id)).toEqual([originalId, first])
            expect(reopened.chats[reopened.chatPage].id).toBe(originalId)
            await rebooted.runtime.flushPendingData('exit')
        } finally {
            if (editor && app) await app.svelte.unmount(editor)
            target.remove()
            consoleError.mockRestore()
            Object.assign(globalThis, previousGlobals)
        }
    })

    it.each(['character'] as const)('edits the %s list around a windowed selection without loading the selected conversation', async (type) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const ownerId = 'edited-owner'
        const selectedId = `${ownerId}-chat`
        const otherId = `${ownerId}-other`
        const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
        const reader = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        const history = Array.from({ length: 300 }, (_, index) => ({
            role: index % 2 === 0 ? 'user' : 'char',
            data: `Synthetic windowed message ${index}`,
            chatId: `synthetic-windowed-${index}`,
        })) as Message[]
        const library = syntheticLibrary(type)
        const owner = library.characters[0] as character
        owner.chats[0].message = history
        owner.chats.push({
            id: otherId,
            name: 'Other chat',
            note: 'Other note',
            localLore: [{ key: 'other', comment: 'Other lore', content: 'kept', mode: 'normal', insertorder: 100, alwaysActive: false, secondkey: '', selective: false }],
            message: [{ role: 'user', data: 'Other history' }],
        } as unknown as Chat)
        owner.chatFolders = [{ id: 'folder-a', name: 'Folder A', folded: false }] as character['chatFolders']
        let app: ProductionApp | null = null
        try {
            app = await bootProductionApp(indexedDB, library)
            const { stores, runtime, characters, chatListRows } = app
            const selected = () => stores.DBState.db.characters[get(stores.selectedCharID)] as character
            const chatIds = () => selected().chats.map((chat) => chat.id)
            expect(await characters.changeChar(
                stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === ownerId),
            )).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(selected().chats[selected().chatPage].id).toBe(selectedId)
            // Activation changes are saved separately from the list edits below.
            await runtime.flushPendingData('activation')

            const readConversation = vi.spyOn(runtime.store, 'readConversation')
            const committed: string[][] = []
            const commit = runtime.store.commit.bind(runtime.store)
            vi.spyOn(runtime.store, 'commit').mockImplementation(async (request) => {
                committed.push((request.conversations ?? []).map((mutation) =>
                    `${mutation.type}:${mutation.type === 'reorder' ? mutation.conversationIds.join(',') : mutation.conversationId}`))
                return commit(request)
            })

            // Moving the other chat into a folder only changes its folder on disk.
            expect(await characters.editSelectedChatList(ownerId, 'reorder-chats', (character) => {
                const chats = chatListRows.orderChatsByDroppedRows(character.chats, [
                    { id: otherId, folderId: 'folder-a' },
                    { id: selectedId, folderId: null },
                ])
                if (!chats) return false
                character.chats = chats
                return null
            })).toBe(true)
            expect(chatIds()).toEqual([otherId, selectedId])
            expect(selected().chatPage).toBe(1)

            const imported: Chat = {
                id: `${ownerId}-imported`,
                name: 'Imported chat',
                note: 'Imported note',
                localLore: [],
                message: [{ role: 'user', data: 'Imported history' }],
            }
            expect(await characters.editSelectedChatList(ownerId, 'import-chat', (character) => {
                character.chats.unshift(imported)
                return null
            })).toBe(true)
            expect(chatIds()).toEqual([imported.id, otherId, selectedId])

            expect(await characters.removeChat(selected(), otherId)).toBe(true)
            expect(chatIds()).toEqual([imported.id, selectedId])
            expect(selected().chats[selected().chatPage].id).toBe(selectedId)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')

            expect(await characters.addNewChat(selected())).toBe(true)
            const added = chatIds()[0]
            expect(chatIds()).toEqual([added, imported.id, selectedId])
            expect(selected().chats[selected().chatPage].id).toBe(added)

            expect(readConversation.mock.calls.filter(([, id]) => id === selectedId)).toEqual([])
            expect(committed.slice(0, 4)).toEqual([
                [`replace-range:${otherId}`, `reorder:${otherId},${selectedId}`],
                [`replace-range:${imported.id}`, `reorder:${imported.id},${otherId},${selectedId}`],
                [`delete:${otherId}`],
                [`replace-range:${added}`, `reorder:${added},${imported.id},${selectedId}`],
            ])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(consoleError.mock.calls.map((args) => args.map((value) =>
                value instanceof Error ? `${value.name}: ${value.message}` : String(value).slice(0, 200)))).toEqual([])

            await runtime.flushPendingData('exit')
            await reader.open()
            expect((await reader.readRoot()).revision).toBe(runtime.revision)
            const order = await reader.queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })
            expect(order.items.map((item) => item.id)).toEqual([added, imported.id, selectedId])
            expect((await reader.readConversation(ownerId, selectedId))?.value.message).toEqual(history)
            expect((await reader.readConversation(ownerId, imported.id!))?.value).toMatchObject({
                note: 'Imported note',
                message: imported.message,
            })
            expect(await reader.readConversation(ownerId, otherId)).toBeNull()
            expect((await reader.readConversation(ownerId, added))?.value.message
                .map((message) => message.saying ?? null))
                .toEqual([])

            expect(await characters.removeChat(selected(), selectedId)).toBe(true)
            expect(await runtime.deactivateActiveWorkingSet()).toBe(true)
            const released = stores.DBState.db.characters.find((candidate) => candidate.chaId === ownerId)!
            expect(app.getCatalogConversationCount(released)).toBe(2)
        } finally {
            consoleError.mockRestore()
            Object.assign(globalThis, previousGlobals)
        }
    })

    // Opening a character leaves its activation edits unsaved until the save debounce runs, and a
    // streamed reply can land while the addition is being stored.
    it.each([
        { route: 'create', unsaved: 'nothing' },
        { route: 'import', unsaved: 'nothing' },
        { route: 'create', unsaved: 'its activation' },
        { route: 'import', unsaved: 'its activation' },
        { route: 'create', unsaved: 'a reply streamed during the addition' },
    ] as const)('adds a character by $route while a windowed conversation is open with $unsaved unsaved and keeps saving and navigating', async ({ route, unsaved }) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const ownerId = 'edited-owner'
        const selectedId = `${ownerId}-chat`
        const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
        const reader = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        const history = Array.from({ length: 300 }, (_, index) => ({
            role: index % 2 === 0 ? 'user' : 'char',
            data: `Synthetic windowed message ${index}`,
            chatId: `synthetic-windowed-${index}`,
        })) as Message[]
        const library = syntheticLibrary('character')
        library.characters[0].chats[0].message = history
        const importedHistory: Message[] = [{ role: 'char', data: 'Synthetic imported greeting' }]
        try {
            const app = await bootProductionApp(indexedDB, library)
            const { stores, runtime, characters } = app
            const selected = () => stores.DBState.db.characters[get(stores.selectedCharID)] as character
            const indexOf = (id: string) => stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === id)
            expect(await characters.changeChar(indexOf(ownerId))).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            if (unsaved !== 'its activation') await runtime.flushPendingData('activation')
            const reply = { role: 'char', data: 'Synthetic streamed reply' } as Message
            const streamReply = () => {
                const target = runtime.captureSelectedConversationTarget()!
                const authority = runtime.captureSelectedConversationAuthority()!
                const owner = stores.DBState.db.characters[indexOf(ownerId)]
                const chat = { ...cloneConversationMetadata(owner.chats.find((value) => value.id === selectedId)!), message: [] } as unknown as Chat
                const controller = runtime.captureWindowedConversationMutationController(target, chat, authority.totalMessages)!
                expect(controller.applyRange(0, 0, [reply], 'append')).toBe(true)
                reply.chatId = chat.message[0].chatId
                expect(reply.chatId).toMatch(/\S/)
                controller.release()
            }
            await reader.open()
            const readConversation = vi.spyOn(runtime.store, 'readConversation')
            const committed: { keys: string[], units: string[], added?: string, replaced?: string }[] = []
            const historiesAfterCommit: Message[][] = []
            const commit = runtime.store.commit.bind(runtime.store)
            // The row the conversation shows for the reply when the save after the addition starts.
            let replyRowBeforeItsSave: Message | null | undefined
            vi.spyOn(runtime.store, 'commit').mockImplementation(async (request) => {
                if (unsaved === 'a reply streamed during the addition' && replyRowBeforeItsSave === undefined && committed.some((entry) => entry.added)) {
                    replyRowBeforeItsSave = runtime.getActiveConversationViewportSource()!.snapshot().rowAt(history.length)?.message ?? null
                }
                committed.push({
                    keys: Object.keys(request).filter((key) => key !== 'expectedRevision').sort(),
                    units: (request.unitMutations ?? []).map((mutation) => mutation.key),
                    added: request.addCharacter?.chaId,
                    replaced: request.replaceCharacter?.chaId,
                })
                const result = await commit(request)
                historiesAfterCommit.push((await reader.readConversation(ownerId, selectedId))!.value.message)
                if (unsaved === 'a reply streamed during the addition' && request.addCharacter) streamReply()
                return result
            })

            // The sidebar's 새 캐릭터 생성 and 캐릭터 가져오기 add the character, then select it.
            const imported = syntheticCharacter('imported-character', importedHistory)
            const addedId = route === 'create'
                ? await characters.createNewCharacter()
                : await characters.commitDetachedCharacter(imported, 'import-character-card')
            // An update of an installed character is merged from the card as it was read.
            expect(imported).toEqual(syntheticCharacter('imported-character', importedHistory))
            expect(selected().chaId).toBe(ownerId)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(get(app.localSaveFailure)).toBeNull()
            expect(committed.flatMap((entry) => entry.added ? [entry.added] : [])).toEqual([addedId])
            expect(committed.flatMap((entry) => entry.replaced ? [entry.replaced] : [])).toEqual([])
            expect(historiesAfterCommit.length).toBeGreaterThan(0)
            // The addition leaves the conversation alone; the same save then stores a streamed reply.
            const savedHistory = unsaved === 'a reply streamed during the addition' ? [...history, reply] : history
            expect(historiesAfterCommit[committed.findIndex((entry) => entry.added)]).toEqual(history)
            for (const messages of historiesAfterCommit) expect([history, savedHistory]).toContainEqual(messages)
            await reader.open()
            expect((await reader.readRoot()).value.characterOrder).toContain(addedId)
            // Opening it later has nothing left to fill in.
            const added = (await reader.readCharacter(addedId))!.value
            const complete = { ...added, chats: [(await reader.readConversation(addedId, (await reader.queryConversations({ characterId: addedId, order: 'configured', limit: 1 })).items[0].id))!.value] }
            expect(characters.characterFormatUpdate(structuredClone(complete))).toEqual({ ...complete, lastInteraction: expect.any(Number) })
            if (unsaved === 'a reply streamed during the addition') expect(replyRowBeforeItsSave).toEqual(reply)
            if (unsaved !== 'nothing') {
                await runtime.flushPendingData('unsaved')
                expect(get(app.localSaveFailure)).toBeNull()
            }
            const additionCommitBoundary = committed.length

            stores.DBState.db.username = 'Saved beside the windowed chat'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingData('settings-change')
            // A later save carries only its own change, not the added character again.
            const settingsCommits = committed.slice(additionCommitBoundary)
            expect(settingsCommits).toHaveLength(1)
            expect(settingsCommits[0].keys.filter((key) => key !== 'rootMutations' && key !== 'unitMutations')).toEqual([])
            expect(settingsCommits[0].units.filter((key) => key.includes(addedId))).toEqual([])

            expect(await characters.changeChar(indexOf(addedId))).toBe(true)
            expect(selected().chaId).toBe(addedId)
            stores.DBState.db.username = 'Saved after the addition'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingData('settings-change')
            expect(get(app.localSaveFailure)).toBeNull()
            expect(await runtime.deactivateActiveWorkingSet()).toBe(true)
            expect(readConversation.mock.calls.filter(([, id]) => id === selectedId)).toEqual([])
            expect(consoleError.mock.calls.map((args) => args.map((value) =>
                value instanceof Error ? `${value.name}: ${value.message}` : String(value).slice(0, 200)))).toEqual([])

            await runtime.flushPendingData('exit')
            await reader.open()
            expect((await reader.readRoot()).revision).toBe(runtime.revision)
            expect((await reader.readRoot()).value.username).toBe('Saved after the addition')
            expect((await reader.readCharacter(addedId))?.value.chaId).toBe(addedId)
            if (route === 'import') {
                expect((await reader.readConversation(addedId, `${addedId}-chat`))?.value.message).toEqual(importedHistory)
            }
            expect((await reader.readConversation(ownerId, selectedId))?.value.message).toEqual(savedHistory)
        } finally {
            consoleError.mockRestore()
            Object.assign(globalThis, previousGlobals)
        }
    })

    // A reply keeps streaming into the open conversation while another change is stored: the reply
    // started before the commit and its text grows while the commit runs. Its rows render settings,
    // presets, the open character and the open conversation, so a stored change of them re-renders
    // the mounted rows.
    it.each([
        { change: 'a save of another setting', displayed: true },
        { change: 'a plugin settings write', displayed: true },
        { change: 'a character detail change', displayed: false },
        { change: 'a detail change of the open character', displayed: true },
        { change: 'a detail and list order change of the open character', displayed: true },
        { change: 'a chat setting change', displayed: true },
        { change: 'an author note edit', displayed: true },
        { change: 'a streaming state change', displayed: false },
        { change: 'a plugin note write', displayed: true },
        { change: 'a plugin note write of another conversation', displayed: false },
        { change: 'a preset change', displayed: true },
        { change: 'a plugin storage change', displayed: false },
    ] as const)('keeps a reply that streams while $change is stored in the open windowed conversation', async ({ change, displayed }) => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const ownerId = 'edited-owner'
        const otherId = 'second-character'
        const selectedId = `${ownerId}-chat`
        const marker = 'Changed while streaming'
        const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
        const reader = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        const history = Array.from({ length: 300 }, (_, index) => ({
            role: index % 2 === 0 ? 'user' : 'char',
            data: `Synthetic windowed message ${index}`,
            chatId: `synthetic-windowed-${index}`,
        })) as Message[]
        const library = syntheticLibrary('character')
        library.characters[0].chats[0].message = history
        library.characters[0].chats.push({ id: `${ownerId}-other`, name: 'Other chat', note: '', localLore: [], message: [] } as unknown as Chat)
        try {
            const app = await bootProductionApp(indexedDB, library)
            const { stores, runtime, characters } = app
            const indexOf = (id: string) => stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === id)
            expect(await characters.changeChar(indexOf(ownerId))).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            await runtime.flushPendingData('activation')
            const partial = { role: 'char', data: 'Synthetic reply', chatId: 'synthetic-reply' } as Message
            const full = { ...partial, data: 'Synthetic reply, streamed further' }
            const write = (start: number, deleteCount: number, message: Message) => {
                const target = runtime.captureSelectedConversationTarget()!
                const owner = stores.DBState.db.characters[indexOf(ownerId)]
                const chat = { ...cloneConversationMetadata(owner.chats.find((value) => value.id === selectedId)!), message: deleteCount ? [partial] : [] } as unknown as Chat
                const controller = runtime.captureWindowedConversationMutationController(target, chat, start)!
                expect(controller.applyRange(0, deleteCount, [message], deleteCount ? 'edit' : 'append')).toBe(true)
                controller.release()
            }
            write(history.length, 0, partial)
            const { registerDisplayRow } = await import('../process/scriptVariableReads')
            const mountedReply = registerDisplayRow(() => history.length)
            await Promise.resolve()
            const reloadBefore = get(stores.ReloadChatPointer)[history.length]

            // What the conversation shows, loaded from the store, before anything stores the grown text.
            let shown: { reply?: Message, first?: Message, total: number } | undefined
            const inspect = async () => {
                const source = runtime.getActiveConversationViewportSource()!
                await source.ensureRange({ startIndex: history.length - 2, limit: 4, reason: 'viewport' })
                await source.ensureRange({ startIndex: 0, limit: 8, reason: 'viewport' })
                const snapshot = source.snapshot()
                shown = { reply: snapshot.rowAt(history.length)?.message, first: snapshot.rowAt(0)?.message, total: snapshot.totalMessages }
            }
            const isChange = (request: object) => JSON.stringify(request).includes(change.includes('setting') && !change.includes('chat') ? 'loreBookDepth' : marker)
            let grown = false
            const commit = runtime.store.commit.bind(runtime.store)
            vi.spyOn(runtime.store, 'commit').mockImplementation(async (request) => {
                if (grown && !shown) await inspect()
                const result = await commit(request)
                if (!grown && isChange(request)) {
                    grown = true
                    write(history.length, 1, full)
                }
                return result
            })

            if (change === 'a save of another setting') {
                stores.DBState.db.loreBookDepth = 7
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingData('settings-change')
            } else if (change === 'a plugin settings write') {
                await runtime.commitPersistentUnitIntent('plugin-settings-write', [
                    { key: JSON.stringify(['root', 'loreBookDepth']), type: 'set', value: 7 },
                ])
            } else if (change === 'a character detail change') {
                expect(await runtime.mutateCharacterDetailFields(otherId, 'character-detail', ({ character }) => {
                    character.desc = marker
                }, () => stores.DBState.db.characters[indexOf(otherId)])).toBe(true)
            } else if (change === 'a detail change of the open character') {
                expect(await runtime.mutateCharacterDetailFields(ownerId, 'character-detail', ({ character }) => {
                    character.desc = marker
                }, () => stores.DBState.db.characters[indexOf(ownerId)])).toBe(true)
            } else if (change === 'a detail and list order change of the open character') {
                expect(await runtime.mutatePersistentCharacterDetail(ownerId, 'character-restore', ({ root, character }) => {
                    character.desc = marker
                    root.characterOrder = [otherId, ownerId]
                }, { characterOrder: true })).toBe(true)
            } else if (change === 'a chat setting change') {
                const { updateChatBinding } = await import('../chatBindings.svelte')
                await updateChatBinding(stores.DBState.db.characters[indexOf(ownerId)].chats[0], { note: marker })
            } else if (change === 'an author note edit') {
                // The author's note input writes the conversation in memory, which the next save stores.
                const { writeAuthorNote } = await import('../authorNotePresets')
                writeAuthorNote(stores.DBState.db.authorNotePresets, stores.DBState.db.characters[indexOf(ownerId)].chats[0], marker)
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingData('author-note')
            } else if (change === 'a streaming state change') {
                // A reply writes these to the conversation it streams into.
                const chat = stores.DBState.db.characters[indexOf(ownerId)].chats[0]
                chat.isStreaming = true
                chat.lastMemory = marker
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingData('streaming-state')
            } else if (change.startsWith('a plugin note write')) {
                const conversationId = change.endsWith('conversation') ? `${ownerId}-other` : selectedId
                await runtime.commitPersistentUnitIntent('plugin-conversation-write', [
                    { key: JSON.stringify(['conversation', ownerId, conversationId, 'note']), type: 'set', value: marker },
                ])
            } else if (change === 'a preset change') {
                await runtime.mutatePersistentPresets('preset-rename', (state) => {
                    expect(state.presets.length).toBeGreaterThan(0)
                    state.presets[0].name = marker
                })
            } else {
                await runtime.mutatePersistentPluginStorage('plugin-storage', [{ type: 'set', owner: 'synthetic-plugin', key: 'note', value: marker }])
            }
            expect(grown).toBe(true)
            if (!shown) await inspect()
            expect(get(app.localSaveFailure)).toBeNull()
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(shown).toEqual({ reply: full, first: history[0], total: history.length + 1 })
            expect(get(stores.ReloadChatPointer)[history.length] !== reloadBefore).toBe(displayed)
            mountedReply.dispose()

            await runtime.flushPendingData('reply')
            expect(get(app.localSaveFailure)).toBeNull()
            await runtime.commitPersistentUnitIntent('plugin-settings-write', [
                { key: JSON.stringify(['root', 'loreBookDepth']), type: 'set', value: 9 },
            ])
            expect(consoleError.mock.calls.map((args) => args.map((value) =>
                value instanceof Error ? `${value.name}: ${value.message}` : String(value).slice(0, 200)))).toEqual([])
            await reader.open()
            expect((await reader.readConversation(ownerId, selectedId))?.value.message).toEqual([...history, full])
            expect((await reader.readRoot()).value.loreBookDepth).toBe(9)
        } finally {
            consoleError.mockRestore()
            Object.assign(globalThis, previousGlobals)
        }
    })

    it.each(['remote setting', 'remote voice', 'sync receive', 'remote mode', 'sync mode', 'local config edit', 'local mode', 'script edit', 'non-default setting'] as const)(
        'keeps the speech settings of another writer over a mounted default and saves local speech edits (%s)', async (change) => {
            await withWindowedWriters(async ({ app, other }) => {
                const { runtime } = app
                const selected = () => app.getDatabase().characters[0] as character
                const switching = change === 'remote mode' || change === 'sync mode' || change === 'local config edit'
                expect(await runtime.mutateCharacterDetailFields(ownerId, 'legacy-speech', ({ character }) => {
                    character.ttsMode = switching ? 'novelai' : change === 'local mode' ? 'webspeech' : 'openai'
                    if (switching) character.oaiTTSConfig = { enabled: true, format: 'mp3' }
                    if (switching || change === 'remote voice') character.oaiVoice = 'alloy'
                }, selected)).toBe(true)
                const field = switching ? 'naittsConfig' : 'oaiTTSConfig'
                expect(selected()[field]).toBeUndefined()
                const custom = { enabled: true, format: 'opus' } as const
                const remote = change === 'remote voice'
                    ? { oaiTTSConfig: { enabled: false, format: 'mp3' }, oaiVoice: 'nova' }
                    : { ...(switching ? { ttsMode: 'openai', oaiVoice: 'nova' } : {}), oaiTTSConfig: custom }
                const unitMutations = Object.entries(remote).map(([name, value]) => ({
                    key: JSON.stringify(['character', ownerId, name]), type: 'set' as const, value,
                }))
                function mountDefaults() {
                    if (switching) selected().naittsConfig = { customvoice: false, voice: 'Aini', version: 'v2' }
                    else selected().oaiTTSConfig = change === 'non-default setting' ? custom : { enabled: false, format: 'mp3' }
                }
                if (change === 'sync receive' || change === 'sync mode') {
                    runtime.store.lwwStageReceive = async () => {}
                    runtime.store.lwwApplyReceive = async () => {
                        mountDefaults()
                        runtime.markPersistentDataDirty(1)
                        const result = await other.commit({ expectedRevision: runtime.revision, unitMutations })
                        return { ...result, affectedKeys: unitMutations.map(unit => unit.key), heldKeys: [], deferredKeys: [] }
                    }
                    runtime.store.lwwFinishReceive = async () => {}
                    await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'synthetic', changes: [],
                        progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
                    expect(selected().oaiTTSConfig).toEqual(custom)
                    await runtime.flushPendingDataLocally('speech-after-receive')
                    const stored = (await other.readCharacter(ownerId))!.value
                    for (const detail of [stored, selected()]) {
                        expect(detail.oaiTTSConfig).toEqual(custom)
                        if (switching) {
                            expect(detail).toMatchObject(remote)
                            expect(detail.naittsConfig).toBeUndefined()
                        }
                    }
                    expect(runtime.getSelectedConversationMode()).toBe('windowed')
                    return
                }
                const desc = 'Edited alongside speech defaults'
                const local = {
                    desc, ...(change === 'local config edit' ? { oaiVoice: 'echo' } : {}), ...(change === 'local mode' ? { ttsMode: 'openai' } : {}),
                }
                Object.assign(selected(), local)
                mountDefaults()
                const script = { comment: '', in: 'before', out: 'after', type: 'editdisplay' }
                if (change === 'script edit') selected().customscript = [script]
                runtime.markPersistentDataDirty(1)
                await other.commit({ expectedRevision: runtime.revision, unitMutations: change === 'non-default setting'
                    ? [{ key: JSON.stringify(['character', ownerId, 'oaiTTSConfig']), type: 'set', value: { enabled: false, format: 'mp3' } }]
                    : unitMutations })
                await runtime.flushPendingDataLocally('speech-conflict')
                if (switching) expect(selected().naittsConfig).toBeUndefined()
                const expected = { ...remote, ...local, ...(change === 'script edit' ? { customscript: [script] } : {}) }
                expect((await other.readCharacter(ownerId))!.value).toMatchObject(expected)
                expect(selected()).toMatchObject(expected)
                expect(runtime.getSelectedConversationMode()).toBe('windowed')
            })
        },
    )

    it.each(['independent', 'customscript', 'emotionImages', 'systemPrompt'] as const)(
        'keeps the local edit and the other fields of another writer when a %s change races a windowed editor commit', async field => {
            await withWindowedWriters(async ({ app, other, history, reopen }) => {
                const { runtime } = app
                const selected = () => app.getDatabase().characters[0]
                const rule = { comment: '', in: 'before', out: 'local', type: 'editdisplay' }
                const local = { customscript: [rule], emotionImages: [['happy', 'assets/happy.png']], systemPrompt: 'Local system prompt' }
                const remote = {
                    backgroundHTML: '<p>Other background</p>', scenario: 'Other scenario',
                    ...(field === 'systemPrompt' ? { systemPrompt: 'Other system prompt' } : {}),
                    ...(field === 'customscript' ? { customscript: [{ ...rule, out: 'remote' }] } : {}),
                    ...(field === 'emotionImages' ? { emotionImages: [['sad', 'assets/sad.png']] } : {}),
                }
                const read = vi.spyOn(runtime.store, 'readConversation')
                const commit = runtime.store.commit.bind(runtime.store)
                vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async request => {
                    await other.commit({ expectedRevision: request.expectedRevision, unitMutations: [
                        ...Object.entries(remote).map(([key, value]) => ({
                            key: JSON.stringify(['character', ownerId, key]), type: 'set' as const, value,
                        })),
                        { key: JSON.stringify(['conversation', ownerId, selectedId, 'note']), type: 'set', value: 'Other note' },
                    ] })
                    return commit(request)
                })
                Object.assign(selected(), structuredClone(local))
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingDataLocally('racing-character-editor')
                const reader = await reopen()
                expect((await reader.readCharacter(ownerId))!.value).toMatchObject({ ...remote, ...local })
                expect(selected()).toMatchObject(local)
                // The other writer's field stays stored when a later edit saves from the same window.
                selected().desc = 'Later local description'
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingDataLocally('after-racing-character-editor')
                expect((await reader.readCharacter(ownerId))!.value).toMatchObject({ ...remote, ...local, desc: 'Later local description' })
                expect((await reader.readConversation(ownerId, selectedId))!.value).toMatchObject({ note: 'Other note', message: history })
                expect(runtime.getSelectedConversationMode()).toBe('windowed')
                expect(read).not.toHaveBeenCalled()
            })
        },
    )

    it.each(['character', 'legacy'])('saves the advanced and voice fields and the chat fields they edit without loading the history (type=%s)', async type => {
        await withWindowedWriters(async ({ app, other, history, reopen, saveFailures }) => {
            const { runtime } = app
            const selected = () => app.getDatabase().characters[0] as character
            if (type !== 'character') {
                expect(await runtime.mutateCharacterDetailFields(ownerId, 'legacy-type', ({ character }) => {
                    character.type = type as character['type']
                }, selected)).toBe(true)
            }
            const read = vi.spyOn(runtime.store, 'readConversation')
            const writes = vi.spyOn(runtime.store, 'commit')
            selected().alternateGreetings = ['First', 'Second']
            selected().chats[0].fmIndex = 1
            selected().supaMemory = true
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('add-greetings')

            const edited = {
                alternateGreetings: ['First'], bias: [['word', 5]], exampleMessage: 'Example', creatorNotes: 'Notes',
                systemPrompt: 'System', replaceGlobalNote: 'Jailbreak', additionalText: 'Additional', personality: 'Kind', scenario: 'Scenario',
                defaultVariables: 'mood=calm', translatorNote: 'Translate', customModuleToggle: '=Toggle', nickname: 'Nick',
                additionalData: { creator: 'Synthetic', character_version: '2' }, depth_prompt: { depth: 3, prompt: 'Depth' },
                lowLevelAccess: true, hideChatIcon: true, utilityBot: true, escapeOutput: true,
                ttsMode: 'gptsovits', ttsReadOnlyQuoted: true, oaiVoice: 'echo', vits: { id: 'model', name: 'Voice' },
                gptSoVitsConfig: { url: 'http://localhost:9880', volume: 0.5 },
            }
            const chatFields = {
                fmIndex: -1, supaMemoryData: 'Summary',
                hypaV2Data: { lastMainChunkID: 1, mainChunks: [{ id: 1, text: 'Main', chatMemos: [], lastChatMemo: '' }], chunks: [] },
            }
            Object.assign(selected(), structuredClone(edited))
            delete selected().supaMemory
            Object.assign(selected().chats[0], structuredClone(chatFields))
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('advanced-and-voice')
            const reader = await reopen()
            const detail = (await reader.readCharacter(ownerId))!.value
            expect(detail).toMatchObject({ ...edited, type })
            expect(detail).not.toHaveProperty('supaMemory')
            expect((await reader.readConversation(ownerId, selectedId))!.value).toMatchObject({ ...chatFields, message: history })

            // A later edit writes its own field and leaves what another writer stored meanwhile.
            await other.commit({ expectedRevision: runtime.revision, unitMutations: [
                { key: JSON.stringify(['character', ownerId, 'personality']), type: 'set', value: 'Other personality' },
            ] })
            writes.mockClear()
            selected().depth_prompt!.prompt = 'Edited depth'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('edit-depth')
            expect((await reader.readCharacter(ownerId))!.value).toMatchObject({
                ...edited, personality: 'Other personality', depth_prompt: { depth: 3, prompt: 'Edited depth' },
            })
            expect(writes.mock.calls.flatMap(([request]) => request.unitMutations?.map(unit => JSON.parse(unit.key)[2]) ?? []))
                .toEqual(writes.mock.calls.map(() => 'depth_prompt'))
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(read).not.toHaveBeenCalled()
            expect(saveFailures).toEqual([])
        })
    })

    it('publishes only the portrait to a catalog stub and keeps a newer local edit during a scoped save', async () => {
        await withWindowedWriters(async ({ app, reopen, history, saveFailures }) => {
            const { mutateCharacterDetailFields } = await import('./persistentDataRuntime.svelte')
            const { isCatalogCharacterStub } = await import('./workingSetCatalog')
            const { runtime } = app
            const other = () => app.getDatabase().characters.find(value => value.chaId === 'second-character')!
            const selected = () => app.getDatabase().characters[0]
            const read = vi.spyOn(runtime.store, 'readConversation')
            expect(isCatalogCharacterStub(other())).toBe(true)
            const assets = [{ name: 'Portrait', type: 'icon', uri: 'assets/portrait.png', ext: 'png' }]
            expect(await mutateCharacterDetailFields('second-character', 'catalog-portrait', ({ character }) => {
                character.image = 'assets/portrait.png'
                character.ccAssets = assets
            })).toBe(true)
            expect(other().image).toBe('assets/portrait.png')
            expect(isCatalogCharacterStub(other())).toBe(true)
            expect(other()).not.toHaveProperty('ccAssets')
            const reader = await reopen()
            expect((await reader.readCharacter('second-character'))!.value).toMatchObject({ image: 'assets/portrait.png', ccAssets: assets })

            const commit = runtime.store.commit.bind(runtime.store)
            vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async request => {
                selected().image = 'assets/newer.png'
                runtime.markPersistentDataDirty(1)
                return commit(request)
            })
            expect(await mutateCharacterDetailFields(ownerId, 'selected-portrait', ({ character }) => {
                character.image = 'assets/first.png'
            })).toBe(true)
            expect(selected().image).toBe('assets/newer.png')
            await runtime.flushPendingDataLocally('later-portrait')
            expect((await reader.readCharacter(ownerId))!.value.image).toBe('assets/newer.png')
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(history)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(read).not.toHaveBeenCalled()
            expect(saveFailures).toEqual([])
        })
    })

    it('stores the folders opened and closed during a reply after it, of the open character and of another one', async () => {
        await withWindowedWriters(async ({ app, reopen, history, saveFailures }) => {
            const { foldAfterReply, hasPendingFolds, isFolded } = await import('../../lib/SideBars/chatFolderFolds.svelte')
            const { runtime } = app
            const chats: Record<string, string[]> = { [ownerId]: [selectedId, 'sibling-chat'], 'second-character': ['second-character-chat'] }
            const folder = (id: string, folded: boolean) => ({ id, name: `Folder ${id}`, folded })
            await runtime.commitPreparedUnitIntent('seed-folders', async () => ({
                unitMutations: Object.entries(chats).map(([id, ids]) => ({
                    key: JSON.stringify(['order', 'conversations', id]), type: 'set', value: { ids, folders: [folder('a', false), folder('b', true)] },
                })),
                conversations: [],
            }))
            const reader = await reopen()
            const stored = (id: string) => reader.readCharacter(id).then((detail) => detail!.value.chatFolders)
            app.generation.doingChat.set(true)
            for (const id of Object.keys(chats)) {
                foldAfterReply(id, 'a', true)
                foldAfterReply(id, 'b', false)
                foldAfterReply(id, 'gone', true)
                expect(isFolded(id, folder('a', false))).toBe(true)
            }
            await runtime.flushPendingDataLocally('during-reply')
            expect(await stored(ownerId)).toEqual([folder('a', false), folder('b', true)])

            app.generation.doingChat.set(false)
            await vi.waitFor(() => expect(Object.keys(chats).some(hasPendingFolds)).toBe(false))
            for (const [id, ids] of Object.entries(chats)) {
                expect(await stored(id)).toEqual([folder('a', true), folder('b', false)])
                const { items } = await reader.queryConversations({ characterId: id, order: 'configured', limit: 10 })
                expect(items.map((item) => item.id)).toEqual(ids)
            }
            expect(app.getDatabase().characters[0].chatFolders).toEqual([folder('a', true), folder('b', false)])
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(history)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(saveFailures).toEqual([])
        })
    })

    it.each(['windowed', 'complete', 'closed'] as const)('restores a trashed character from the catalog while its conversation is %s', async (state) => {
        await withWindowedWriters(async ({ app, reopen, history, saveFailures }) => {
            const { recoverCatalogCharacters } = await import('../gui/characterCatalogActions.svelte')
            const { runtime } = app
            const index = () => app.getDatabase().characters.findIndex(value => value.chaId === ownerId)
            const live = () => app.getDatabase().characters[index()]
            expect(await app.characters.removeConfirmedCharacter(ownerId, 'normal')).toBe('removed')
            if (state !== 'closed') expect(await app.characters.changeChar(index())).toBe(true)
            const lease = state === 'complete'
                ? await runtime.acquireCompleteConversation('synthetic-reader', runtime.captureSelectedConversationTarget()!) : null
            await runtime.flushPendingDataLocally('settle-trashed')
            const mode = runtime.getSelectedConversationMode()
            if (state !== 'closed') expect(mode).toBe(state)
            const reader = await reopen()
            const { trashTime, ...stored } = (await reader.readCharacter(ownerId))!.value
            expect(trashTime).toEqual(expect.any(Number))
            expect(live().trashTime).toBe(trashTime)

            const read = vi.spyOn(runtime.store, 'readConversation')
            const commit = runtime.store.commit.bind(runtime.store)
            const requests = vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async request => {
                if (state !== 'closed') {
                    live().desc = 'Edited while restoring'
                    runtime.markPersistentDataDirty(1)
                }
                return commit(request)
            })
            await recoverCatalogCharacters([ownerId])

            const order = ['second-character', ownerId]
            expect(requests.mock.calls[0][0]).toEqual({
                expectedRevision: expect.any(Number),
                unitMutations: [{ type: 'delete', key: JSON.stringify(['character', ownerId, 'trashTime']) }],
                rootMutations: [{ type: 'set', key: 'characterOrder', value: order }],
            })
            expect(live()).not.toHaveProperty('trashTime')
            expect(app.getDatabase().characterOrder).toEqual(order)
            expect(runtime.getSelectedConversationMode()).toBe(mode)

            await runtime.flushPendingDataLocally('after-restore')
            const desc = state === 'closed' ? stored.desc : 'Edited while restoring'
            expect((await reader.readCharacter(ownerId))!.value).toEqual({ ...stored, desc })
            expect((await reader.readRoot()).value.characterOrder).toEqual(order)
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(history)
            expect(runtime.getSelectedConversationMode()).toBe(mode)
            expect(read).not.toHaveBeenCalled()
            const settled = requests.mock.calls.length
            await runtime.flushPendingDataLocally('nothing-left')
            expect(requests).toHaveBeenCalledTimes(settled)
            expect(saveFailures).toEqual([])
            lease?.release()
        })
    })

    it('replaces the assets of the open windowed character and drops only their stale owner head', async () => {
        await withWindowedWriters(async ({ app, reopen, saveFailures }) => {
            const { runtime } = app
            const live = () => app.getDatabase().characters.find(value => value.chaId === ownerId)!
            const locator = { kind: 'character-additional-assets' as const, characterId: ownerId }
            const read = vi.spyOn(runtime.store, 'readConversation')
            const emotions: [string, string][] = [['happy', 'assets/happy.png']]
            const old: [string, string, string][] = [['Old', 'assets/old.png', 'png']]
            expect(await runtime.mutatePersistentCharacterDetail(ownerId, 'add-assets', ({ character }) => {
                character.additionalAssets = old
                character.emotionImages = emotions
            })).toBe(true)
            const writer = await reopen()
            await writer.commit({
                expectedRevision: (await writer.readRoot()).revision,
                unitMutations: [{ type: 'set', key: JSON.stringify(['character', ownerId, 'additionalAssets']), value: old }],
                assetOwnerHeads: [{ owner: locator, present: true, manifestHash: 'ab'.repeat(32), entryCount: 1 }],
            })

            expect(await runtime.mutatePersistentCharacterDetail(ownerId, 'rename-character', ({ character }) => {
                character.name = 'Renamed'
            })).toBe(true)
            expect(await writer.readAssetOwnerHead(locator)).not.toBeNull()

            const assets: [string, string, string][] = [['New', 'assets/new.png', 'png'], ['Second', 'assets/second.png', 'png']]
            expect(await runtime.mutatePersistentCharacterDetail(ownerId, 'replace-assets', ({ character }) => {
                character.additionalAssets = assets
            })).toBe(true)
            expect(await writer.readAssetOwnerHead(locator)).toBeNull()
            const expected = { name: 'Renamed', additionalAssets: assets, emotionImages: emotions }
            expect((await writer.readCharacter(ownerId))!.value).toMatchObject(expected)
            expect(live()).toMatchObject(expected)
            await runtime.flushPendingDataLocally('after-assets')
            expect((await writer.readCharacter(ownerId))!.value).toMatchObject(expected)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(read).not.toHaveBeenCalled()
            expect(saveFailures).toEqual([])
        })
    })

    it.each(['a chat folder', 'an asset right after a chat switch'] as const)('keeps a field another writer stored when it saves %s', async edit => {
        await withWindowedWriters(async ({ app, other, reopen, saveFailures }) => {
            const { runtime, characters } = app
            const selected = () => app.getDatabase().characters[0]
            await other.commit({ expectedRevision: runtime.revision, unitMutations: [
                { key: JSON.stringify(['character', ownerId, 'scenario']), type: 'set', value: 'Other scenario' },
            ] })
            selected().desc = 'Local description'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('observe-other-writer')

            const folders = [{ id: 'folder', name: 'Folder', color: 'blue', folded: false }]
            const assets = [['first', 'assets/first.png', 'png']]
            const ids = selected().chats.map(chat => chat.id)
            if (edit === 'a chat folder') {
                expect(await characters.editSelectedChatList(ownerId, 'folder', character => {
                    character.chatFolders = folders
                    character.chats.reverse()
                    character.chatPage = character.chats.length - 1
                    return null
                })).toBe(true)
                ids.reverse()
            } else {
                expect(await runtime.activateConversation(ids.find(id => id !== selectedId)!)).toBe(true)
                selected().additionalAssets = assets as character['additionalAssets']
                runtime.markPersistentDataDirty(1)
            }
            await runtime.flushPendingDataLocally('after-other-writer')

            const reader = await reopen()
            expect((await reader.readCharacter(ownerId))!.value).toMatchObject({
                scenario: 'Other scenario', desc: 'Local description', chatPage: 1,
                ...(edit === 'a chat folder' ? { chatFolders: folders } : { additionalAssets: assets }),
            })
            const stored = await reader.queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })
            expect(stored.items.map(item => item.id)).toEqual(ids)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(saveFailures).toEqual([])
        })
    })

    const foreignChat = [
        { key: JSON.stringify(['exists', 'conversation', ownerId, 'foreign-chat']), type: 'set' as const, value: true },
        { key: JSON.stringify(['conversation', ownerId, 'foreign-chat', 'name']), type: 'set' as const, value: 'Foreign' },
    ]

    it.each([
        { edit: 'folder', order: (own: string[]) => [own[1], own[0], 'foreign-chat'] },
        { edit: 'reorder', order: (own: string[]) => [own[1], 'foreign-chat', own[0]] },
        { edit: 'new chat', order: (own: string[]) => ['added-chat', own[1], own[0], 'foreign-chat'] },
    ])('saves a $edit edit after another writer added a chat and moved the others', async ({ edit, order }) => {
        await withWindowedWriters(async ({ app, other, reopen, saveFailures }) => {
            const { runtime, characters } = app
            const own = app.getDatabase().characters[0].chats.map(chat => chat.id!)
            const base = runtime.revision
            await other.commit({ expectedRevision: base, unitMutations: foreignChat })
            if (edit !== 'reorder') await other.commit({ expectedRevision: base + 1, conversations: [
                { type: 'reorder', characterId: ownerId, conversationIds: [own[1], own[0], 'foreign-chat'] },
            ] })
            const folders = [{ id: 'folder', name: 'Folder', color: 'blue', folded: false }]
            expect(await characters.editSelectedChatList(ownerId, edit, character => {
                if (edit === 'folder') character.chatFolders = folders
                if (edit === 'reorder') {
                    character.chats.reverse()
                    character.chatPage = character.chats.length - 1
                }
                if (edit === 'new chat') character.chats.unshift({ id: 'added-chat', name: 'Added', note: '', localLore: [], message: [] } as Chat)
                return null
            })).toBe(true)
            await runtime.flushPendingDataLocally('list-edit')

            const reader = await reopen()
            const stored = await reader.queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })
            expect(stored.items.map(item => item.id)).toEqual(order(own))
            if (edit === 'folder') expect((await reader.readCharacter(ownerId))!.value.chatFolders).toEqual(folders)
            expect(saveFailures).toEqual([])
        })
    })

    it('receives a chat while a chat list edit waits to be saved', async () => {
        await withWindowedWriters(async ({ app, other, reopen, saveFailures }) => {
            const { runtime, characters } = app
            const own = app.getDatabase().characters[0].chats.map(chat => chat.id!)
            runtime.store.lwwStageReceive = async () => undefined as never
            runtime.store.lwwFinishReceive = async () => undefined as never
            runtime.store.lwwApplyReceive = async () => ({
                ...await other.commit({ expectedRevision: runtime.revision, unitMutations: foreignChat }),
                affectedKeys: foreignChat.map(unit => unit.key), heldKeys: [], deferredKeys: [],
            }) as never
            const edited = characters.editSelectedChatList(ownerId, 'reorder', character => {
                character.chats.reverse()
                character.chatPage = character.chats.length - 1
                return null
            })
            await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'synthetic', changes: [],
                progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
            expect(await edited).toBe(true)
            await runtime.flushPendingDataLocally('list-edit')

            const ids = [own[1], own[0], 'foreign-chat']
            const stored = await (await reopen()).queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })
            expect(stored.items.map(item => item.id)).toEqual(ids)
            expect(app.getDatabase().characters[0].chats.map(chat => chat.id)).toEqual(ids)
            expect(saveFailures).toEqual([])
        })
    })

    it('keeps a pending asset rename and an appended asset in order across the next windowed save', async () => {
        await withWindowedWriters(async ({ app, reopen, history, saveFailures }) => {
            const { mutateCharacterDetailFields } = await import('./persistentDataRuntime.svelte')
            const { runtime } = app
            const selected = () => app.getDatabase().characters[0]
            const read = vi.spyOn(runtime.store, 'readConversation')
            expect(await mutateCharacterDetailFields(ownerId, 'add-character-assets', ({ character }) => {
                character.additionalAssets = [['first', 'assets/first.png', 'png']]
            })).toBe(true)
            const commit = runtime.store.commit.bind(runtime.store)
            vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async request => {
                selected().additionalAssets![0][0] = 'renamed'
                runtime.markPersistentDataDirty(1)
                return commit(request)
            })
            expect(await mutateCharacterDetailFields(ownerId, 'add-character-assets', ({ character }) => {
                character.additionalAssets!.push(['second', 'assets/second.webp', 'webp'])
            })).toBe(true)
            const expected = [['renamed', 'assets/first.png', 'png'], ['second', 'assets/second.webp', 'webp']]
            expect(selected().additionalAssets).toEqual(expected)
            await runtime.flushPendingDataLocally('renamed-during-append')
            const reader = await reopen()
            expect((await reader.readCharacter(ownerId))!.value.additionalAssets).toEqual(expected)
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(history)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(read).not.toHaveBeenCalled()
            expect(saveFailures).toEqual([])
        })
    })

    it('retries bound lore edits and persists reordered entries and deletions without replacing history', async () => {
        await withWindowedWriters(async ({ app, history, reopen }) => {
            const { runtime } = app
            const read = vi.spyOn(runtime.store, 'readConversation')
            const writes = vi.spyOn(runtime.store, 'commit').mockRejectedValueOnce(new Error('Synthetic quota failure'))
            const entry = (key: string) => ({
                key, secondkey: '', insertorder: 100, comment: '', content: key, bookVersion: 2,
                mode: 'normal' as const, alwaysActive: false, selective: false,
            })
            const settings = { tokenBudget: 300, scanDepth: 4, recursiveScanning: true }
            const selected = () => app.getDatabase().characters[0] as character
            const owner = selected()
            owner.globalLore.push(entry('first'), entry('second'))
            owner.loreSettings = { ...settings }
            owner.lorePlus = true
            owner.chats[0].localLore.push(entry('local'))
            runtime.markPersistentDataDirty(1)
            await expect(runtime.flushPendingDataLocally('save')).rejects.toThrow('Synthetic quota failure')
            const reader = await reopen()
            expect((await reader.readCharacter(ownerId))!.value.globalLore).toEqual([])
            expect((await reader.readConversation(ownerId, selectedId))!.value.localLore).toEqual([])
            await runtime.flushPendingDataLocally('save-failure-retry')
            expect(get(app.localSaveFailure)).toBeNull()
            expect((await reader.readCharacter(ownerId))!.value).toMatchObject({
                globalLore: [entry('first'), entry('second')], loreSettings: settings, lorePlus: true,
            })
            expect((await reader.readConversation(ownerId, selectedId))!.value.localLore).toEqual([entry('local')])

            const current = selected()
            current.globalLore.reverse()
            current.globalLore[0].content = 'edited'
            delete current.loreSettings
            current.lorePlus = false
            current.chats[0].localLore.splice(0, 1)
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('edit-lore')
            const detail = (await reader.readCharacter(ownerId))!.value
            expect(detail).toMatchObject({ globalLore: [{ ...entry('second'), content: 'edited' }, entry('first')], lorePlus: false })
            expect(detail).not.toHaveProperty('loreSettings')
            const chat = (await reader.readConversation(ownerId, selectedId))!.value
            expect(chat.localLore).toEqual([])
            expect(chat.message).toEqual(history)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(read).not.toHaveBeenCalled()
            for (const [request] of writes.mock.calls) {
                expect(request.character).toBeUndefined()
                expect(request.replaceCharacter).toBeUndefined()
                for (const change of request.conversations ?? []) {
                    expect(change).toMatchObject({ type: 'replace-range', deleteCount: 0, messages: [], patch: { set: [['localLore', expect.any(Array)]], delete: [] } })
                    expect(change).not.toHaveProperty('conversation')
                }
            }
        })
    })

    it('imports character lore and writes RisuAccess fields without loading the selected history', async () => {
        await withWindowedWriters(async ({ app, history, reopen, saveFailures }) => {
            const { appendCharacterLorebook } = await import('../process/lorebook.svelte')
            const { CharacterHandler } = await import('../process/mcp/risuaccess/characters')
            const confirm = vi.spyOn(await import('../alert'), 'alertConfirm').mockResolvedValue(true)
            const read = vi.spyOn(app.runtime.store, 'readConversation')
            try {
                const entry = {
                    key: 'Synthetic', secondkey: '', insertorder: 100, comment: '', content: 'Imported lore',
                    mode: 'normal' as const, alwaysActive: false, selective: false,
                }
                expect(await appendCharacterLorebook(ownerId, [entry])).toBe(true)
                const desc = 'Updated through RisuAccess'
                await new CharacterHandler().setCharacterInfo(ownerId, { description: desc })
                expect(read.mock.calls, 'unexpected full conversation load').toEqual([])
                expect(app.runtime.getSelectedConversationMode()).toBe('windowed')
                expect(app.runtime.captureSelectedConversationTarget()).toMatchObject({
                    characterId: ownerId, conversationId: selectedId,
                })
                const expected = { globalLore: [entry], desc }
                expect(app.getDatabase().characters[0]).toMatchObject(expected)
                const reader = await reopen()
                expect((await reader.readCharacter(ownerId))?.value).toMatchObject(expected)
                expect((await reader.readConversation(ownerId, selectedId))?.value.message).toEqual(history)
                expect(saveFailures).toEqual([])
            } finally {
                read.mockRestore()
                confirm.mockRestore()
            }
        })
    })

    it.each(['routine', 'plugin', 'binding', 'preset', 'settings only'] as const)(
        'continues saving a moved reply across a %s setting commit and character switch', async (route) => {
            await withWindowedWriters(async ({ app, history, reopen, window, splice, saveFailures }) => {
                const { runtime, stores } = app
                const { captureGenerationConversationOperation } = await import('../process/generationConversationOperation')
                const controller = window(history.length, [])
                const partial = { chatId: 'reply', role: 'char', data: 'first' } as Message
                const output = captureGenerationConversationOperation({
                    session: null, getCurrentSession: () => null, chat: controller.chat,
                    getCurrentChat: () => controller.chat, append: partial, windowedController: controller,
                })
                await runtime.flushPendingData('store-first-chunk')
                const setting = 'Synthetic setting changed during a move'
                const commit = runtime.store.commit.bind(runtime.store)
                let moved = false
                vi.spyOn(runtime.store, 'commit').mockImplementation(async (request) => {
                    if (!moved) {
                        moved = true
                        await splice(history.length - 1, 2, [partial, history.at(-1)!])
                        if (route !== 'settings only') expect(output.commitData('second')).toBe(true)
                    }
                    return commit(request)
                })

                if (route === 'binding') {
                    const { updateChatBinding } = await import('../chatBindings.svelte')
                    await updateChatBinding(app.getDatabase().characters[0].chats[0], { note: setting })
                }
                else if (route === 'preset') await runtime.mutatePersistentPresets('rename-preset', (state) => { state.presets[0].name = setting })
                else if (route === 'routine') {
                    stores.DBState.db.loreBookDepth = 7
                    runtime.markPersistentDataDirty(1)
                    await runtime.flushPendingData('save-setting')
                } else await runtime.commitPersistentUnitIntent('plugin-setting', [
                    { key: JSON.stringify(['root', 'loreBookDepth']), type: 'set', value: 7 },
                ])
                expect(moved).toBe(true)
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                if (route !== 'settings only') expect(output.commitData('complete')).toBe(true)
                output.release()
                controller.release()
                await runtime.flushPendingData('save-reply')
                const expected = [...history.slice(0, -1), {
                    ...partial, data: route === 'settings only' ? 'first' : 'complete',
                }, history.at(-1)!]
                const appendDuringNextCommit = (id: string) => {
                    vi.mocked(runtime.store.commit).mockImplementationOnce(async request => {
                        const result = await commit(request)
                        const append = window(expected.length, [])
                        const next: Message = { role: 'char', data: id, chatId: id }
                        expect(append.applyRange(0, 0, [next], 'append')).toBe(true)
                        append.release()
                        expected.push(next)
                        return result
                    })
                }
                if (route === 'settings only') {
                    const source = runtime.getActiveConversationViewportSource()!
                    await source.ensureRange({ startIndex: history.length - 1, limit: 2, reason: 'viewport' })
                    expect([history.length - 1, history.length].map(i => source.snapshot().rowAt(i)?.message)).toEqual(expected.slice(-2))
                    appendDuringNextCommit('reply-during-setting')
                }
                await runtime.commitPersistentUnitIntent('second-setting', [
                    { key: JSON.stringify(['root', 'loreBookToken']), type: 'set', value: 987 },
                ])
                if (route === 'settings only') {
                    stores.DBState.db.maxResponse = 231
                    runtime.markPersistentDataDirty(1)
                    appendDuringNextCommit('reply-during-flush')
                    await runtime.flushPendingData('streaming-save')
                    expect(expected.slice(-2).map(message => message.chatId)).toEqual(['reply-during-setting', 'reply-during-flush'])
                }
                expect(await app.characters.changeChar(1)).toBe(true)
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
                expect(get(app.localSaveFailure)).toBeNull()
                const reader = await reopen()
                const stored = (await reader.readConversation(ownerId, selectedId))!.value
                expect(stored.message).toEqual(expected)
                const root = (await reader.readRoot()).value
                expect(root.loreBookToken).toBe(987)
                expect(saveFailures).toEqual([])
                if (route === 'binding') expect(stored.note).toBe(setting)
                else if (route === 'preset') expect((await reader.queryPresets()).items[0].name).toBe(setting)
                else expect(root.loreBookDepth).toBe(7)
            })
        },
    )
    it.each(['before', 'after', 'cancel', 'retry'] as const)(
        'retains edits after freezing an append while a second writer appends (%s)', async (timing) => {
            await withWindowedWriters(async ({ app, history, reopen, window, splice }) => {
                const { runtime } = app
                const controller = window(history.length, [])
                const first: Message = { role: 'char', data: 'first chunk', chatId: 'first' }
                const next: Message = { role: 'user', data: 'next local', chatId: 'next' }
                const remote: Message = { role: 'user', data: 'remote', chatId: 'remote' }
                const full = { ...first, data: 'third chunk' }
                expect(controller.applyRange(0, 0, [first], 'append')).toBe(true)

                const commit = runtime.store.commit.bind(runtime.store)
                vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async (request) => {
                    expect(controller.applyRange(0, 1, [{ ...first, data: 'second chunk' }], 'edit')).toBe(true)
                    expect(controller.applyRange(0, 1, [full], 'edit')).toBe(true)
                    expect(controller.applyRange(1, 0, [next], 'append')).toBe(true)
                    if (timing === 'cancel') expect(controller.applyRange(0, 1, [], 'replace-range')).toBe(true)
                    if (timing === 'retry') throw new Error('Synthetic quota failure')
                    if (timing === 'before') await splice(history.length, 0, [remote])
                    const result = await commit(request)
                    if (timing !== 'before') await splice(history.length + 1, 0, [remote])
                    return result
                })
                if (timing === 'retry') {
                    await expect(runtime.flushPendingDataLocally('save')).rejects.toThrow('Synthetic quota failure')
                    const reader = await reopen()
                    expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(history)
                    await splice(history.length, 0, [remote])
                    await runtime.flushPendingDataLocally('save-failure-retry')
                } else await runtime.flushPendingDataLocally('save')
                controller.release()

                const expected = timing === 'after' ? [full, remote, next]
                    : timing === 'cancel' ? [remote, next] : [remote, full, next]
                const reader = await reopen()
                expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual([...history, ...expected])
                const edit = window(history.length + expected.length - 1, [next])
                const edited = { ...next, data: 'later edit' }
                expect(edit.applyRange(0, 1, [edited], 'edit')).toBe(true)
                edit.release()
                await runtime.flushPendingDataLocally('later-edit')
                expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual([
                    ...history, ...expected.slice(0, -1), edited,
                ])
                expect(get(app.localSaveFailure)).toBeNull()
                expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            })
        },
    )

    it('replans the same row across two consecutive revision conflicts, including a page boundary', async () => {
        await withWindowedWriters(async ({ app, history, window, splice, reopen }) => {
            const controller = window(127, history.slice(127))
            const edited = { ...history[127], data: 'local edit at page boundary' }
            expect(controller.applyRange(0, 1, [edited], 'edit')).toBe(true)
            const rows = [...history]
            let moves = 0
            const commit = app.runtime.store.commit.bind(app.runtime.store)
            vi.spyOn(app.runtime.store, 'commit').mockImplementation(async (request) => {
                if (moves < 2) {
                    const index = 127 + moves++
                    const pair = [rows[index + 1], rows[index]]
                    await splice(index, 2, pair)
                    rows.splice(index, 2, ...pair)
                }
                return commit(request)
            })
            await app.runtime.flushPendingDataLocally('save-edit')
            expect(moves).toBe(2)
            rows[129] = edited
            const reader = await reopen()
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(rows)
            expect(get(app.localSaveFailure)).toBeNull()
            controller.release()
        })
    })

    it.each([
        ['receive', 'successful projection'], ['deferred drain', 'successful projection'],
        ['receive', 'failed projection read'], ['deferred drain', 'failed projection read'],
    ] as const)('rebases an unsaved reply moved by a %s with a %s', async (phase, projection) => {
        await withWindowedWriters(async ({ app, history, window, splice, reopen }) => {
            const { runtime } = app
            const controller = window(history.length - 1, history.slice(-1))
            await controller.prepareTarget?.(0)
            const edited = { ...history.at(-1)!, data: 'chunk during sync apply' }
            // IndexedDB has no native LWW transport. Apply the inbound rows on the second connection.
            const apply = async () => {
                expect(controller.applyRange(0, 1, [edited], 'edit')).toBe(true)
                const result = await splice(history.length - 2, 2, [history.at(-1)!, history.at(-2)!])
                if (projection === 'failed projection read') {
                    vi.spyOn(runtime.store, 'acquireRevision').mockRejectedValueOnce(new Error('Synthetic sync projection failure'))
                }
                return { ...result, affectedKeys: [JSON.stringify(['messages', ownerId, selectedId])], heldKeys: [], deferredKeys: [] }
            }
            let sync: Promise<unknown>
            if (phase === 'receive') {
                runtime.store.lwwStageReceive = async () => {}
                runtime.store.lwwApplyReceive = apply
                runtime.store.lwwFinishReceive = async () => {}
                sync = runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'synthetic', changes: [],
                    progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
            } else {
                runtime.store.lwwBindingState = async () => ({ targetAuthority: '1' })
                runtime.store.lwwDrainDeferred = apply
                sync = runtime.drainLwwDeferred()
            }
            if (projection === 'failed projection read') {
                await expect(sync).rejects.toThrow('Synthetic sync projection failure')
                if (runtime.pendingWorkingSetRefreshRevision !== null) await runtime.retryCommittedWorkingSetRefresh()
            } else await sync
            await runtime.flushPendingDataLocally('save-after-sync')
            const reader = await reopen()
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual([
                ...history.slice(0, -2), edited, history.at(-2)!,
            ])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(get(app.localSaveFailure)).toBeNull()
            controller.release()
        })
    })

    it.each([
        ['the character', ['character', ownerId, 'name']],
        ['the other chat', ['conversation', ownerId, 'sibling-chat', 'name']],
    ] as const)('saves a chat-list change made while a new name of %s is received, and what follows it', async (_, key) => {
        await withWindowedWriters(async ({ app, other, reopen, saveFailures }) => {
            const { runtime, stores } = app
            runtime.store.lwwStageReceive = async () => {}
            runtime.store.lwwFinishReceive = async () => {}
            // IndexedDB has no native LWW transport. Apply the received name on the second connection.
            runtime.store.lwwApplyReceive = async () => {
                const unit = { key: JSON.stringify(key), type: 'set', value: 'Renamed elsewhere' } as const
                const { revision } = await other.commit({ expectedRevision: (await other.readRoot()).revision, unitMutations: [unit] })
                expect(runtime.editWindowedChatList(runtime.captureSelectedConversationTarget()!, (candidate) => {
                    candidate.chats[0].name = 'Renamed in the list'
                    return null
                }).kind).toBe('applied')
                return { revision, affectedKeys: [unit.key], heldKeys: [], deferredKeys: [] }
            }
            await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'synthetic', changes: [],
                progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
            await runtime.flushPendingData('list-edit')

            stores.DBState.db.username = 'Changed afterwards'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingData('later-change')
            expect(saveFailures).toEqual([])
            const reader = await reopen()
            const expected = { character: `Synthetic ${ownerId}`, sibling: 'Synthetic chat',
                [key[0] === 'character' ? 'character' : 'sibling']: 'Renamed elsewhere' }
            expect((await reader.readRoot()).value.username).toBe('Changed afterwards')
            expect((await reader.readCharacter(ownerId))?.value.name).toBe(expected.character)
            expect((await reader.readConversation(ownerId, selectedId))?.value.name).toBe('Renamed in the list')
            expect((await reader.readConversation(ownerId, 'sibling-chat'))?.value.name).toBe(expected.sibling)
            const live = stores.DBState.db.characters[0]
            expect([live.name, live.chats[0].name, live.chats[1].name])
                .toEqual([expected.character, 'Renamed in the list', expected.sibling])
            expect(await runtime.activateConversation('sibling-chat')).toBe(true)
        })
    })

    it('keeps a later remote note after projecting a different sync unit against a newer head', async () => {
        await withWindowedWriters(async ({ app, other }) => {
            const { runtime } = app
            const rootKey = JSON.stringify(['root', 'loreBookDepth'])
            const noteKey = JSON.stringify(['conversation', ownerId, selectedId, 'note'])
            runtime.store.lwwBindingState = async () => ({ targetAuthority: '1' })
            runtime.store.lwwDrainDeferred = async () => {
                const result = await other.commit({ expectedRevision: (await other.readRoot()).revision,
                    unitMutations: [{ key: rootKey, type: 'set', value: 99 }] })
                await other.commit({ expectedRevision: result.revision,
                    unitMutations: [{ key: noteKey, type: 'set', value: 'First remote note' }] })
                return { ...result, affectedKeys: [rootKey], heldKeys: [], deferredKeys: [] }
            }
            await runtime.drainLwwDeferred()
            expect(app.getDatabase().characters[0].chats[0].note).toBe('First remote note')
            await other.commit({ expectedRevision: (await other.readRoot()).revision,
                unitMutations: [{ key: noteKey, type: 'set', value: 'Second remote note' }] })
            await runtime.flushPendingDataLocally('flush-after-sync')
            expect((await other.readConversationMetadata(ownerId, selectedId))!.value.conversation.note).toBe('Second remote note')
        })
    })

    it('recovers a durable append when reading the newer store head fails before the next chunk can be saved', async () => {
        await withWindowedWriters(async ({ app, history, window, other, splice }) => {
            const { runtime } = app
            const controller = window(history.length, [])
            const first: Message = { role: 'char', data: 'first chunk', chatId: 'reply' }
            const full = { ...first, data: 'last chunk' }
            const remote: Message = { role: 'user', data: 'other writer', chatId: 'remote' }
            expect(controller.applyRange(0, 0, [first], 'append')).toBe(true)
            const commit = runtime.store.commit.bind(runtime.store)
            const writes = vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async request => {
                const result = await commit(request)
                expect(controller.applyRange(0, 1, [full], 'edit')).toBe(true)
                await splice(history.length + 1, 0, [remote])
                vi.spyOn(runtime.store, 'acquireRevision').mockRejectedValueOnce(new Error('Synthetic projection read failure'))
                return result
            })
            await expect(runtime.flushPendingDataLocally('save')).rejects.toThrow('Synthetic projection read failure')
            const read = async () => (await other.readConversation(ownerId, selectedId))!.value.message
            expect(await read()).toEqual([...history, first, remote])
            await runtime.flushPendingDataLocally('save-failure-retry')
            expect(await read()).toEqual([...history, full, remote])
            const retryRows = writes.mock.calls.slice(1).flatMap(([request]) => (request.conversations ?? [])
                .flatMap(mutation => mutation.type === 'replace-range' ? mutation.messages : []))
            expect(retryRows).not.toContainEqual(first)
            expect(get(app.localSaveFailure)).toBeNull()
            controller.release()
        })
    })

    it.each(['newer head', 'metadata read failure', 'unit projection read failure'] as const)('projects every committed unit after a %s', async (timing) => {
        await withWindowedWriters(async ({ app, history, window, splice, reopen }) => {
            const { runtime } = app
            const controller = window(history.length - 1, history.slice(-1))
            await controller.prepareTarget?.(0)
            const { captureGenerationConversationOperation } = await import('../process/generationConversationOperation')
            const output = captureGenerationConversationOperation({
                session: null, getCurrentSession: () => null, chat: controller.chat, getCurrentChat: () => controller.chat,
                continueLast: true, windowedController: controller,
            })
            const chunk = { ...history.at(-1)!, data: 'continued after unit commit' }
            const remote: Message = { role: 'user', data: 'later append', chatId: 'remote' }
            const commit = runtime.store.commit.bind(runtime.store)
            vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async (input) => {
                const result = await commit(input)
                expect(output.commitData(chunk.data)).toBe(true)
                if (timing === 'newer head') await splice(history.length, 0, [remote])
                else vi.spyOn(runtime.store, 'acquireRevision').mockRejectedValueOnce(new Error('Synthetic read failure'))
                return result
            })
            const originalNote = app.getDatabase().characters[0].chats[0].note
            const intent = runtime.commitPersistentUnitIntent('mixed-units', [
                ...(timing === 'unit projection read failure' ? [] : [
                    { key: JSON.stringify(['conversation', ownerId, selectedId, 'note']), type: 'set' as const, value: 'changed during output' },
                ]),
                { key: JSON.stringify(['root', 'loreBookDepth']), type: 'set', value: 99 },
            ])
            if (timing === 'newer head') await intent
            else await expect(intent).rejects.toThrow('Synthetic read failure')
            if (runtime.pendingWorkingSetRefreshRevision !== null) await runtime.retryCommittedWorkingSetRefresh()
            await runtime.flushPendingDataLocally('retry-after-unit-commit')
            expect(app.getDatabase().loreBookDepth).toBe(99)
            const note = timing === 'unit projection read failure' ? originalNote : 'changed during output'
            expect(app.getDatabase().characters[0].chats[0].note).toBe(note)
            const reader = await reopen()
            expect((await reader.readRoot()).value.loreBookDepth).toBe(99)
            expect((await reader.readConversation(ownerId, selectedId))!.value).toMatchObject({
                note,
                message: [...history.slice(0, -1), chunk, ...(timing === 'newer head' ? [remote] : [])],
            })
            expect(output.commitData('final chunk after retry')).toBe(true)
            await runtime.flushPendingDataLocally('save-later-chunk')
            expect((await reader.readConversation(ownerId, selectedId))!.value.message[history.length - 1].data).toBe('final chunk after retry')
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(get(app.localSaveFailure)).toBeNull()
            output.release()
            controller.release()
        })
    })

    it('saves an append at the new tail when another connection commits before the first projection read', async () => {
        await withWindowedWriters(async ({ app, history, window, reopen, splice }) => {
            const local: Message = { role: 'char', data: 'local', chatId: 'local' }
            const remote: Message = { role: 'user', data: 'remote', chatId: 'remote' }
            const controller = window(history.length, [])
            expect(controller.applyRange(0, 0, [local], 'append')).toBe(true)
            await splice(history.length, 0, [remote])
            await app.runtime.flushPendingDataLocally('save')
            const reader = await reopen()
            expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual([...history, remote, local])
            expect(app.runtime.pendingWorkingSetRefreshRevision).toBeNull()
            controller.release()
        })
    })

    it('persists onboarding answers across a concurrent variable edit without loading history', async () => {
        await withWindowedWriters(async ({ app, window, history, other, reopen, saveFailures }) => {
            const { captureOnboardingTarget, finishOnboarding } = await import('../chatBindings.svelte')
            const { runtime } = app
            const draft = window(history.length, [])
            draft.chat.scriptstate = { $count: 7, $flag: true, $route: '2' }
            expect(draft.applyRange(0, 0, [], 'update-metadata')).toBe(true)
            draft.release()
            await runtime.flushPendingData('settle-variables')
            const target = captureOnboardingTarget()!
            const remote = await other.commit({ expectedRevision: runtime.revision, unitMutations: [{
                key: JSON.stringify(['conversation', ownerId, selectedId, 'scriptstate']),
                type: 'set', value: { $count: 7, $flag: false, $route: 'remote', $added: 'keep' },
            }] })
            const read = vi.spyOn(runtime.store, 'readConversation')
            const acquire = runtime.store.acquireRevision.bind(runtime.store)
            const leasedRead = vi.fn()
            const leases = vi.spyOn(runtime.store, 'acquireRevision').mockImplementation(async revision => {
                const lease = await acquire(revision)
                const original = lease.readConversation.bind(lease)
                lease.readConversation = (...args) => {
                    leasedRead()
                    return original(...args)
                }
                return lease
            })
            try {
                const answers = new Map([['route', '2'], ['tags', '["x","y"]']])
                const result = await finishOnboarding(target, answers)
                expect(read, 'onboarding avoids full history reads').not.toHaveBeenCalled()
                expect(leasedRead).not.toHaveBeenCalled()
                expect(result).toBe('applied')
                const reader = await reopen()
                const stored = (await reader.readConversation(ownerId, selectedId))!.value
                const expected = { $count: 7, $flag: false, $route: '2', $added: 'keep', $tags: '["x","y"]' }
                expect(stored.scriptstate, 'onboarding persists keyed answers').toEqual(expected)
                expect(stored.onboardingDone).toBe(true)
                expect(stored.message).toEqual(history)
                expect(runtime.getSelectedConversationMode()).toBe('windowed')
                expect(target.conversation).toMatchObject({ scriptstate: expected, onboardingDone: true })
                await runtime.flushPendingData('after-onboarding')
                expect((await reader.readRoot()).revision).toBe(remote.revision + 1)
                expect(saveFailures).toEqual([])
            } finally {
                leases.mockRestore()
                read.mockRestore()
            }
        })
    })

    it('reconciles selection when a conditional binding finds the clean selected conversation deleted', async () => {
        await withWindowedWriters(async ({ app, other }) => {
            const { updateChatBinding } = await import('../chatBindings.svelte')
            const selected = app.getDatabase().characters[0].chats[0]
            await other.commit({ expectedRevision: (await other.readRoot()).revision,
                conversations: [{ type: 'delete', characterId: ownerId, conversationId: selectedId }] })
            await updateChatBinding(selected, { note: 'Discarded note' }, { note: selected.note })
            await app.runtime.flushPendingDataLocally('after-missing-binding')
            await vi.waitFor(() => expect(app.runtime.captureSelectedConversationTarget()).toMatchObject({
                characterId: ownerId, conversationId: 'sibling-chat',
            }))
            expect(await other.readConversationMetadata(ownerId, selectedId)).toBeNull()
            expect((await other.readConversationMetadata(ownerId, 'sibling-chat'))!.value.conversation.note).toBe('')
        })
    })

    it.each([
        ['character', 'flush'], ['conversation', 'flush'], ['conversation and sibling', 'flush'],
        ['conversation and sibling', 'sync projection'],
    ] as const)('drops a dirty reply and a late chunk when the other writer deletes its %s during %s', async (kind, phase) => {
        await withWindowedWriters(async ({ app, history, window, other }) => {
            const { runtime } = app
            const { captureGenerationConversationOperation } = await import('../process/generationConversationOperation')
            const controller = window(history.length, [])
            const output = captureGenerationConversationOperation({
                session: null, getCurrentSession: () => null, chat: controller.chat, getCurrentChat: () => controller.chat,
                append: { role: 'char', data: 'partial', chatId: 'deleted-owner-reply' }, windowedController: controller,
            })
            const removeOwner = async () => {
                const expectedRevision = (await other.readRoot()).revision
                if (kind === 'character') await other.commit({ expectedRevision, deleteCharacterIds: [ownerId] })
                else if (kind === 'conversation') await other.commit({ expectedRevision, conversations: [{ type: 'delete', characterId: ownerId, conversationId: selectedId }] })
                else await other.commit({ expectedRevision, conversations: [
                    { type: 'delete', characterId: ownerId, conversationId: selectedId },
                    { type: 'delete', characterId: ownerId, conversationId: 'sibling-chat' },
                    { type: 'replace-range', characterId: ownerId, conversationId: 'remaining', configuredIndex: 0,
                        start: 0, deleteCount: 0, messages: [], conversation: { id: 'remaining', name: 'Remaining', note: '', localLore: [] } },
                ] })
            }
            if (phase === 'sync projection') {
                const rootKey = JSON.stringify(['root', 'loreBookDepth'])
                runtime.store.lwwBindingState = async () => ({ targetAuthority: '1' })
                runtime.store.lwwDrainDeferred = async () => {
                    const result = await other.commit({ expectedRevision: (await other.readRoot()).revision,
                        unitMutations: [{ key: rootKey, type: 'set', value: 7 }] })
                    expect(output.commitData('chunk during sync')).toBe(true)
                    await removeOwner()
                    return { ...result, affectedKeys: [rootKey], heldKeys: [], deferredKeys: [] }
                }
                await runtime.drainLwwDeferred()
                expect(app.getDatabase().loreBookDepth).toBe(7)
            } else {
                const commit = runtime.store.commit.bind(runtime.store)
                vi.spyOn(runtime.store, 'commit').mockImplementationOnce(async request => {
                    await removeOwner()
                    return commit(request)
                })
                await runtime.flushPendingDataLocally('owner-deleted')
            }
            expect(output.commitData('late chunk')).toBe(false)
            await runtime.flushPendingDataLocally('late-chunk')
            if (kind === 'character') {
                expect(await other.readCharacter(ownerId)).toBeNull()
                expect(get(app.stores.selectedCharID)).toBe(-1)
                expect(runtime.captureSelectedConversationTarget()).toBeNull()
            } else {
                expect(get(app.stores.selectedCharID)).toBe(0)
                const expectedChat = kind === 'conversation' ? 'sibling-chat' : 'remaining'
                await vi.waitFor(() => expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: ownerId, conversationId: expectedChat }))
                expect(app.getDatabase().characters[0].chats.map(chat => chat.id)).toEqual([expectedChat])
                expect((await other.readConversation(ownerId, expectedChat))!.value.message).toEqual([])
            }
            await runtime.commitPersistentUnitIntent('save-after-removal', [{ key: JSON.stringify(['root', 'loreBookDepth']), type: 'set', value: 11 }])
            expect((await other.readRoot()).value.loreBookDepth).toBe(11)
            expect(await other.readConversation(ownerId, selectedId)).toBeNull()
            expect(get(app.localSaveFailure)).toBeNull()
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            output.release()
            controller.release()
        })
    })

    it('opens legacy rows unchanged and assigns an ID only to edited unidentified rows on a proved base', async () => {
        const history = storedHistory()
        delete history[127].chatId
        history[128].chatId = ''
        history[129].chatId = history[130].chatId
        await withWindowedWriters(async ({ app, window, other }) => {
            const read = async () => (await other.readConversation(ownerId, selectedId))!.value.message
            expect(await read()).toEqual(history)
            expect((await other.materializeDatabase()).characters[0].chats[0].message).toEqual(history)
            const controller = window(127, history.slice(127))
            for (const local of [0, 1, 3]) {
                expect(controller.applyRange(local, 1, [{ ...history[127 + local], data: 'local ' + local }], 'edit')).toBe(true)
            }
            await app.runtime.flushPendingDataLocally('save-legacy-rows')
            const expected = [...history]
            expected[127] = { ...history[127], data: 'local 0', chatId: expect.stringMatching(/\S/) }
            expected[128] = { ...history[128], data: 'local 1', chatId: expect.stringMatching(/\S/) }
            expected[130] = { ...history[130], data: 'local 3' }
            const stored = await read()
            expect(stored).toEqual(expected)
            expect(stored[127].chatId).not.toBe(stored[128].chatId)
            controller.release()
        }, history)
    })

    it.each(['missing ID', 'empty ID', 'duplicate removed', 'duplicate introduced', 'target deleted',
        'split reorder', 'tail splice', 'append collision', 'rewrite ID'] as const)(
        'saves independent work across a competing change (%s)', async (kind) => {
            const history = storedHistory()
            const start = history.length - 4
            if (kind === 'missing ID') delete history[start].chatId
            if (kind === 'empty ID') history[start].chatId = ''
            if (kind === 'duplicate removed') history[start + 1].chatId = history[start].chatId
            await withWindowedWriters(async ({ app, window, splice, reopen, saveFailures }) => {
                const controller = window(start, history.slice(start))
                const expected = [...history]
                const changed = { ...history[start], data: 'local edit', ...(kind === 'rewrite ID' ? { chatId: 'rewritten' } : {}) }
                const extra: Message = { role: 'user', data: 'local append', chatId: 'new-id' }
                // The splice owns the tail group. Put its independent edit just before that group.
                const unaffectedIndex = kind === 'tail splice' ? 0 : 3
                const independentEdit = { ...history[start + unaffectedIndex], data: 'independent edit' }
                expect(controller.applyRange(unaffectedIndex, 1, [independentEdit], 'edit')).toBe(true)
                if (kind === 'split reorder') {
                    expect(controller.applyRange(0, 2, [history[start + 1], history[start]], 'replace-range')).toBe(true)
                } else if (kind === 'tail splice') {
                    expect(controller.applyRange(2, 2, [extra], 'replace-range')).toBe(true)
                } else if (kind === 'append collision') {
                    expect(controller.applyRange(4, 0, [extra], 'append')).toBe(true)
                } else {
                    expect(controller.applyRange(0, 1, [changed], 'edit')).toBe(true)
                }
                const commit = app.runtime.store.commit.bind(app.runtime.store)
                vi.spyOn(app.runtime.store, 'commit').mockImplementationOnce(async (request) => {
                    const remoteSplice = async (index: number, count: number, rows: Message[]) => {
                        await splice(index, count, rows)
                        expected.splice(index, count, ...rows)
                    }
                    if (kind === 'duplicate removed' || kind === 'target deleted') await remoteSplice(start, 1, [])
                    else if (kind === 'duplicate introduced') await remoteSplice(start + 1, 1, [{ ...history[start + 1], chatId: history[start].chatId }])
                    else if (kind === 'split reorder' || kind === 'tail splice' || kind === 'append collision') {
                        await remoteSplice(kind === 'split reorder' ? start + 1 : history.length, 0, [
                            { ...extra, data: 'other writer', chatId: kind === 'append collision' ? extra.chatId : 'remote-row' },
                        ])
                    } else await remoteSplice(start, 2, [history[start + 1], history[start]])
                    return commit(request)
                })
                await app.runtime.flushPendingDataLocally('save-overlapping-changes')
                const match = expected.findIndex(message => message.chatId === independentEdit.chatId)
                expected[match] = independentEdit
                if (kind === 'rewrite ID') expected[start + 1] = changed
                expect(get(app.localSaveFailure)).toBeNull()
                expect(app.runtime.pendingWorkingSetRefreshRevision).toBeNull()
                const reader = await reopen()
                expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual(expected)
                controller.release()
                const append = window(expected.length, [])
                const next = { ...extra, chatId: 'after-overlap' }
                expect(append.applyRange(0, 0, [next], 'append')).toBe(true)
                append.release()
                await app.runtime.flushPendingDataLocally('after-overlap')
                expect((await reader.readConversation(ownerId, selectedId))!.value.message).toEqual([...expected, next])
                expect(saveFailures).toEqual([])
            }, history)
        },
    )

    it('keeps the saved body of a summarized chat when it moves into a folder', async () => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        const ownerId = 'edited-owner'
        const selectedId = `${ownerId}-chat`
        const otherId = `${ownerId}-other`
        const reader = new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange)
        const library = syntheticLibrary('character')
        const owner = library.characters[0] as character
        const otherLore = [{ key: 'other', comment: 'Other lore', content: 'kept', mode: 'normal', insertorder: 100, alwaysActive: false, secondkey: '', selective: false }]
        owner.chats.push({
            id: otherId,
            name: 'Other chat',
            note: 'Other note',
            localLore: otherLore,
            message: [{ role: 'user', data: 'Other history' }],
        } as unknown as Chat)
        owner.chatFolders = [{ id: 'folder-a', name: 'Folder A', folded: false }] as character['chatFolders']
        try {
            const { stores, runtime, characters, chatListRows } = await bootProductionApp(indexedDB, library)
            const selected = () => stores.DBState.db.characters[get(stores.selectedCharID)] as character
            expect(await characters.changeChar(
                stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === ownerId),
            )).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            const other = selected().chats.find((chat) => chat.id === otherId)!
            // The resident copy is a summary without the saved note, lore or messages.
            expect(other).toMatchObject({ note: '', localLore: [], message: [] })
            const readConversation = vi.spyOn(runtime.store, 'readConversation')

            expect(await characters.editSelectedChatList(ownerId, 'reorder-chats', (character) => {
                const chats = chatListRows.orderChatsByDroppedRows(character.chats, [
                    { id: selectedId, folderId: null },
                    { id: otherId, folderId: 'folder-a' },
                ])
                if (!chats) return false
                character.chats = chats
                return null
            })).toBe(true)
            await runtime.flushPendingData('exit')
            expect(readConversation).not.toHaveBeenCalled()

            await reader.open()
            expect((await reader.readConversation(ownerId, otherId))?.value).toMatchObject({
                folderId: 'folder-a',
                note: 'Other note',
                localLore: otherLore,
                message: [{ role: 'user', data: 'Other history' }],
            })

            // The sidebar summary read after a restart shows the chat in its folder.
            const rebooted = await bootProductionApp(indexedDB)
            expect(await rebooted.characters.changeChar(
                rebooted.stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === ownerId),
            )).toBe(true)
            const reopened = rebooted.stores.DBState.db.characters[get(rebooted.stores.selectedCharID)] as character
            expect(reopened.chats.map((chat) => [chat.id, chat.folderId ?? null])).toEqual([
                [selectedId, null],
                [otherId, 'folder-a'],
            ])
            await rebooted.runtime.flushPendingData('exit')
        } finally {
            Object.assign(globalThis, previousGlobals)
        }
    })
    it('persists edits after committed replacement and captures only the active production working set', async () => {
        const indexedDB = new IDBFactory()
        const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
        let app: ProductionApp | undefined
        try {
            app = await bootProductionApp(indexedDB, syntheticLibrary('character'))
            const selectOwner = async () => {
                expect(await app!.characters.changeChar(app!.stores.DBState.db.characters.findIndex(item => item.chaId === 'edited-owner'))).toBe(true)
            }
            await selectOwner()
            const inactiveIndex = app.stores.DBState.db.characters.findIndex(item => item.chaId === 'second-character')
            const inactive = app.stores.DBState.db.characters[inactiveIndex]
            // A non-plain test object retains its guard without Svelte replacing its descriptor.
            const guarded = Object.defineProperties(Object.create({}), Object.getOwnPropertyDescriptors(inactive))
            Object.defineProperty(guarded, 'chats', { configurable: true, enumerable: true, get: () => { throw new Error('inactive production capture') } })
            app.stores.DBState.db.characters[inactiveIndex] = guarded
            try {
                app.stores.DBState.db.username = 'Captured without inactive traversal'
                app.runtime.markPersistentDataDirty(1)
                await app.runtime.flushPendingDataLocally('synthetic-capture')
                expect((await app.runtime.store.readRoot()).value.username).toBe('Captured without inactive traversal')
            } finally { app.stores.DBState.db.characters[inactiveIndex] = inactive }

            const replacement = syntheticLibrary('character')
            replacement.characters[0].chats[0].message[0].data = 'Committed replacement'
            const compatibility = await app.runtime.acquireCompleteConversation('replacement-compatibility')
            try {
                const outcome = await app.runtime.replacePersistentDatabase(replacement, 'synthetic-replacement', { authoritative: true })
                expect(outcome.projection).toBe('applied')
            } finally { compatibility.release() }
            await selectOwner()
            const next = await app.runtime.acquireCompleteConversation('post-replacement-edit')
            const row = next.session.readRange(0, 1)
            expect(row.messages[0].data).toBe('Committed replacement')
            next.session.edit(row.locators[0], { ...row.messages[0], data: 'Edit after replacement' })
            await app.runtime.acknowledgeGenerationCompletion(app.runtime.getStorageAuthorityEpoch())
            next.release()
            await app.runtime.flushPendingData('exit')
            app = await bootProductionApp(indexedDB)
            await selectOwner()
            const reopened = await app.runtime.acquireCompleteConversation('reopen-contract')
            expect(reopened.session.readRange(0, 8).messages.map(message => message.data)).toEqual(['Edit after replacement'])
            reopened.release()
        } finally {
            await app?.runtime.flushPendingData('exit')
            Object.assign(globalThis, previousGlobals)
        }
    }, 30_000)

})

async function withProductionApp(
    library: Database,
    run: (app: ProductionApp, reader: IndexedDbPersistentDataStore, indexedDB: IDBFactory) => Promise<void>,
) {
    const indexedDB = new IDBFactory()
    const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {})
    // The app of an earlier test would speak on it as another open tab, whose notice covers the app's own.
    vi.stubGlobal('BroadcastChannel', undefined)
    try {
        const app = await bootProductionApp(indexedDB, library)
        await run(app, new IndexedDbPersistentDataStore('risuai-persistent-data', indexedDB, IDBKeyRange), indexedDB)
        expect(consoleError.mock.calls.map((args) => args.map((value) =>
            value instanceof Error ? `${value.name}: ${value.message}` : String(value).slice(0, 200)))).toEqual([])
    } finally {
        consoleError.mockRestore()
        vi.unstubAllGlobals()
        Object.assign(globalThis, previousGlobals)
    }
}

describe('windowed bookmark list', () => {
    function library() {
        const db = syntheticLibrary('character')
        const chat = db.characters[0].chats[0]
        chat.message = storedHistory()
        chat.message[2].chatId = 'row-128'
        chat.bookmarks = ['row-128', 'row-3']
        chat.bookmarkNames = { 'row-128': 'Original', 'row-3': 'Keep' }
        return db
    }

    async function openList(app: ProductionApp, reader: IndexedDbPersistentDataStore) {
        const { runtime, stores } = app
        const ui = await import('../chatMessageUi')
        expect(await app.characters.changeChar(0)).toBe(true)
        await runtime.flushPendingData('settle-selection')
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        await reader.open()
        const context = {
            captureCurrent: () => {
                const character = stores.DBState.db.characters[get(stores.selectedCharID)]
                return character ? { character, conversation: character.chats[character.chatPage] } : null
            },
            getCurrentSession: () => runtime.getActiveConversationSession(),
            captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
            acquirePersistentRevision: (revision: number) => runtime.store.acquireRevision(revision),
            acquireCompleteConversation: runtime.acquireCompleteConversation.bind(runtime),
            getWindowedRuntime: () => runtime,
        }
        const query = () => ui.queryChatMessageTargetsByIdsWithStatus(context, ['row-128', 'row-3'], 'last')
        const { targets: [target, second] } = await query()
        expect(target).toMatchObject({ kind: 'persistent', absoluteIndex: 128 })
        return { context, target, second, query, ui }
    }

    it('renames and removes the same bookmark across saves without reading the whole conversation', async () => {
        const db = library()
        const history = structuredClone(db.characters[0].chats[0].message)
        await withProductionApp(db, async (app, reader) => {
            const { runtime } = app
            const { context, target, second, ui } = await openList(app, reader)
            const readConversation = vi.spyOn(runtime.store, 'readConversation')
            const acquire = context.acquirePersistentRevision
            const fullReads = vi.fn()
            context.acquirePersistentRevision = async revision => {
                const lease = await acquire(revision)
                const read = lease.readConversation.bind(lease)
                lease.readConversation = (...args) => {
                    fullReads()
                    return read(...args)
                }
                return lease
            }
            const renamed = await ui.renameCapturedBookmark(target, context, async name => name + ' renamed')
            expect(readConversation, 'unexpected full conversation load').not.toHaveBeenCalled()
            expect(renamed).toBe(true)
            const read = async () => (await reader.readConversation(ownerId, selectedId))!.value
            const next = await ui.renameCapturedBookmark(second, context, async name => {
                await runtime.flushPendingDataLocally('save-bookmark-name')
                expect((await read()).bookmarkNames).toEqual({ 'row-128': 'Original renamed', 'row-3': 'Keep' })
                return name + ' renamed'
            })
            expect(next, 'local save during bookmark prompt').toBe(true)
            await runtime.flushPendingDataLocally('save-second-bookmark-name')
            expect((await read()).bookmarkNames).toEqual({ 'row-128': 'Original renamed', 'row-3': 'Keep renamed' })
            expect(await ui.removeCapturedBookmark(target, context)).toBe(true)
            await runtime.flushPendingDataLocally('save-bookmark-removal')
            const stored = await read()
            expect(stored.bookmarks).toEqual(['row-3'])
            expect(stored.bookmarkNames).toEqual({ 'row-3': 'Keep renamed' })
            expect(stored.message).toEqual(history)
            expect(readConversation).not.toHaveBeenCalled()
            expect(fullReads).not.toHaveBeenCalled()
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
        })
    })

    it('rejects a bookmark removal when another writer changes the row after the pinned read', async () => {
        await withProductionApp(library(), async (app, reader) => {
            const { context, target, ui } = await openList(app, reader)
            const acquire = context.acquirePersistentRevision
            context.acquirePersistentRevision = async revision => {
                const lease = await acquire(revision)
                const release = lease.release.bind(lease)
                lease.release = async () => {
                    await release()
                    await reader.commit({ expectedRevision: revision, conversations: [{
                        type: 'replace-range', characterId: ownerId, conversationId: selectedId, start: 128,
                        deleteCount: 1, messages: [{ role: 'user', data: 'Other edit', chatId: 'other' }],
                    }] })
                }
                return lease
            }
            expect(await ui.removeCapturedBookmark(target, context), 'stale bookmark removal').toBe(false)
            await app.runtime.flushPendingDataLocally('stale-bookmark')
            const stored = (await reader.readConversation(ownerId, selectedId))!.value
            expect(stored.message[128].chatId).toBe('other')
            expect(stored.bookmarkNames?.['row-128']).toBe('Original')
            expect(stored.bookmarks).toContain('row-128')
            expect(app.runtime.getSelectedConversationMode()).toBe('windowed')
        })
    })

    it('follows the last duplicate in unsaved history and rejects the previous bookmark target', async () => {
        const db = library()
        const history = structuredClone(db.characters[0].chats[0].message)
        await withProductionApp(db, async (app, reader) => {
            const { context, target, query, ui } = await openList(app, reader)
            const shell = {
                ...cloneConversationMetadata(target.conversation), message: history.slice(target.absoluteIndex),
            } as Chat
            const writer = app.runtime.captureWindowedConversationMutationController(
                app.runtime.captureSelectedConversationTarget()!, shell, target.absoluteIndex,
            )!
            try {
                expect(writer.applyRange(0, 1, [], 'replace-range')).toBe(true)
                const { targets: [latest] } = await query()
                expect(latest?.absoluteIndex, 'last unsaved duplicate').toBe(2)
                expect(latest.message).toEqual(history[2])
                expect(await ui.removeCapturedBookmark(target, context)).toBe(false)
                await app.runtime.flushPendingDataLocally('save-duplicate-deletion')
                const stored = (await reader.readConversation(ownerId, selectedId))!.value
                expect(stored.message).toEqual([...history.slice(0, 128), ...history.slice(129)])
                expect(stored.bookmarks).toEqual(['row-128', 'row-3'])
                expect(stored.bookmarkNames).toEqual({ 'row-128': 'Original', 'row-3': 'Keep' })
            } finally {
                writer.release()
            }
        })
    })
})

describe('playground chat activation', () => {
    const playgroundId = '§playground'

    function playgroundLibrary(stored?: Partial<character>): Database {
        const library = syntheticLibrary('character')
        if (stored) {
            library.characters.push(Object.assign(
                syntheticCharacter(playgroundId, [{ role: 'char', data: 'Synthetic playground reply' }]),
                { name: 'Renamed playground', utilityBot: false, firstMessage: 'Synthetic greeting' },
                stored,
            ))
        }
        return library
    }

    // Opening the playground chat and leaving it through Home, as the Playground menu and the sidebar do.
    async function openAndLeavePlayground(app: ProductionApp, reader: IndexedDbPersistentDataStore) {
        const navigation = await import('../../lib/workingSetNavigation')
        expect(await navigation.activatePlaygroundCharacter()).toBe(true)
        expect(app.runtime.getSelectedConversationMode()).toBe('windowed')
        const selected = app.stores.DBState.db.characters[get(app.stores.selectedCharID)]
        expect(selected).toMatchObject({ chaId: playgroundId, name: 'assistant', utilityBot: true, firstMessage: '{{none}}' })
        expect(selected.trashTime).toBeUndefined()
        expect(await navigation.clearCharacterSelection()).toBe(true)
        expect(get(app.stores.selectedCharID)).toBe(-1)
        expect(get(app.localSaveFailure)).toBeNull()
        await reader.open()
        const stored = (await reader.readCharacter(playgroundId))?.value
        expect(stored).toMatchObject({ name: 'assistant', utilityBot: true, firstMessage: '{{none}}' })
        expect(stored?.trashTime).toBeUndefined()
        expect((await reader.readRoot()).value.characterOrder).not.toContain(playgroundId)
    }

    it('saves the playground fields on a character with a conversation and leaves it', async () => {
        await withProductionApp(playgroundLibrary({}), async (app, reader) => {
            await openAndLeavePlayground(app, reader)
        })
    })

    it('creates the playground character, saves it and leaves it', async () => {
        await withProductionApp(playgroundLibrary(), async (app, reader) => {
            await openAndLeavePlayground(app, reader)
        })
    })

    it('takes a trashed playground character out of the trash when the chat opens', async () => {
        await withProductionApp(playgroundLibrary({ trashTime: Date.now() - 60_000 }), async (app, reader) => {
            await openAndLeavePlayground(app, reader)
            const resident = app.stores.DBState.db.characters.find((value) => value.chaId === playgroundId)
            expect(resident?.trashTime).toBeUndefined()
        })
    })

    it('leaves the playground character out of a saved character order that lists it', async () => {
        await withProductionApp(playgroundLibrary({}), async (app, reader, indexedDB) => {
            await app.runtime.flushPendingData('exit')
            await reader.open()
            const root = await reader.readRoot()
            await reader.commit({
                expectedRevision: root.revision,
                root: {
                    ...root.value,
                    characterOrder: [
                        { id: 'synthetic-folder', name: 'Folder', color: '#ffffff', data: [playgroundId, 'second-character'] },
                        'edited-owner',
                        playgroundId,
                    ],
                },
            })
            const rebooted = await bootProductionApp(indexedDB)
            const listed = [{ id: 'synthetic-folder', name: 'Folder', color: '#ffffff', data: ['second-character'] }, 'edited-owner']
            expect(rebooted.stores.DBState.db.characterOrder).toEqual(listed)
            const navigation = await import('../../lib/workingSetNavigation')
            expect(await navigation.activatePlaygroundCharacter()).toBe(true)
            expect(await navigation.clearCharacterSelection()).toBe(true)
            expect(get(rebooted.localSaveFailure)).toBeNull()
            expect(rebooted.stores.DBState.db.characterOrder).toEqual(listed)
        })
    })
})

describe('pressing what is still open while something else opens', () => {
    type Press = 'other character' | 'open character' | 'other chat' | 'open chat' | 'home'

    async function openPresses(app: ProductionApp) {
        const { changeChatTo } = await import('../globalApi.svelte')
        const { clearCharacterSelection } = await import('../../lib/workingSetNavigation')
        const presses: Record<Press, () => Promise<boolean>> = {
            'other character': () => app.characters.changeChar(1),
            'open character': () => app.characters.changeChar(0),
            'other chat': () => changeChatTo('sibling-chat'),
            'open chat': () => changeChatTo(selectedId),
            home: () => clearCharacterSelection(),
        }
        return presses
    }

    function twoChatLibrary(): Database {
        const library = syntheticLibrary('character')
        library.characters[0].chats.push(syntheticCharacter('sibling', []).chats[0])
        return library
    }

    function shown(app: ProductionApp) {
        const selected = app.stores.DBState.db.characters[get(app.stores.selectedCharID)]
        return selected ? [selected.chaId, selected.chats[selected.chatPage].id] : null
    }

    function holdNext(store: ProductionApp['runtime']['store'], method: 'readConversationMetadata' | 'commit') {
        let resume = () => {}
        const held = new Promise<void>((resolve) => { resume = resolve })
        const run = store[method].bind(store) as (...args: unknown[]) => Promise<never>
        const calls = vi.spyOn(store, method).mockImplementationOnce(async (...args: unknown[]) => {
            await held
            return run(...args)
        })
        return { resume, started: () => vi.waitFor(() => expect(calls).toHaveBeenCalled()) }
    }

    const holdNextRead = (runtime: ProductionApp['runtime']) => holdNext(runtime.store, 'readConversationMetadata')

    it.each<[Press, Press, 'at once' | 'while it reads', 'windowed' | 'complete']>([
        ['other character', 'open character', 'at once', 'windowed'],
        ['other character', 'open character', 'while it reads', 'windowed'],
        ['other character', 'open character', 'while it reads', 'complete'],
        ['other character', 'open chat', 'while it reads', 'windowed'],
        ['other chat', 'open chat', 'at once', 'windowed'],
        ['other chat', 'open chat', 'while it reads', 'windowed'],
        ['other chat', 'open chat', 'while it reads', 'complete'],
        ['home', 'open character', 'at once', 'windowed'],
        ['home', 'open chat', 'at once', 'windowed'],
    ])('stays on it after %s, then %s, pressed %s, with a %s chat', async (first, second, timing, mode) => {
        await withProductionApp(twoChatLibrary(), async (app, reader) => {
            const { runtime, stores } = app
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            await runtime.flushPendingData('opened')
            // An open character panel holds the whole chat.
            const panel = mode === 'complete' ? await runtime.acquireCompleteConversation('synthetic-panel') : null
            expect(runtime.getSelectedConversationMode()).toBe(mode)
            // A row that leaving the chat has to save, as the composer appends it.
            const append = (data: string) => {
                const session = runtime.getActiveConversationSession()
                if (session) { session.append({ role: 'user', data, chatId: data }); return }
                const { totalMessages } = runtime.captureSelectedConversationAuthority()!
                const shell = stores.DBState.db.characters[0].chats[0]
                const chat = { ...cloneConversationMetadata(shell), message: [] } as Chat
                const controller = runtime.captureWindowedConversationMutationController(
                    runtime.captureSelectedConversationTarget()!, chat, totalMessages,
                )!
                try {
                    expect(controller.applyRange(0, 0, [{ role: 'user', data, chatId: data }], 'append')).toBe(true)
                } finally { controller.release() }
            }
            append('Synthetic row before the presses')

            const reading = timing === 'while it reads' ? holdNextRead(runtime) : null
            const older = press[first]()
            await reading?.started()
            expect(await press[second]()).toBe(true)
            reading?.resume()

            const opened = await older
            expect(shown(app)).toEqual([ownerId, selectedId])
            expect(opened).toBe(false)
            expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: ownerId, conversationId: selectedId })

            // What stayed open is still written to, saved and left as usual.
            append('Synthetic row after the presses')
            await runtime.flushPendingData('appended')
            expect(get(app.localSaveFailure)).toBeNull()
            await reader.open()
            expect((await reader.readConversation(ownerId, selectedId))?.value.message.slice(1)).toMatchObject([
                { data: 'Synthetic row before the presses' }, { data: 'Synthetic row after the presses' },
            ])
            panel?.release()
            expect(await press['other character']()).toBe(true)
            expect(shown(app)).toEqual(['second-character', 'second-character-chat'])
        })
    })

    it.each<[Press, Press, 'at once' | 'while it reads', 'silent' | 'refused with a notice']>([
        ['other character', 'open character', 'at once', 'silent'],
        ['other character', 'open character', 'while it reads', 'silent'],
        ['other chat', 'open chat', 'while it reads', 'silent'],
        ['home', 'open character', 'at once', 'refused with a notice'],
        ['home', 'open chat', 'at once', 'refused with a notice'],
    ])('stays on it after %s, then %s, pressed %s, while the app core answers (%s)', async (first, second, timing, notice) => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            const reservation = app.generation.reserveGeneration()!
            const endNavigation = app.generation.allowNativeGenerationNavigation(reservation)
            const notices: string[] = []
            const stopNotices = app.stores.alertStore.subscribe((alert) => { notices.push(alert.type) })
            try {
                const reading = timing === 'while it reads' ? holdNextRead(app.runtime) : null
                const older = press[first]()
                await reading?.started()
                expect(await press[second]()).toBe(true)
                reading?.resume()
                expect(await older).toBe(false)
                expect(shown(app)).toEqual([ownerId, selectedId])
                expect(notices.includes('toast')).toBe(notice !== 'silent')
            } finally {
                stopNotices()
                endNavigation()
                reservation.release()
            }
        })
    })

    it.each<[Press, Press, 'at once' | 'while it reads']>([
        ['other character', 'open character', 'at once'],
        ['other character', 'open character', 'while it reads'],
        ['other chat', 'open chat', 'at once'],
        ['other chat', 'open chat', 'while it reads'],
    ])('leaves the target of a send that started between %s and %s, pressed %s, as it is', async (first, second, timing) => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            const reading = timing === 'while it reads' ? holdNextRead(app.runtime) : null
            const older = press[first]()
            await reading?.started()
            const reservation = app.generation.reserveGeneration()!
            try {
                const target = app.runtime.captureSelectedConversationTarget()
                expect(await press[second]()).toBe(true)
                reading?.resume()
                expect(await older).toBe(false)
                expect(app.runtime.captureSelectedConversationTarget()).toEqual(target)
                expect(shown(app)).toEqual([ownerId, selectedId])
            } finally { reservation.release() }
        })
    })

    it.each([
        ['other chat', 'at once'],
        ['other chat', 'while it reads'],
        ['other character', 'at once'],
        ['other character', 'while it reads'],
        ['new chat', 'while it saves'],
        ['new chat', 'while it reads'],
        ['removal of the open chat', 'at once'],
        ['removal of the open chat', 'while it reads'],
        ['playground', 'at once'],
        ['playground', 'while it reads'],
        ['gallery', 'at once'],
        ['gallery', 'while it reads'],
    ] as const)('leaves the chat of a send open when the send starts after %s (%s) and the app core has claimed it', async (action, timing) => {
        await withProductionApp(twoChatLibrary(), async (app, reader) => {
            const press = await openPresses(app)
            const { activatePlaygroundCharacter } = await import('../../lib/workingSetNavigation')
            const { jumpToGalleryLocation } = await import('../gallery/inlayGalleryNavigation')
            expect(await press['open character']()).toBe(true)
            await app.runtime.flushPendingData('settled')
            const closeViewer = vi.fn()
            const owner = () => app.stores.DBState.db.characters.find(value => value.chaId === ownerId)!
            const start: Record<typeof action, () => Promise<boolean>> = {
                'other chat': press['other chat'],
                'other character': press['other character'],
                'new chat': () => app.characters.addNewChat(owner()),
                'removal of the open chat': () => app.characters.removeChat(owner(), selectedId),
                playground: activatePlaygroundCharacter,
                gallery: () => jumpToGalleryLocation({
                    kind: 'conversation', characterId: 'second-character', conversationId: 'second-character-chat',
                    archived: false, trashed: false,
                }, closeViewer, true),
            }
            const held = timing === 'at once' ? null
                : timing === 'while it saves' ? holdNext(app.runtime.store, 'commit') : holdNextRead(app.runtime)
            const opening = start[action]()
            await held?.started()
            const reservation = app.generation.reserveGeneration()!
            const target = app.runtime.captureSelectedConversationTarget()!
            const endNavigation = app.generation.allowNativeGenerationNavigation(reservation)
            try {
                held?.resume()
                expect(await opening).toBe(false)
                expect(shown(app)).toEqual([ownerId, selectedId])
                if (timing === 'at once') expect(closeViewer).not.toHaveBeenCalled()
                // A new chat is saved meanwhile, so only the revision may move.
                const { storeRevision: _, ...unchanged } = target
                expect(app.runtime.captureSelectedConversationTarget()).toMatchObject(unchanged)
            } finally {
                endNavigation()
                reservation.release()
            }

            app.getDatabase().username = 'Synthetic name after the send'
            await app.runtime.flushPendingData('renamed')
            expect(get(app.localSaveFailure)).toBeNull()
            await reader.open()
            expect((await reader.readRoot()).value.username).toBe('Synthetic name after the send')
            expect(await press['other character']()).toBe(true)
            expect(shown(app)).toEqual(['second-character', 'second-character-chat'])
        })
    })

    it.each(['other chat', 'other character'] as const)('opens %s although a send that starts while it reads is refused', async (action) => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            const reading = holdNextRead(app.runtime)
            const opening = press[action]()
            await reading.started()
            app.generation.reserveGeneration()!.release()
            reading.resume()
            expect(await opening).toBe(true)
            expect(shown(app)).not.toEqual([ownerId, selectedId])
        })
    })

    it.each(['other chat', 'other character'] as const)('drops %s without a notice when a send starts at once that keeps navigation closed', async (action) => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            const notices: string[] = []
            const stopNotices = app.stores.alertStore.subscribe((alert) => { notices.push(alert.type) })
            const opening = press[action]()
            const reservation = app.generation.reserveGeneration()!
            try {
                expect(await opening).toBe(false)
                expect(notices).not.toContain('toast')
                expect(shown(app)).toEqual([ownerId, selectedId])
            } finally {
                stopNotices()
                reservation.release()
            }
        })
    }, 15_000)

    it.each(['other chat', 'other character'] as const)('opens %s although the send of an earlier page is taken up while it reads', async (action) => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const { restoreGeneration } = await import('../process/restoredGeneration')
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            const reading = holdNextRead(app.runtime)
            const opening = press[action]()
            await reading.started()
            const earlier = restoreGeneration(app.runtime.store, () => {})
            earlier.follow({
                ticket: { epoch: '7', sequence: '1' }, characterId: ownerId, conversationId: selectedId,
                phase: 'running', dispatch: 'issued', pendingCommit: false, streaming: false, output: 'none',
            })
            try {
                expect(app.generation.isGenerationReserved()).toBe(true)
                reading.resume()
                expect(await opening).toBe(true)
            } finally { earlier.release() }
        })
    })

    it('closes a character for work the user confirmed although it is pressed meanwhile', async () => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const press = await openPresses(app)
            const { clearCharacterSelection } = await import('../../lib/workingSetNavigation')
            expect(await press['open character']()).toBe(true)
            const closing = clearCharacterSelection(true)
            expect(await press['open character']()).toBe(true)
            expect(await closing).toBe(true)
            expect(shown(app)).toBeNull()
        })
    })

    it('opens the chosen chat when its character is pressed after it', async () => {
        await withProductionApp(twoChatLibrary(), async (app) => {
            const press = await openPresses(app)
            expect(await press['open character']()).toBe(true)
            const older = press['other chat']()
            expect(await press['open character']()).toBe(true)
            expect(await older).toBe(true)
            expect(shown(app)).toEqual([ownerId, 'sibling-chat'])
        })
    })
})

describe('defaults shown for a character whose record lacks fields', () => {
    function incompleteLibrary(chats: number): Database {
        const library = syntheticLibrary('character')
        library.characters[1] = {
            type: 'character', chaId: 'incomplete', name: 'Synthetic incomplete',
            chats: Array.from({ length: chats }, (_, index) => ({ id: `chat-${index}`, name: `Chat ${index}`, message: [{ role: 'char', data: 'Synthetic', chatId: `row-${index}` }] })),
        } as unknown as character
        return library
    }
    const stored = async (reader: IndexedDbPersistentDataStore) => ({
        detail: (await reader.readCharacter('incomplete'))!.value,
        chats: (await reader.queryConversations({ characterId: 'incomplete', order: 'configured', limit: 9 })).items,
    })

    it('stores the first chat with its first message and not when the character is opened', async () => {
        await withProductionApp(incompleteLibrary(0), async (app, reader) => {
            expect(await app.characters.changeChar(1)).toBe(true)
            const shown = app.getDatabase().characters[1].chats[0]
            expect(shown).toMatchObject({ name: 'Chat 1', message: [] })
            await app.runtime.flushPendingData('opened')
            await reader.open()
            expect((await stored(reader)).chats).toEqual([])
            expect((await stored(reader)).detail).not.toHaveProperty('personality')

            await sendUserTurnWithFailedProvider(app, 'Synthetic first message')
            await app.runtime.flushPendingData('sent')
            expect(get(app.localSaveFailure)).toBeNull()
            expect((await stored(reader)).chats.map((chat) => chat.id)).toEqual([shown.id])
            expect((await reader.readConversation('incomplete', shown.id!))!.value.message).toMatchObject([{ role: 'user', data: 'Synthetic first message' }])
            expect((await stored(reader)).detail).not.toHaveProperty('personality')
        })
    })

    it('duplicates the first chat while nothing is in it', async () => {
        await withProductionApp(incompleteLibrary(0), async (app, reader) => {
            expect(await app.characters.changeChar(1)).toBe(true)
            await app.runtime.flushPendingData('opened')
            const { id } = app.getDatabase().characters[1].chats[0]
            expect(await app.characters.duplicateChat('incomplete', id!)).toBe(true)
            await app.runtime.flushPendingData('duplicated')
            expect(get(app.localSaveFailure)).toBeNull()
            await reader.open()
            const { chats } = await stored(reader)
            expect(chats).toHaveLength(2)
            expect(chats.map((chat) => chat.id)).toContain(id)
        })
    })

    it('shows the defaults on every chat it opens and stores none with a chat list edit', async () => {
        await withProductionApp(incompleteLibrary(2), async (app, reader) => {
            expect(await app.characters.changeChar(1)).toBe(true)
            const { changeChatTo } = await import('../globalApi.svelte')
            const open = () => app.getDatabase().characters[1]
            for (const page of [1, 0]) {
                expect(await changeChatTo(page)).toBe(true)
                expect(open()).toMatchObject({ chatPage: page, personality: '', alternateGreetings: [] })
                expect(open().chats[page]).toMatchObject({ id: `chat-${page}`, fmIndex: -1, localLore: [] })
            }
            expect(app.runtime.getSelectedConversationMode()).toBe('windowed')
            expect(await app.characters.addNewChat(open())).toBe(true)
            await app.runtime.flushPendingData('added-chat')
            expect(get(app.localSaveFailure)).toBeNull()
            await reader.open()
            const { detail, chats } = await stored(reader)
            expect(chats).toHaveLength(3)
            for (const field of ['personality', 'alternateGreetings', 'creation_date']) expect(detail).not.toHaveProperty(field)
        })
    })
})

describe('HypaV3 always-on memory on character switch', () => {
    function hypaLibrary(alwaysToggleOn: boolean): Database {
        const library = syntheticLibrary('character')
        library.characters[1].supaMemory = false
        return Object.assign(library, {
            hypaV3: true,
            hypaV3PresetId: 0,
            hypaV3Presets: [{ name: 'Synthetic preset', settings: { alwaysToggleOn } }],
        })
    }

    function switchTo(app: ProductionApp, id: string) {
        const { characters, stores } = app
        return characters.changeChar(stores.DBState.db.characters.findIndex((candidate) => candidate.chaId === id))
    }

    function selected(app: ProductionApp) {
        return app.stores.DBState.db.characters[get(app.stores.selectedCharID)]
    }

    it('turns memory on while switching and saves it without loading the conversation', async () => {
        await withProductionApp(hypaLibrary(true), async (app, reader) => {
            const { runtime } = app
            const readConversation = vi.spyOn(runtime.store, 'readConversation')
            expect(await switchTo(app, 'edited-owner')).toBe(true)
            expect(runtime.getSelectedConversationMode()).toBe('windowed')
            expect(selected(app).supaMemory).toBe(true)
            expect(await switchTo(app, 'second-character')).toBe(true)
            expect(selected(app).supaMemory).toBe(true)
            await runtime.flushPendingData('exit')
            expect(readConversation).not.toHaveBeenCalled()
            await reader.open()
            expect((await reader.readCharacter('edited-owner'))?.value.supaMemory).toBe(true)
            expect((await reader.readCharacter('second-character'))?.value.supaMemory).toBe(true)
        })
    })

    it('turns memory on again on the next switch after it was turned off', async () => {
        await withProductionApp(hypaLibrary(true), async (app, reader) => {
            const { setCharacterMemory } = await import('../sidebarToggles')
            expect(await switchTo(app, 'edited-owner')).toBe(true)
            await setCharacterMemory(selected(app), false)
            expect(selected(app).supaMemory).toBe(false)
            expect(await switchTo(app, 'second-character')).toBe(true)
            await app.runtime.flushPendingData('switched-away')
            await reader.open()
            expect((await reader.readCharacter('edited-owner'))?.value.supaMemory).toBe(false)
            expect(await switchTo(app, 'edited-owner')).toBe(true)
            expect(selected(app).supaMemory).toBe(true)
            await app.runtime.flushPendingData('exit')
            expect((await reader.readCharacter('edited-owner'))?.value.supaMemory).toBe(true)
        })
    })

    it('leaves memory unchanged when the preset option is off', async () => {
        await withProductionApp(hypaLibrary(false), async (app, reader) => {
            expect(await switchTo(app, 'second-character')).toBe(true)
            expect(selected(app).supaMemory).toBe(false)
            await app.runtime.flushPendingData('exit')
            await reader.open()
            expect((await reader.readCharacter('second-character'))?.value.supaMemory).toBe(false)
        })
    })

    it('turns memory on for a character without conversations', async () => {
        const library = hypaLibrary(true)
        library.characters[1].chats = []
        await withProductionApp(library, async (app, reader) => {
            expect(await switchTo(app, 'second-character')).toBe(true)
            expect(app.runtime.getSelectedConversationMode()).toBe('complete')
            expect(selected(app).supaMemory).toBe(true)
            await app.runtime.flushPendingData('exit')
            await reader.open()
            expect((await reader.readCharacter('second-character'))?.value.supaMemory).toBe(true)
        })
    })

    it('does not change character data when only the selection store moves', () => {
        const database = hypaLibrary(true)
        setDatabaseLite(structuredClone(database))
        selectedCharID.set(1)
        expect(selIdState.selId).toBe(1)
        expect(getDatabase().characters[1].supaMemory).toBe(false)
    })
})

describe('review: folders', () => {
    async function openList(run: (list: any) => Promise<void>) {
        await withWindowedWriters(async (fixture) => {
            const { app, reopen, other } = fixture
            const folder = (id: string, folded: boolean) => ({ id, name: `Folder ${id}`, folded })
            await app.runtime.commitPreparedUnitIntent('seed-folders', async () => ({
                unitMutations: [{ key: JSON.stringify(['order', 'conversations', ownerId]), type: 'set',
                    value: { ids: [selectedId, 'sibling-chat'], folders: [folder('a', false), folder('b', true)] } }],
                conversations: [],
            }))
            const { default: SideChatList } = await import('../../lib/SideBars/SideChatList.svelte')
            const target = document.createElement('div')
            document.body.append(target)
            const { stores, svelte } = app
            const list = svelte.mount(SideChatList, { target, props: { get chara() { return stores.DBState.db.characters[0] as character } } })
            svelte.flushSync()
            const header = (index: number) => target.querySelectorAll<HTMLElement>('[data-risu-chat-folder-header]')[index]
            const reader = await reopen()
            const stored = async () => (await reader.readCharacter(ownerId))!.value.chatFolders
            const shown = () => [...target.querySelectorAll('.risu-chat')].map(node => node.classList.contains('hidden'))
            try { await run({ ...fixture, header, stored, shown, other, folder, reader }) } finally { await svelte.unmount(list); target.remove() }
        })
    }
    const idle = () => new Promise(resolve => setTimeout(resolve, 400))

    it('review two presses without a reply', async () => {
        await openList(async ({ header, stored, shown }) => {
            const out: unknown[] = []
            for (const gap of [0, 1, 5, 20, 60]) {
                const before = (await stored())[0].folded
                header(0).click()
                if (gap) await new Promise(resolve => setTimeout(resolve, gap))
                header(0).click()
                await idle()
                out.push({ gap, before, after: (await stored())[0].folded, shown: shown()[0] })
            }
            console.log('REVIEW two presses', JSON.stringify(out))
        })
    }, 60_000)

    it('review presses during a reply while another device writes', async () => {
        await openList(async ({ app, header, stored, shown, other, folder, reader, saveFailures }) => {
            app.generation.doingChat.set(true)
            header(0).click(); header(1).click(); header(1).click(); header(1).click()
            app.svelte.flushSync()
            console.log('REVIEW during', JSON.stringify(shown()))
            const { revision } = await other.readRoot()
            await other.commit({ expectedRevision: revision, unitMutations: [{ key: JSON.stringify(['order', 'conversations', ownerId]), type: 'set',
                value: { ids: ['sibling-chat', selectedId], folders: [folder('c', true), { ...folder('b', true), name: 'Renamed' }] } }] })
            app.generation.doingChat.set(false)
            await idle(); await idle()
            const { items } = await reader.queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })
            console.log('REVIEW elsewhere', JSON.stringify({ stored: await stored(), order: items.map((item: any) => item.id), live: app.getDatabase().characters[0].chatFolders, saveFailures }))
        })
    }, 60_000)

    it('review an edit of the list right after the reply', async () => {
        await openList(async ({ app, header, stored, reader, saveFailures }) => {
            app.generation.doingChat.set(true)
            header(0).click()
            app.generation.doingChat.set(false)
            const renamed = app.characters.editSelectedChatList(ownerId, 'rename', (character: any) => { character.chatFolders[0].name = 'New name'; character.chats.reverse(); return null })
            header(1).click()
            console.log('REVIEW renamed', await renamed)
            await idle(); await idle()
            const { items } = await reader.queryConversations({ characterId: ownerId, order: 'configured', limit: 10 })
            console.log('REVIEW after', JSON.stringify({ stored: await stored(), order: items.map((item: any) => item.id), live: app.getDatabase().characters[0].chatFolders, mode: app.runtime.getSelectedConversationMode(), saveFailures }))
        })
    }, 60_000)

    it('review a reply that begins while the folder is stored', async () => {
        await openList(async ({ app, header, stored, shown, saveFailures }) => {
            app.generation.doingChat.set(true)
            header(0).click()
            app.generation.doingChat.set(false)
            await Promise.resolve(); await Promise.resolve()
            const reservation = app.generation.reserveGeneration()
            await idle()
            console.log('REVIEW next reply', JSON.stringify({ reserved: !!reservation, shown: shown(), stored: await stored() }))
            header(0).click(); header(1).click()
            await idle()
            reservation?.release()
            await idle()
            console.log('REVIEW next reply ended', JSON.stringify({ shown: shown(), stored: await stored(), saveFailures }))
        })
    }, 60_000)
})
