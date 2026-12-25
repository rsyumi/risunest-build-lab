import DOMPurify from 'dompurify'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'
import { vi } from 'vitest'
import type { Chat, Database, Message, character } from 'src/ts/storage/database.svelte'
import type { PersistentDataStore, PersistentRevisionLease } from 'src/ts/storage/persistentDataStore'

export const interactionCharacterId = 'synthetic-interaction-owner'
export const interactionConversationId = 'synthetic-interaction-chat'
export const interactionSiblingId = 'synthetic-sibling-chat'

interface BootOptions {
    realChat?: boolean
    messageCount?: number
    messages?: Message[]
    sibling?: Message[]
    variables?: Chat['scriptstate']
    root?: Partial<Database>
    hypaV3?: boolean
    hypaV3Summary?: boolean
    escapeOutput?: boolean
    emotionImages?: [string, string][]
    customscript?: character['customscript']
    extraCharacters?: readonly { characterId: string; conversationId: string }[]
}

let lastBoot: Promise<unknown> | undefined
let releasePage = () => {}

/** Removes the listeners that the running app added to the page. Undefined while no app runs. */
let pageListeners: { page: EventTarget, args: Parameters<EventTarget['removeEventListener']>, remove: () => void }[] | undefined
const capturing = (options?: boolean | EventListenerOptions) => typeof options === 'object' ? options.capture === true : options === true
for (const page of [window, document] as EventTarget[]) {
    const { addEventListener, removeEventListener } = page
    page.addEventListener = (...args) => {
        pageListeners?.push({ page, args, remove: () => removeEventListener.apply(page, args) })
        addEventListener.apply(page, args)
    }
    page.removeEventListener = (...args) => {
        const at = pageListeners?.findIndex((added) => added.page === page && added.args[0] === args[0] &&
            added.args[1] === args[1] && capturing(added.args[2]) === capturing(args[2])) ?? -1
        if (at >= 0) pageListeners!.splice(at, 1)
        removeEventListener.apply(page, args)
    }
}

/** The set in which Vitest keeps every mock of a file, and with a mock the app whose method it replaced. */
const fileMocks = (() => {
    const add = Set.prototype.add
    let mocks: Set<unknown> | undefined
    Set.prototype.add = function (this: Set<unknown>, value: unknown) {
        if (typeof value === 'function') mocks = this
        return add.call(this, value)
    }
    try {
        vi.fn()
    } finally {
        Set.prototype.add = add
    }
    return mocks ?? new Set<unknown>()
})()

/**
 * Modules keep one record across resets. An import that an earlier test left running would finish on the record of
 * the next graph, whose own cyclic imports then wait for each other without end.
 */
async function settleEarlierImports() {
    let timer: ReturnType<typeof setTimeout> | undefined
    // A graph that waits for itself never settles, and never finishes on a later record either.
    const stuck = new Promise<void>((resolve) => { timer = setTimeout(resolve, 2000) })
    await Promise.race([Promise.allSettled([lastBoot]).then(() => vi.dynamicImportSettled()), stuck])
    clearTimeout(timer)
}

/** Passes every lease that the app's store pins from now on through `change`. */
export function changeLeases(store: PersistentDataStore, change: (lease: PersistentRevisionLease) => PersistentRevisionLease) {
    const { acquireRevision, acquireCurrentRevision } = store
    store.acquireRevision = vi.fn(async (revision) => change(await acquireRevision(revision)))
    store.acquireCurrentRevision = vi.fn(async () => change(await acquireCurrentRevision()))
}

export async function bootChatInteractionApp(options: BootOptions = {}) {
    vi.useRealTimers()
    await settleEarlierImports()
    releasePage()
    const boot = bootApp(options)
    lastBoot = boot
    try {
        return await boot
    } catch (error) {
        vi.useRealTimers()
        releasePage()
        throw error
    }
}

async function bootApp(options: BootOptions) {
    vi.resetModules()
    // Each boot needs the probe compiled against its own Svelte module graph.
    if (options.realChat) vi.doUnmock('./Chat.svelte')
    else vi.doMock('./Chat.svelte', async () => ({ default: (await import('./ChatMountProbe.test.svelte')).default }))
    // Vite evaluates cyclic imports asynchronously. Flush root effects only once
    // the graph is initialized, as in the synchronously bundled application.
    vi.useFakeTimers({ toFake: ['queueMicrotask'] })
    const indexedDB = new IDBFactory()
    const previousGlobals = { indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange }
    const earlierMocks = new Set(fileMocks)
    const listeners: NonNullable<typeof pageListeners> = []
    pageListeners = listeners
    // Whatever still refers to an ended app keeps all of it in memory, and the hooks of every app run for each text.
    releasePage = () => {
        releasePage = () => {}
        Object.assign(globalThis, previousGlobals)
        pageListeners = undefined
        for (const { remove } of listeners) remove()
        DOMPurify.removeAllHooks()
        for (const mock of fileMocks) if (vi.isMockFunction(mock) && !earlierMocks.has(mock)) fileMocks.delete(mock)
    }
    Object.assign(globalThis, { indexedDB, IDBKeyRange })
    const stores = await import('src/ts/stores.svelte')
    const database = await import('src/ts/storage/database.svelte')
    const runtimeModule = await import('src/ts/storage/persistentDataRuntime.svelte')
    const factory = await import('src/ts/storage/persistentDataStoreFactory')
    const preparation = await import('src/ts/storage/databasePreparation')
    const catalog = await import('src/ts/storage/workingSetCatalog')
    const { bootstrapPersistentDatabase } = await import('src/ts/storage/persistentBootstrap')
    const { workingSetResidency } = await import('src/ts/storage/workingSetResidency')
    const characters = await import('src/ts/characters')
    const svelte = await import('svelte')
    const { chatMountProbe, resetChatMountProbe } = await import('./chatMountProbe.testSupport')
    vi.runAllTicks()
    vi.useRealTimers()
    resetChatMountProbe()

    const messages: Message[] = options.messages ?? Array.from({ length: options.messageCount ?? 5000 }, (_, index) => ({
        role: index % 2 ? 'char' : 'user', data: `Synthetic interaction row ${index}`, chatId: `interaction-${index}`,
    }))
    const owner = {
        type: 'character', chaId: interactionCharacterId, name: 'Synthetic interaction owner', image: '',
        firstMessage: options.hypaV3Summary ? 'Synthetic greeting' : '', firstMsgIndex: -1, desc: '', notes: '', chatPage: 0, viewScreen: 'none', bias: [],
        emotionImages: options.emotionImages ?? [], additionalAssets: [], globalLore: [],
        customscript: options.customscript ?? [], triggerscript: [],
        ...(options.hypaV3 ? { supaMemory: true } : {}),
        ...(options.escapeOutput ? { escapeOutput: true } : {}),
        chatFolders: [{ id: 'folder-a', name: 'Folder A', folded: false }, { id: 'folder-b', name: 'Folder B', folded: false }],
        chats: [{ id: interactionConversationId, name: 'Synthetic selected chat', folderId: 'folder-a',
            ...(options.hypaV3Summary && { fmIndex: -1, hypaV3Data: { summaries: [{
                text: 'Synthetic opening exchange', chatMemos: [null, ...messages.slice(0, 2).map(row => row.chatId)], isImportant: false,
            }] } }),
            note: '', localLore: [], bookmarks: ['interaction-123'], bookmarkNames: {}, message: messages,
            ...(options.variables ? { scriptstate: options.variables } : {}) },
            ...(options.sibling ? [{ id: interactionSiblingId, name: 'Synthetic sibling', note: '', localLore: [], message: options.sibling }] : [])],
    } as unknown as character
    const seededCharacters = [owner, ...(options.extraCharacters ?? []).map(({ characterId, conversationId }): character => ({
        ...structuredClone(owner), chaId: characterId, name: 'Synthetic navigation target', chatFolders: [],
        chats: [{ id: conversationId, name: 'Synthetic other chat', note: '', localLore: [], message: [] }],
    }))]
    const raw = factory.getRawPersistentDataStore()
    await raw.open()
    const prepared = await preparation.prepareDatabaseForBootstrap({
        characters: seededCharacters, characterOrder: seededCharacters.map(value => value.chaId), streamingDisplayOptimizationMode: 'balanced',
        ...(options.hypaV3 ? { hypaV3: true } : {}), ...options.root,
    } as unknown as Database)
    await raw.replaceFromDatabase(prepared, 0)
    const runtime = runtimeModule.getPersistentDataRuntime()
    const local = await bootstrapPersistentDatabase({
        store: runtime.store, prepareDatabase: preparation.prepareDatabaseForBootstrap,
        prepareRoot: preparation.preparePersistentRootForWorkingSet,
        projectScalableWorkingSet: (input) => catalog.projectCatalogWorkingSet(input.root, input.characters,
            catalog.createCatalogPresetWorkingSet(input.presetCatalog, input.activePreset)),
    })
    runtimeModule.configurePersistentDataRuntime({
        projectWorkingSet(value, selectedId, conversationId, activeIds, force) {
            if (force === false) return value
            const projected = catalog.isCatalogPresetWorkingSet(value.botPresets) ? value
                : catalog.projectCompleteScalableWorkingSet(value, selectedId, runtime.revision, activeIds, conversationId)
            for (const item of projected.characters) {
                if (catalog.isWorkingSetCharacterStub(item)) workingSetResidency.markCharacterReleased(item.chaId)
                else workingSetResidency.reconcileConversationResidency(item)
            }
            return projected
        },
    })
    workingSetResidency.clear()
    workingSetResidency.setEvictionAllowed(true)
    for (const item of local.database.characters) workingSetResidency.markCharacterReleased(item.chaId)
    database.setDatabase(local.database)
    stores.selectedCharID.set(-1)
    await runtimeModule.initializeActiveWorkingSet(database.getDatabase())
    await characters.changeChar(0)
    await runtime.flushPendingData('interaction-activation')
    stores.botMakerMode.set(false)
    stores.settingsOpen.set(false)
    stores.MobileSideBar.set(0)
    stores.bookmarkListOpen.set(false)

    const fullReads: string[] = []
    const readConversation = runtime.store.readConversation.bind(runtime.store)
    vi.spyOn(runtime.store, 'readConversation').mockImplementation((characterId, conversationId) => {
        fullReads.push(`${characterId}/${conversationId}`)
        return readConversation(characterId, conversationId)
    })
    changeLeases(runtime.store, (lease) => {
        const read = lease.readConversation.bind(lease)
        return Object.assign(lease, {
            readConversation: (characterId: string, conversationId: string) => {
                fullReads.push(`${characterId}/${conversationId}`)
                return read(characterId, conversationId)
            },
        })
    })
    const completeLeases = vi.spyOn(runtime, 'acquireCompleteConversation')
    return { runtime, raw, stores, database, characters, svelte, fullReads, completeLeases, chatMountProbe,
        selected: () => database.getDatabase().characters[0] as character,
        // Leaves the character selected: without it the open chat cannot be saved, and the app retries that without end.
        restore() {
            workingSetResidency.clear()
            releasePage()
        },
    }
}
