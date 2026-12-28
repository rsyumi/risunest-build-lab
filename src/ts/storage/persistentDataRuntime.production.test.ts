import { readFileSync } from 'node:fs'
import { safeStructuredClone } from '../safeStructuredClone'
import type { ConversationHistoryMapping } from './conversationJournalRebase'
import { assetGalleryItems, deleteGalleryAssets, replaceGalleryAsset, prepareGalleryModuleMutation, readPinnedAssetOwner } from '../gallery/assetGallery'
import { UNOWNED_PLUGIN_OWNER } from '../plugins/pluginOwner'
import { afterEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import { get, toStore } from 'svelte/store'
import { flushSync } from 'svelte'
import { IDBFactory, IDBKeyRange } from 'fake-indexeddb'

vi.mock('../parser/parser.svelte', async () => (await import('../parser/parser.testSupport')).parserStubModule())
const receiveInvoke = vi.hoisted(() => vi.fn())
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: receiveInvoke,
} satisfies typeof import('@tauri-apps/api/core')))
const displaySettings = vi.hoisted(() => ({ apply: vi.fn(async () => undefined) }))
vi.mock('../gui/receivedDisplaySettings', () => ({ applyReceivedDisplaySettings: displaySettings.apply }))
const pluginRuntime = vi.hoisted(() => ({ load: vi.fn(async () => undefined) }))
vi.mock('../plugins/plugins.svelte', async (importOriginal) => ({ ...await importOriginal<typeof import('../plugins/plugins.svelte')>(), requestPluginReloadAfterSync: pluginRuntime.load }))
import { createConversationPatchAccess } from '../plugins/conversationPatchAccess'
import { normalizeConversationContextInput } from '../plugins/conversationContext'
import { createPluginDatabaseAccess } from '../plugins/pluginDatabaseAccess'
import { createBrowserPluginDeviceBackend, getPluginDeviceKeyspace } from '../plugins/pluginDeviceKeyspace'
import { ReloadChatPointer, selectedCharID, settingsOpen } from '../stores.svelte'
import { registerDisplayRow } from '../process/scriptVariableReads'
import { writeAuthorNote } from '../authorNotePresets'
import { characterFormatUpdate, completeNewCharacter, createBlankChar } from '../characters'
import { createCapturedConversationBranch } from '../chatBranchUi'
import { captureChatMessageTarget } from '../chatMessageUi'
import { openGenerationOutputPhase } from '../process/generationOutputPhase'
import { processMultiCommand } from '../process/command'
import { allowNativeGenerationNavigation, doingChat, reserveGeneration, type GenerationReservation } from '../process/generationState'
import { getRuntimePerformanceBudgets } from '../runtimePerformanceProfile'
import {
    createPluginStorageStore,
    registerPluginStorageLifecycle,
} from '../plugins/pluginStorageStore'
import { getV2PluginAPIs } from '../plugins/plugins.svelte'
import type { Chat, Database, PresetSource } from './database.svelte'
import { ArchivedCharacterError, RevisionConflictError, ROOT_MEMBER_IDENTITIES, type ConversationMutation, type LwwApplyResult, type NativeConflictCopyRequest, type NativeReceiveRecovery, type NativeReceiveSource, type PersistentDataStore, type PersistentRevisionReader, type PersistentRoot, type PersistentUnitMutation, type RootChangeSelector, type WorkingSetCommit } from './persistentDataStore'
import { createLeaseStub, createStoreStub } from './persistentDataStore.testSupport'
import { projectRootSelection } from './storeSelectors'
import { applyTargetedWorkingSetInvalidation } from './targetedWorkingSetInvalidation'
import { applyConversationPresetBinding, captureCurrentPreset, carryPresetBinding, carryPresetOverride, fillRootFieldDefaults, getDatabase, getEffectivePresetId, normalizeDatabaseDefaults, setDatabase, setDatabaseLite, setEffectivePresetOverride, setPreset } from './database.svelte'
import { createPresetWorkingSetController, LastPresetRemovalError } from './presetWorkingSetOperations'
import { presetEditorDBState } from './presetEditor.svelte'
import {
    configurePersistentDataRuntime,
    createProductionStateAdapter,
} from './persistentDataRuntime.svelte'
import {
    createCatalogCharacterStub,
    getCatalogCharacterMetadata,
    isWorkingSetCharacterStub,
    getCatalogConversationCount,
    isArchivedCharacter,
    isCatalogCharacterStub,
    isCatalogPresetLoaded,
    isCatalogPresetWorkingSet,
    patchWorkingSetRoot,
    projectCompleteScalableWorkingSet,
    projectPinnedScalableWorkingSet,
    projectScalableWorkingSetAtRevision,
} from './workingSetCatalog'
import { registerGeneratingConversation } from './generatingConversationRegistry'
import { workingSetResidency } from './workingSetResidency'
import { canonicalJson, PersistentMutationFencedError, SaveCoordinator, WindowedConversationRequiresCompatibilityError, type PersistentCharacterAssetOwnerHead } from './saveCoordinator'
import { capturePersistentRoot, createPersistentDataRuntime as createRuntime, type PersistentDataRuntime, type PersistentReceiveConflict } from './persistentDataRuntime'
import { IndexedDbPersistentDataStore } from './indexedDbPersistentDataStore'
import { SqlitePersistentDataStore } from './sqlitePersistentDataStore'
import { nativePersistentRevisionLease } from './nativePersistentExport'
import { keepRootChangeLog, nativeReceiveEvidence, nativeReceiveIpc } from './nativeReceive.testSupport'
import { createAppearancePreset } from '../gui/appearancePresets'
import { PluginStorageObservation, setPluginStorageReloadHandler, StalePluginStorageError } from '../plugins/pluginStorageProtection'
import { prepareUpstreamImport } from './importedIdentity'
import { preparePersistentRootForWorkingSet } from './databasePreparation'
import { observePersistentSaveChanges } from './persistentSaveObserver.svelte'
import { appendCharacterIdToOrder, removeCharacterIdFromOrder } from './characterOrderMutation'
import { clearStreamingConversation, setStreamingConversation } from './streamingConversationRegistry'

/** The working set is global, so a save a finished test left waiting would store the working set of a later test. */
const waiting = new Set<ReturnType<typeof setTimeout>>()
const createPersistentDataRuntime = (dependencies: Parameters<typeof createRuntime>[0]) => createRuntime({
    clock: {
        setTimeout: (callback, delay) => {
            const handle = setTimeout(() => { waiting.delete(handle); callback() }, delay)
            waiting.add(handle)
            return handle
        },
        clearTimeout: (handle) => {
            waiting.delete(handle as ReturnType<typeof setTimeout>)
            clearTimeout(handle as ReturnType<typeof setTimeout>)
        },
    },
    ...dependencies,
})

afterEach(() => {
    for (const handle of waiting) clearTimeout(handle)
    waiting.clear()
    configurePersistentDataRuntime({ projectWorkingSet: undefined })
    workingSetResidency.clear()
    workingSetResidency.setEvictionAllowed(true)
    doingChat.set(false)
})

describe('production persistent working-set publication', () => {
    it('commits a large gallery deletion once and drops its stale owner manifest without changing the greeting', async () => {
        const assets = Array.from({length: 5000}, (_, i) => [`synthetic ${i}`, `assets/${i}.png`, 'png'])
        const initial = {
            username: 'Synthetic', botPresets: [], botPresetsId: 0, plugins: [],
            characters: [{type: 'character', chaId: 'gallery-owner', name: 'Synthetic owner', chatPage: 0, chatFolders: [],
                additionalAssets: assets, prebuiltAssetExclude: ['assets/0.png'],
                chats: [{id: 'gallery-chat', name: 'Synthetic chat', fmIndex: 3, message: []}],
            }],
        } as unknown as Database
        const store = new IndexedDbPersistentDataStore('gallery-bulk-commit', new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async value => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const owner = {kind: 'character' as const, id: 'gallery-owner'}
        const locator = {kind: 'character-additional-assets' as const, characterId: owner.id}
        await runtime.upsertPersistentCompleteCharacter(owner.id, 'prepare-gallery-owner', current => current!, {
            assetOwnerHeads: [{owner: locator, present: true, manifestHash: 'ab'.repeat(32), entryCount: assets.length}],
        })
        const before = await store.readRoot()
        const snapshots = [...assetGalleryItems(owner, getDatabase().characters.find(value => value.chaId === owner.id)!, 'assets')]
        await runtime.mutatePersistentCharacterDetail(owner.id, 'gallery-delete-assets', ({character}) => deleteGalleryAssets(owner, character, snapshots))
        expect((await store.readRoot()).revision).toBe(before.revision + 1)
        const persisted = (await store.readCharacter(owner.id))!.value
        expect(persisted.additionalAssets).toEqual([])
        expect(persisted.prebuiltAssetExclude).toEqual([])
        expect((await store.readConversation(owner.id, 'gallery-chat'))!.value.fmIndex).toBe(3)
        expect(await store.readAssetOwnerHead(locator)).toBeNull()
    })

    it('commits the module gallery tuple with no stale owner manifest', async () => {
        const initial = {
            username: 'Synthetic', botPresets: [], botPresetsId: 0, plugins: [], characters: [],
            modules: [{id: 'gallery-module', name: 'Synthetic module', description: '', assets: [['background', 'assets/old.png', 'png']]}],
        } as unknown as Database
        const store = new IndexedDbPersistentDataStore('gallery-module-commit', new IDBFactory(), IDBKeyRange)
        await store.open()
        const imported = await store.replaceFromDatabase(initial)
        const locator = {kind: 'root-module-assets' as const, moduleId: 'gallery-module'}
        await store.commit({expectedRevision: imported.revision, root: capturePersistentRoot(initial), assetOwnerHeads: [{owner: locator, present: true, manifestHash: 'ab'.repeat(32), entryCount: 1}]})
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async value => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const owner = {kind: 'module' as const, id: 'gallery-module'}
        const module = getDatabase().modules[0]
        const [snapshot] = assetGalleryItems(owner, module, 'assets')
        await runtime.commitPreparedUnitIntent('gallery-replace-asset', reader => prepareGalleryModuleMutation(reader, owner.id,
            value => replaceGalleryAsset(owner, value, snapshot, 'assets/new.webp', 'webp')))
        expect((await store.readRoot()).value.modules[0].assets).toEqual([['background', 'assets/new.webp', 'webp']])
        expect(await store.readAssetOwnerHead(locator)).toBeNull()
    })

    it.each(['absent', 'empty', 'populated'] as const)('persists a prepared owner head when an existing character has unchanged %s assets', async (shape) => {
        const initial = {
            username: 'Before', botPresets: [], botPresetsId: 0, plugins: [],
            characters: [{ type: 'character', chaId: 'prepared-owner', name: 'Owner', chatPage: 0, chatFolders: [], chats: [],
                ...(shape === 'absent' ? {} : { additionalAssets: shape === 'empty' ? [] : [['synthetic', 'assets/imported', 'bin']] }),
            }],
        } as unknown as Database
        const indexedDB = new IDBFactory()
        const name = `prepared-existing-owner-${shape}`
        const store = new IndexedDbPersistentDataStore(name, indexedDB, IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({ store, state: createProductionStateAdapter(), prepareDatabase: async value => value })
        await runtime.initializeActiveWorkingSet(getDatabase())
        const owner: PersistentCharacterAssetOwnerHead['owner'] = { kind: 'character-additional-assets', characterId: 'prepared-owner' }
        const head: PersistentCharacterAssetOwnerHead = shape === 'absent'
            ? { owner, present: false, manifestHash: null, entryCount: 0 }
            : { owner, present: true, manifestHash: 'ab'.repeat(32), entryCount: shape === 'populated' ? 1 : 0 }
        await runtime.upsertPersistentCompleteCharacter('prepared-owner', 'prepared-existing-import', current => current!, { assetOwnerHeads: [head] })
        expect((await store.readAssetOwnerHead(owner))?.value).toEqual(head)
        await runtime.mutatePersistentCharacterDetail('prepared-owner', 'edit-after-import', ({ character }) => { character.name = 'Edited after import' })
        const reopened = new IndexedDbPersistentDataStore(name, indexedDB, IDBKeyRange)
        await reopened.open()
        expect((await reopened.readCharacter('prepared-owner'))?.value.name).toBe('Edited after import')
        expect((await reopened.readAssetOwnerHead(owner))?.value).toEqual(head)
    })

    it.each([false, true])('preserves an installed chat and asset owners across a card update and reopen (write fails=%s)', async fail => {
        vi.resetModules()
        vi.stubGlobal('indexedDB', new IDBFactory())
        vi.stubGlobal('IDBKeyRange', IDBKeyRange)
        onTestFinished(() => {
            vi.unstubAllGlobals()
            displaySettings.apply.mockClear()
        })
        const stores = await import('../stores.svelte')
        const database = await import('./database.svelte')
        const factory = await import('./persistentDataStoreFactory')
        const { getPersistentDataRuntime } = await import('./persistentDataRuntime.svelte')
        const { activatePreparedNativeCharacterContent } = await import('./nativeCharacterContentActivation')
        const { ownerManifestIdentity } = await import('./ownerManifestCodec')
        const { contentUpdateDialog, chooseContentUpdate, reviewContentUpdate, setContentUpdateChoice } = await import('../contentUpdate/flow.svelte')
        const { unresolvedItems } = await import('../contentUpdate/merge')
        const initial = database.normalizeDatabaseDefaults({} as Database)
        const store = factory.getRawPersistentDataStore()
        await store.open()
        await store.replaceFromDatabase(initial)
        database.setDatabaseLite(structuredClone(initial))
        stores.selectedCharID.set(-1)
        const runtime = getPersistentDataRuntime()
        await runtime.initializeActiveWorkingSet(database.getDatabase())

        const manifests: string[] = []
        const key = (version: number) => `assets/${String(version).repeat(64)}.png`
        const asset = (version: number) => ['map', key(version), 'png']
        const owner = (characterId: string) => ({ kind: 'character-additional-assets' as const, characterId })
        const install = (version: number) => activatePreparedNativeCharacterContent({
            casSessionId: 'synthetic', format: 'json-card',
            metadata: { spec: 'chara_card_v3', spec_version: '3.0', data: {
                name: `Luna v${version}.0`, description: `Version ${version}`, extensions: {},
                assets: [{ name: 'map', type: 'x-risu-asset', ext: 'png', uri: '__asset:map' }],
            } },
            assets: [{ referenceKey: 'data.assets.0.uri', token: 'map', logicalId: key(version), objectHash: String(version).repeat(64),
                byteSize: 4, mime: 'image/png', name: 'map', ext: 'png' }],
        }, {
            async prepareOwnerManifestAndSeal(bytes) {
                const contentHash = await ownerManifestIdentity(bytes)
                manifests.push(contentHash)
                return { contentHash, byteSize: bytes.length, physicalKey: contentHash, deduplicated: false }
            },
        })
        const id = (await install(1))!.characterId
        const originalHead = (await store.readAssetOwnerHead(owner(id)))!.value
        expect(originalHead).toMatchObject({ manifestHash: manifests[0], entryCount: 1 })
        // A plugin reads the imported character before it is opened for the first time.
        expect((await store.readCharacter(id))!.value).toMatchObject({
            backgroundHTML: '', backgroundCSS: '', depth_prompt: { depth: 0, prompt: '' }, hfTTS: { model: '', language: 'en' },
            newGenData: expect.any(Object), voicevoxConfig: expect.any(Object),
        })
        expect((await store.queryConversations({ characterId: id, order: 'configured', limit: 2 })).items).toMatchObject([{ fmIndex: -1 }])
        const message = { role: 'char' as const, chatId: 'reply', data: `Look at ${key(1)}` }
        await runtime.upsertPersistentCompleteCharacter(id, 'local-edits', current => {
            current!.desc = 'My edit'
            current!.chats[0].message.push(message)
            return current!
        })
        const chatId = (await store.queryConversations({ characterId: id, order: 'configured', limit: 2 })).items[0].id
        const revision = runtime.revision
        const cancelled = install(2)
        await vi.waitFor(() => expect(contentUpdateDialog.request?.candidates[0].id).toBe(id))
        chooseContentUpdate('cancel')
        expect(await cancelled).toBeNull()
        expect(runtime.revision).toBe(revision)
        expect(manifests).toEqual([originalHead.manifestHash])
        expect(await store.readAssetAlias({ kind: 'asset', key: key(2) })).toBeNull()

        const pending = install(2)
        await vi.waitFor(() => expect(contentUpdateDialog.request?.candidates[0].id).toBe(id))
        await reviewContentUpdate()
        expect(contentUpdateDialog.baseSource.kind).toBe('record')
        const conflicts = unresolvedItems(contentUpdateDialog.plan!)
        expect(conflicts.map(item => item.field)).toContain('desc')
        for (const item of conflicts) setContentUpdateChoice(item.id, item.field === 'desc' ? 'mine' : 'theirs')
        const commit = store.commit.bind(store)
        const intercept = vi.spyOn(store, 'commit').mockImplementation(async input => {
            if (fail && input.unitMutations?.some(unit => unit.key === JSON.stringify(['character', id, 'additionalAssets']))) {
                throw new Error('Target write failed')
            }
            return commit(input)
        })
        chooseContentUpdate('update')
        const result = await pending
        intercept.mockRestore()
        const reopened = factory.createPersistentDataStore()
        await reopened.open()
        const target = (await reopened.readCharacter(id))!.value
        expect(target).toMatchObject({ desc: 'My edit', additionalAssets: [asset(fail ? 1 : 2)] })
        expect((await reopened.queryConversations({ characterId: id, order: 'configured', limit: 2 })).items.map(item => item.id)).toEqual([chatId])
        expect((await reopened.readConversation(id, chatId))?.value).toMatchObject({ id: chatId, message: [message] })
        expect((await reopened.readAssetOwnerHead(owner(id)))?.value).toEqual(fail ? originalHead : undefined)
        const others = (await reopened.queryCharacters({ order: 'configured', trash: !fail, limit: 3 })).items.filter(item => item.id !== id)
        expect(others).toHaveLength(1)
        const other = others[0].id
        expect(result?.characterId).toBe(fail ? other : id)
        expect((await reopened.readRoot()).value.characterOrder).toEqual(fail ? [id, other] : [id])
        expect((await reopened.readCharacter(other))?.value).toMatchObject({
            desc: fail ? 'Version 2' : 'My edit', additionalAssets: [asset(fail ? 2 : 1)],
        })
        expect(await reopened.readAssetOwnerHead(owner(other))).toBeNull()
        for (const version of [1, 2]) {
            expect((await reopened.readAssetAlias({ kind: 'asset', key: key(version) }))?.value.objectHash).toBe(String(version).repeat(64))
        }
    })

    it('keeps a failed module gallery mutation out of the working copy and later unrelated saves', async () => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'gallery-failure-preset'
        initial.personas[0].id = 'gallery-failure-persona'
        initial.modules = [{id: 'gallery-failure', name: 'Synthetic module', description: '', assets: [['background', 'assets/old.png', 'png']]}]
        const store = new IndexedDbPersistentDataStore('gallery-module-failure', new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async value => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('gallery-initial-settle')
        const owner = {kind: 'module' as const, id: 'gallery-failure'}
        const [snapshot] = assetGalleryItems(owner, getDatabase().modules[0], 'assets')
        const committed = store.commit.bind(store)
        const failure = vi.spyOn(store, 'commit').mockImplementationOnce(async () => { throw new Error('Synthetic gallery commit failure') })
        await expect(runtime.commitPreparedUnitIntent('gallery-replace-asset', reader => prepareGalleryModuleMutation(reader, owner.id,
            value => replaceGalleryAsset(owner, value, snapshot, 'assets/failed.webp', 'webp')))).rejects.toThrow('Synthetic gallery commit failure')
        expect(getDatabase().modules[0].assets).toEqual([['background', 'assets/old.png', 'png']])
        expect((await store.readRoot()).value.modules[0].assets).toEqual([['background', 'assets/old.png', 'png']])
        failure.mockImplementation(committed)
        getDatabase().loreBookDepth = 17
        await runtime.flushPendingDataLocally('gallery-later-save')
        expect((await store.readRoot()).value.loreBookDepth).toBe(17)
        expect((await store.readRoot()).value.modules[0].assets).toEqual([['background', 'assets/old.png', 'png']])
    })

    it.each(['character', 'module'] as const)('reads %s gallery entries from the export lease despite later changes', async (kind) => {
        const initial = {
            username: 'Synthetic', botPresets: [], botPresetsId: 0, plugins: [],
            characters: [{type: 'character', chaId: 'pinned-owner', name: 'Synthetic', chats: [], chatPage: 0,
                additionalAssets: [['old', 'assets/old.png', 'png']]}],
            modules: [{id: 'pinned-owner', name: 'Synthetic module', description: '', assets: [['old', 'assets/old.png', 'png']]}],
        } as unknown as Database
        const store = new IndexedDbPersistentDataStore(`gallery-lease-${kind}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const before = await store.replaceFromDatabase(initial)
        const lease = await store.acquireRevision(before.revision)
        try {
            const changed = structuredClone(initial)
            changed.characters[0].additionalAssets = [['new', 'assets/new.webp', 'webp']]
            changed.modules[0].assets = [['new', 'assets/new.webp', 'webp']]
            await store.replaceFromDatabase(changed, before.revision)
            const owner = {kind, id: 'pinned-owner'}
            const pinned = await readPinnedAssetOwner(lease, owner)
            expect([...assetGalleryItems(owner, pinned, 'assets')].map(entry => [entry.name, entry.key])).toEqual([['old', 'assets/old.png']])
        } finally { await lease.release() }
    })

    it('invalidates the actual shared device keyspace after a remote plugin-local change', async () => {
        const owner = `received-device-plugin-${crypto.randomUUID()}`
        const keyspace = getPluginDeviceKeyspace(owner)
        const backend = createBrowserPluginDeviceBackend()
        await backend.write(owner, [{type:'set', space:'string', key:'key', value:'before'}])
        expect(await keyspace.getItem('string', 'key')).toBe('before')
        await backend.write(owner, [{type:'set', space:'string', key:'key', value:'received'}])
        createProductionStateAdapter().onPluginDeviceStorageChanged!(owner)
        expect(await keyspace.getItem('string', 'key')).toBe('received')
        await backend.write(owner, [{type:'clear', space:'string'}])
    })
    it.each(['a lost reply', 'a change of another writer'] as const)('invalidates device caches for a stored receive with %s', async cause => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        const store = new IndexedDbPersistentDataStore(`unknown-device-receive-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabaseLite(initial)
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({ store, state: createProductionStateAdapter(), prepareDatabase: async value => value })
        await runtime.initializeActiveWorkingSet(getDatabase())
        const owner = `unknown-device-owner-${crypto.randomUUID()}`
        const keyspace = getPluginDeviceKeyspace(owner)
        const backend = createBrowserPluginDeviceBackend()
        await backend.write(owner, [{ type: 'set', space: 'string', key: 'key', value: 'before' }])
        expect(await keyspace.getItem('string', 'key')).toBe('before')
        let entered!: () => void
        let release!: () => void
        const blocked = new Promise<void>(resolve => { entered = resolve })
        const resume = new Promise<void>(resolve => { release = resolve })
        const key = JSON.stringify(['plugin-local', owner, 'string', 'key'])
        let attempt = 0
        let deviceRevision = '1'
        installNativeReceive(store, nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply: async () => {
            if (attempt++ === 0) {
                await backend.write(owner, [{ type: 'set', space: 'string', key: 'key', value: 'received' }])
                if (cause === 'a lost reply') throw new Error('synthetic lost device receive response')
                deviceRevision = '2'
                return { revision: runtime.revision, affectedKeys: [], heldKeys: [], deferredKeys: [] }
            }
            entered(); await resume
            return { revision: runtime.revision, affectedKeys: [key], pluginStorageChangedKeys: [key], heldKeys: [], deferredKeys: [] }
        } }))
        store.readNativeReceiveEvidence = async lease => {
            const evidence = nativeReceiveEvidence(lease.revision)
            return { ...evidence, devicePlugins: { ...evidence.devicePlugins, revision: deviceRevision } }
        }
        const receiving = runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'unknown-device-receive', incomingKeys: [key] })
        try {
            await (cause === 'a lost reply' ? blocked : receiving)
            expect(await keyspace.getItem('string', 'key')).toBe('received')
        } finally {
            release()
            await receiving
            await backend.write(owner, [{ type: 'clear', space: 'string' }])
            keyspace.dispose()
        }
    })

    it('applies received root changes as display settings', () => {
        createProductionStateAdapter().afterRemoteRootChange!(new Set(['colorSchemeName']))

        expect(displaySettings.apply).toHaveBeenCalledExactlyOnceWith(new Set(['colorSchemeName']))
    })

    it.each([true, false])('adopts a complete added preset without a follow-up publication (catalog=%s)', async (catalog) => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'existing-preset'
        initial.personas[0].id = 'existing-persona'
        initial.modules = [{id: 'module-a', name: 'Module', description: 'Before'}, {id: 'module-b', name: 'Other', description: ''}] as Database['modules']
        const added = {...structuredClone(initial.botPresets[0]), id: 'added-preset', name: 'Added complete preset'}
        const store = new IndexedDbPersistentDataStore(`complete-added-preset-${catalog}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(catalog ? projectCompleteScalableWorkingSet(initial, null, revision, new Set()) : initial)
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const storeCommit = store.commit.bind(store)
        const commit = vi.spyOn(store, 'commit')
        const projectionReads: string[] = []
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async (revision) => {
            const lease = await acquire(revision)
            const read = lease.readPreset.bind(lease)
            vi.spyOn(lease, 'readPreset').mockImplementation((id: string) => { projectionReads.push(id); return read(id) })
            return lease
        })
        // Module edits overlap the import: one while it reads, one while its commit is written.
        const module = getDatabase().modules[0]
        commit.mockImplementationOnce(async (input) => {
            const result = await storeCommit(input)
            module.description = 'Edited during the write'
            return result
        })
        await runtime.mutatePersistentPresets('add-complete-preset', (state) => {
            module.name = 'Edited during the read'
            state.presets = [...state.presets, added]
        })
        expect((await store.readPreset('added-preset'))!.value).toEqual(added)
        if (!catalog) expect(getDatabase().botPresets.find((value) => value.id === added.id)).toEqual(added)
        expect(getDatabase().modules[0]).toBe(module)
        expect(module).toMatchObject({name: 'Edited during the read', description: 'Edited during the write'})
        await runtime.flushPendingDataLocally('added-preset-no-echo')
        expect(commit).toHaveBeenCalledTimes(2)
        expect(commit.mock.calls[1][0]).toMatchObject({rootMutations: [], unitMutations: [{key: '["record","modules","module-a"]', type: 'set', value: {...module}}]})
        expect((await store.readRoot()).value.modules).toEqual([{...module}, initial.modules[1]])
        commit.mockClear()
        expect(projectionReads).toEqual(catalog ? [] : ['added-preset'])
        expect(isCatalogPresetWorkingSet(getDatabase().botPresets)).toBe(catalog)
        const liveExisting = getDatabase().botPresets.find((value) => value.id === 'existing-preset')!
        liveExisting.mainPrompt = 'Retained loaded preset edit'
        await runtime.flushPendingDataLocally('loaded-preset-after-membership')
        expect(commit).toHaveBeenCalledOnce()
        expect(commit.mock.calls[0][0].unitMutations).toEqual([{key: '["preset","existing-preset","mainPrompt"]', type: 'set', value: 'Retained loaded preset edit'}])
        expect((await store.readPreset('existing-preset'))!.value.mainPrompt).toBe('Retained loaded preset edit')
    })

    it.each(['metadata', 'presets', 'delete', 'upsert', 'module'] as const)('keeps sparse activated root defaults local during the first targeted %s edit', async (scope) => {
        const initial = {username: 'Before', botPresets: [{id: 'initial-preset', name: 'Initial preset'}], botPresetsId: 0, characters: [], plugins: []} as unknown as Database
        const store = new IndexedDbPersistentDataStore(`sparse-activated-root-defaults-${scope}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.withPausedPersistentWrites('sparse-activation', async (token) => {
            const guard = runtime.beginActivatedLibraryGuard(token)
            await store.replaceFromDatabase({...initial, characters: [{type: 'character', chaId: 'sparse-owner', name: 'Owner', chatPage: 0,
                chatFolders: [], chats: [{id: 'sparse-chat', message: []}]}]} as unknown as Database, token.revision)
            await runtime.refreshActivatedLibraryUnderPause(token)
            guard.complete()
        })
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('sparse-activated-no-op')
        expect(commit).not.toHaveBeenCalled()
        if (scope === 'metadata') await runtime.mutatePersistentCharacterDetail('sparse-owner', 'first-targeted-edit', ({character}) => { character.desc = 'Real targeted edit' })
        if (scope === 'presets') await runtime.mutatePersistentPresets('first-targeted-preset', (state) => { state.root.currentPluginProvider = 'Explicit root edit' })
        if (scope === 'delete') await runtime.deletePersistentCharacters(['sparse-owner'], 'first-targeted-delete')
        if (scope === 'upsert') await runtime.upsertPersistentCompleteCharacter('new-owner', 'first-targeted-upsert', () => ({type: 'character', chaId: 'new-owner', name: 'New', chatPage: 0, chatFolders: [], chats: []}) as Database['characters'][number])
        if (scope === 'module') await runtime.appendPersistentRootModule('first-targeted-module', {module: {id: 'new-module', name: 'New module', description: ''}, assetAliases: [], ownerHead: {present: false, manifestHash: null, entryCount: 0}})
        await runtime.flushPendingDataLocally('after-targeted-edit')
        expect(commit).toHaveBeenCalledOnce()
        if (scope === 'metadata') expect(commit.mock.calls[0][0]).toMatchObject({unitMutations: [{key: '["character","sparse-owner","desc"]', type: 'set', value: 'Real targeted edit'}]})
        expect(commit.mock.calls.flatMap(([input]) => input.rootMutations ?? []).filter((value) => value.key !== 'characterOrder')).toEqual(scope === 'presets' ? [{type: 'set', key: 'currentPluginProvider', value: 'Explicit root edit'}] : [])
        expect((await store.readRoot()).value).not.toHaveProperty('translatorMaxResponse')
    })

    it.each(['refresh', 'recovery'] as const)('installs an activated library with index selections and no stale character selection (%s)', async (path) => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.personas = [{...initial.personas[0], id: 'persona-a', name: 'A'}, {...initial.personas[0], id: 'persona-b', name: 'B'}]
        initial.selectedPersona = 1
        initial.botPresets = [{...initial.botPresets[0], id: 'preset-a', name: 'A'}, {...initial.botPresets[0], id: 'preset-b', name: 'B'}]
        initial.botPresetsId = 1
        const character = (chaId: string) => ({type: 'character', chaId, name: chaId, chatPage: 0, chatFolders: [], chats: [{id: `${chaId}-chat`, message: []}]})
        initial.characters = [character('first'), character('owner')] as unknown as Database['characters']
        const store = new IndexedDbPersistentDataStore(`activated-selection-${path}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const activated = {...structuredClone(initial), characters: [character('owner'), character('server-only')]} as unknown as Database
        const pause = runtime.withPausedPersistentWrites('activation', async (token) => {
            const guard = runtime.beginActivatedLibraryGuard(token)
            await store.replaceFromDatabase(activated, token.revision)
            if (path === 'recovery') throw new Error('Synthetic activation result lost')
            await runtime.refreshActivatedLibraryUnderPause(token)
            guard.complete()
        })
        if (path === 'recovery') {
            await expect(pause).rejects.toThrow('Synthetic activation result lost')
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({projection: 'applied'})
        } else await pause
        const database = getDatabase()
        expect(typeof database.selectedPersona).toBe('number')
        expect(database.personas[database.selectedPersona].id).toBe('persona-b')
        expect(typeof database.botPresetsId).toBe('number')
        expect(database.botPresets[database.botPresetsId].id).toBe('preset-b')
        expect(database.characters.map((value) => value.chaId)).toEqual(['owner', 'server-only'])
        expect(get(selectedCharID)).toBe(-1)
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('activated-no-op')
        expect(commit).not.toHaveBeenCalled()
    })

    it.each(['refresh', 'recovery'] as const)('installs an activated library with the root fields boot prepares (%s)', async (path) => {
        const previousGlobals = {indexedDB: globalThis.indexedDB, IDBKeyRange: globalThis.IDBKeyRange}
        vi.resetModules()
        Object.assign(globalThis, {indexedDB: new IDBFactory(), IDBKeyRange})
        try {
            await import('../stores.svelte')
            const databaseModule = await import('./database.svelte')
            const runtimeModule = await import('./persistentDataRuntime.svelte')
            const factory = await import('./persistentDataStoreFactory')
            const preparation = await import('./databasePreparation')
            const catalog = await import('./workingSetCatalog')
            const { bootstrapPersistentDatabase } = await import('./persistentBootstrap')
            const character = (chaId: string) => ({type: 'character', chaId, name: chaId, chatPage: 0, chatFolders: [], chats: [{id: `${chaId}-chat`, message: []}]})
            // A stored root with neither field is valid input; only the working set receives them.
            const library = (username: string, ids: string[]) => ({apiType: 'openrouter', username, formatversion: 5,
                botPresets: [{id: 'preset-a', name: 'A'}], pluginCustomStorage: {}, characters: ids.map(character)}) as unknown as Database
            const raw = factory.getRawPersistentDataStore()
            await raw.open()
            await raw.replaceFromDatabase(library('Local', ['owner']), 0)
            const runtime = runtimeModule.getPersistentDataRuntime()
            const local = await bootstrapPersistentDatabase({
                store: runtime.store,
                prepareDatabase: preparation.prepareDatabaseForBootstrap,
                prepareRoot: preparation.preparePersistentRootForWorkingSet,
                projectScalableWorkingSet: (input) => catalog.projectCatalogWorkingSet(input.root, input.characters,
                    catalog.createCatalogPresetWorkingSet(input.presetCatalog, input.activePreset)),
            })
            databaseModule.setDatabase(local.database)
            await runtime.initializeActiveWorkingSet(databaseModule.getDatabase())
            expect(databaseModule.getDatabase().characterOrder).toEqual([])
            expect(databaseModule.getDatabase().customSidebarItems).toEqual([])

            const pause = runtime.withPausedPersistentWrites('activation', async (token) => {
                const guard = runtime.beginActivatedLibraryGuard(token)
                await raw.replaceFromDatabase(library('Activated', ['owner', 'server-only']), token.revision)
                if (path === 'recovery') throw new Error('Synthetic activation result lost')
                await runtime.refreshActivatedLibraryUnderPause(token)
                guard.complete()
            })
            if (path === 'recovery') {
                await expect(pause).rejects.toThrow('Synthetic activation result lost')
                await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({projection: 'applied'})
            } else await pause

            const database = databaseModule.getDatabase()
            expect(database.username).toBe('Activated')
            expect(database.characters.map((value) => value.chaId)).toEqual(['owner', 'server-only'])
            expect(database.characterOrder).toEqual([])
            expect(database.customSidebarItems).toEqual([])
            const commit = vi.spyOn(raw, 'commit')
            await runtime.flushPendingDataLocally('activated-prepared-no-op')
            expect(commit).not.toHaveBeenCalled()
            expect((await raw.readRoot()).value).not.toHaveProperty('characterOrder')
            expect((await raw.readRoot()).value).not.toHaveProperty('customSidebarItems')
        } finally {
            Object.assign(globalThis, previousGlobals)
        }
    })

    it.each([false, true])('commits the explicit order and leaves concurrent root deltas to the next flush without copying defaults (failure=%s)', async (fail) => {
        const initial = {username: 'Before', translator: 'Before', botPresets: [{id: 'preset', name: 'Preset'}], botPresetsId: 0, personas: [{id: 'persona', name: 'Persona', prompt: ''}], selectedPersona: 0, plugins: [],
            characterOrder: ['owner'], removedRoot: 'Remove', characters: [{type: 'character', chaId: 'owner', name: 'Owner', chats: []}]} as unknown as Database
        const store = new IndexedDbPersistentDataStore(`sparse-concurrent-root-${fail}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const commit = vi.spyOn(store, 'commit')
        if (fail) commit.mockRejectedValueOnce(new Error('Synthetic root commit failure'))
        let attempts = 0
        const mutate = () => runtime.mutatePersistentCharacterDetail('owner', 'explicit-concurrent-root', async ({root, character}) => {
            const concurrent = ++attempts === 1 ? 'Concurrent edit' : 'Concurrent retry edit'
            removeCharacterIdFromOrder(root, 'owner')
            character.desc = 'Explicit detail'
            await Promise.resolve()
            getDatabase().translator = concurrent
            const live = getDatabase() as unknown as Record<string, unknown>
            delete live.removedRoot
            live.addedRoot = {concurrent: true}
        }, { characterOrder: true })
        if (fail) {
            await expect(mutate()).rejects.toThrow('Synthetic root commit failure')
            expect((await store.readRoot()).value).toMatchObject({characterOrder: ['owner'], translator: 'Before', removedRoot: 'Remove'})
            expect((await store.readCharacter('owner'))!.value).not.toHaveProperty('desc')
            await runtime.flushPendingDataLocally('retry-live-root-deltas')
            expect((await store.readRoot()).value).toMatchObject({characterOrder: ['owner'], translator: 'Concurrent edit'})
        }
        await mutate()
        const accepted = (await store.readRoot()).value
        expect(accepted).toMatchObject({characterOrder: [], translator: fail ? 'Concurrent edit' : 'Before'})
        expect(getDatabase().characterOrder).toEqual([])
        expect(accepted).not.toHaveProperty('translatorMaxResponse')
        expect((await store.readCharacter('owner'))!.value).toMatchObject({desc: 'Explicit detail'})
        await runtime.flushPendingDataLocally('remaining-concurrent-view')
        const flushed = (await store.readRoot()).value
        expect(flushed).toMatchObject({characterOrder: [], translator: fail ? 'Concurrent retry edit' : 'Concurrent edit', addedRoot: {concurrent: true}})
        expect(flushed).not.toHaveProperty('removedRoot')
        const roots = commit.mock.calls.flatMap(([input]) => input.rootMutations ?? [])
        expect(roots.map((value) => value.key).filter((key) => !['characterOrder', 'translator', 'removedRoot', 'addedRoot'].includes(key))).toEqual([])
    })

    it('observes and persists edits through a retained module during and after a preset import', async () => {
        const initial = {
            username: 'Before', botPresets: [], botPresetsId: 0, plugins: [],
            characters: [{ type: 'character', chaId: 'actor', name: 'Actor', chatPage: 0, chatFolders: [],
                chats: [{ id: 'chat', name: 'Chat', note: '', localLore: [], message: [], scriptstate: { $hp: '1' } }] }],
            modules: [{ id: 'module', name: 'Synthetic module', description: '' }],
        } as unknown as Database
        const indexedDB = new IDBFactory()
        const store = new IndexedDbPersistentDataStore('root-publication-edit', indexedDB, IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabaseLite(initial)
        selectedCharID.set(0)
        const runtime = createPersistentDataRuntime({ store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value })
        await runtime.initializeActiveWorkingSet(getDatabase())
        const markDirty = vi.fn((bytes: number) => runtime.markPersistentDataDirty(bytes))
        const dispose = observePersistentSaveChanges({
            readDatabase: getDatabase, readSelectedCharacter: () => getDatabase().characters[0], markDirty,
        })
        const commit = vi.spyOn(store, 'commit')
        try {
            flushSync()
            const module = getDatabase().modules[0]
            await runtime.mutatePersistentPresets('import-preset', ({ root, presets }) => {
                module.name = 'Edited during the import'
                presets.push({ id: 'imported', name: 'Imported' } as Database['botPresets'][number])
                root.currentPluginProvider = 'After'
            })
            // The import stores the preset alone; the module edit stays pending.
            expect(commit).toHaveBeenCalledOnce()
            expect(JSON.stringify(commit.mock.calls[0][0])).not.toContain('Edited during the import')
            flushSync()
            expect(getDatabase().modules[0]).toBe(module)
            expect(module.name).toBe('Edited during the import')
            markDirty.mockClear()
            module.description = 'Edited after publication'
            flushSync()
            expect(markDirty).toHaveBeenCalled()
            await runtime.flushPendingDataLocally('synthetic-retained-editor')

            // A script after the module edit must save its own change without writing the module again.
            commit.mockClear()
            await processMultiCommand('/setvar key=hp 2')
            flushSync()
            await runtime.flushPendingDataLocally('script-variable')
            for (const [input] of commit.mock.calls) {
                expect(input.root).toBeUndefined()
                expect(input.rootMutations ?? []).toEqual([])
                expect(input.unitMutations ?? []).toEqual([])
            }
            const reopened = new IndexedDbPersistentDataStore('root-publication-edit', indexedDB, IDBKeyRange)
            await reopened.open()
            expect((await reopened.readConversation('actor', 'chat'))?.value.scriptstate).toEqual({ $hp: '2' })
            expect((await reopened.readRoot()).value).toMatchObject({
                currentPluginProvider: 'After', modules: [{ name: 'Edited during the import', description: 'Edited after publication' }],
            })
            expect((await reopened.queryPresets()).items.map((item) => item.id)).toEqual(['imported'])
        } finally {
            dispose()
        }
    })

    it.each(['root', 'preset', 'character'] as const)(
        'keeps unchanged editor data attached during %s publication', (kind) => {
            setDatabaseLite({
                username: 'Before', botPresets: [], characters: [], plugins: [],
                promptTemplate: [{ type: 'plain', text: 'Synthetic prompt', role: 'system' }],
                modules: [{ id: 'synthetic-module', name: 'Synthetic module', description: '' }],
                personas: [{ id: 'synthetic-persona', name: 'Synthetic persona', prompt: '' }],
                globalscript: [{ comment: 'Synthetic regex', in: '', out: '', type: 'editinput' }],
            } as unknown as Database)
            const database = getDatabase()
            const references = [database.promptTemplate, database.modules, database.personas, database.globalscript]
            const root = JSON.parse(JSON.stringify(capturePersistentRoot(database)))
            root.username = 'After'
            const adapter = createProductionStateAdapter()
            if (kind === 'root') patchWorkingSetRoot(database, root)
            if (kind === 'preset') adapter.publishPresetWorkingSet!({ revision: 2, rootMutations: [{ type: 'set', key: 'username', value: 'After' }], presets: [] })
            if (kind === 'character') adapter.publishCharacterMutation!({
                revision: 2, kind: 'detail', characterId: 'absent', character: null,
                rootMutations: [{ type: 'set', key: 'username', value: root.username }, { type: 'set', key: 'modules', value: root.modules }],
            })
            expect(database.username).toBe('After')
            for (const [index, current] of [database.promptTemplate, database.modules, database.personas, database.globalscript].entries()) {
                expect(current).toBe(references[index])
            }
            const module = references[1][0] as Database['modules'][number]
            module.description = 'Edited after publication'
            expect(adapter.captureRoot().modules[0].description).toBe('Edited after publication')
        },
    )

    it.each(['character'])('tracks cold selection and subsequent %s edits in the same canonical capture', (type) => {
        setDatabaseLite({
            botPresets: [], plugins: [], pluginCustomStorage: {},
            characters: ['a', 'b'].map((id) => ({
                type, chaId: id, name: id, chatPage: 0,
                chats: [{ id: `chat-${id}`, note: '', message: [] }],
            })),
        } as unknown as Database)
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        const capture = adapter.canonicalCapture!
        expect(capture.character()).toBeNull()
        for (const index of [0, 1, 0]) {
            selectedCharID.set(index)
            expect(capture.character()).toBe(canonicalJson(adapter.captureSelectedCharacter()))
            const character = getDatabase().characters[index]
            character.name = '수정 🙂'
            character.chats[0].note = 'Synthetic nested edit'
            expect(capture.character()).toBe(canonicalJson(adapter.captureSelectedCharacter()))
            character.name = ''
            expect(capture.character()).toBe(canonicalJson(adapter.captureSelectedCharacter()))
        }
    })

    it.each(['modules', 'loadouts', 'customModels', 'personas', 'protectedPresetValues', 'explicitGlobalChatVariables'] as const)(
        'converges an empty %s projection omitted from the accepted root without a durable write', async (field) => {
            const initial = {username: 'Before', botPresets: [], botPresetsId: 0, characters: [], plugins: [],
                globalChatVariables: {}, explicitGlobalChatVariables: {}} as unknown as Database
            delete initial[field]
            setDatabaseLite(initial)
            selectedCharID.set(-1)
            const adapter = createProductionStateAdapter()
            const commit = vi.fn(async ({expectedRevision}) => ({revision: expectedRevision + 1}))
            const coordinator = new SaveCoordinator({store: createStoreStub({commit}), ...adapter})
            coordinator.initialize(1)
            coordinator.adoptAppliedUnitState(1, [{type: 'delete', key: field}], null, [])
            const current = getDatabase() as unknown as Record<string, unknown>
            current[field] = field.endsWith('Values') || field === 'explicitGlobalChatVariables' ? {} : []
            const capture = adapter.canonicalCapture!
            const rootEntries = capture.rootEntries.bind(capture)
            let captures = 0
            vi.spyOn(capture, 'rootEntries').mockImplementation(() => {
                if (++captures > 12) throw new Error('Non-converging empty split-root projection')
                return rootEntries()
            })
            coordinator.markPersistentDataDirty(1)
            await coordinator.flushPendingDataLocally('empty-split-root-projection')
            expect(commit).not.toHaveBeenCalled()
            expect(coordinator.revision).toBe(1)
            expect(coordinator.hasPendingPersistenceWork).toBe(false)
            expect(captures).toBeLessThanOrEqual(2)
            getDatabase().username = 'Real edit'
            coordinator.markPersistentDataDirty(1)
            await coordinator.flushPendingDataLocally('after-empty-projection')
            expect(commit).toHaveBeenCalledExactlyOnceWith({expectedRevision: 1,
                rootMutations: [{key: 'username', type: 'set', value: 'Real edit'}]})
        },
    )

    it.each(['explicitGlobalChatVariables', 'protectedPresetValues'] as const)(
        'persists real %s additions and deletions after empty projection convergence', async (field) => {
            setDatabaseLite({username: 'Before', botPresets: [], botPresetsId: 0, characters: [], plugins: [],
                globalChatVariables: {}, explicitGlobalChatVariables: {}, protectedPresetValues: {}} as unknown as Database)
            selectedCharID.set(-1)
            const adapter = createProductionStateAdapter()
            const commit = vi.fn(async ({expectedRevision}) => ({revision: expectedRevision + 1}))
            const coordinator = new SaveCoordinator({store: createStoreStub({commit}), ...adapter})
            coordinator.initialize(1)
            coordinator.adoptAppliedUnitState(1, [{type: 'delete', key: field}], null, [])
            coordinator.markPersistentDataDirty(1)
            await coordinator.flushPendingDataLocally('empty-map-projection')
            expect(commit).not.toHaveBeenCalled()
            const map = getDatabase()[field] as Record<string, unknown>
            const key = field === 'explicitGlobalChatVariables' ? 'ordinary' : 'seperateModels'
            const unitKey = JSON.stringify([field === 'explicitGlobalChatVariables' ? 'variable' : 'preset-protected', key])
            const value = field === 'explicitGlobalChatVariables' ? 'Real value' : {memory: 'Real value'}
            map[key] = value
            coordinator.markPersistentDataDirty(1)
            await coordinator.flushPendingDataLocally('real-map-add')
            expect(commit).toHaveBeenCalledExactlyOnceWith({expectedRevision: 1, rootMutations: [],
                unitMutations: [{key: unitKey, type: 'set', value}]})
            delete map[key]
            coordinator.markPersistentDataDirty(1)
            await coordinator.flushPendingDataLocally('real-map-delete')
            expect(commit).toHaveBeenCalledTimes(2)
            expect(commit.mock.calls[1][0]).toEqual({expectedRevision: 2, rootMutations: [],
                unitMutations: [{key: unitKey, type: 'delete'}]})
            await coordinator.flushPendingDataLocally('empty-map-again')
            expect(commit).toHaveBeenCalledTimes(2)
            expect(coordinator.hasPendingPersistenceWork).toBe(false)
        },
    )

    it('retains genuine split-root units when an empty projection accompanies a failed commit', async () => {
        setDatabaseLite({username: 'Before', botPresets: [], botPresetsId: 0, characters: [], plugins: [],
            globalChatVariables: {}, explicitGlobalChatVariables: {},
            modules: [{id: 'module', name: 'Module', description: 'Before'}]} as unknown as Database)
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        const commit = vi.fn().mockRejectedValueOnce(new Error('Synthetic failure'))
            .mockImplementation(async ({expectedRevision}) => ({revision: expectedRevision + 1}))
        const coordinator = new SaveCoordinator({store: createStoreStub({commit}), ...adapter})
        coordinator.initialize(1)
        coordinator.adoptAppliedUnitState(1, [{type: 'delete', key: 'explicitGlobalChatVariables'}], null, [])
        getDatabase().modules[0].description = 'Real record edit'
        coordinator.markPersistentDataDirty(1)
        await expect(coordinator.flushPendingDataLocally('mixed-empty-real-unit')).rejects.toThrow('Synthetic failure')
        expect(coordinator.hasPendingPersistenceWork).toBe(true)
        await coordinator.flushPendingDataLocally('retry-mixed-empty-real-unit')
        expect(commit).toHaveBeenCalledTimes(2)
        for (const [input] of commit.mock.calls) expect(input).toEqual({expectedRevision: 1, rootMutations: [], unitMutations: [
            {key: '["record","modules","module"]', type: 'set', value: {id: 'module', name: 'Module', description: 'Real record edit'}},
        ]})
        expect(coordinator.hasPendingPersistenceWork).toBe(false)
    })

    it('uses canonical captures for immediate production edits and emits a small delta', async () => {
        setDatabaseLite({
            username: 'Before',
            customBackground: 'x'.repeat(6 * 1024 * 1024),
            botPresets: [],
            plugins: [],
            characters: [
                {
                    type: 'character',
                    chaId: 'synthetic-large',
                    name: 'Synthetic',
                    chatPage: 0,
                    chats: [
                        {
                            id: 'synthetic-chat',
                            message: [{ role: 'char', data: 'x'.repeat(2 * 1024 * 1024) }],
                        },
                    ],
                },
            ],
            pluginCustomStorage: {},
        } as unknown as Database)
        selectedCharID.set(0)
        const adapter = createProductionStateAdapter()
        expect(adapter.canonicalCapture).toBeDefined()
        const commit = vi.fn(async () => ({ revision: 2 }))
        const coordinator = new SaveCoordinator({
            ...adapter,
            captureRoot: () => {
                throw new Error('Must use the production canonical capture')
            },
            store: createStoreStub({ commit }),
        })
        coordinator.initialize(1)
        getDatabase().username = 'Immediately changed'
        coordinator.markPersistentDataDirty(1)
        const parse = vi.spyOn(JSON, 'parse')
        try {
            await coordinator.flushPendingData('immediate-production-mutation')
            expect(parse.mock.calls.some(([value]) => value.length > 1024 * 1024)).toBe(false)
        } finally {
            parse.mockRestore()
        }
        expect(commit).toHaveBeenCalledExactlyOnceWith({
            expectedRevision: 1,
            rootMutations: [{ type: 'set', key: 'username', value: 'Immediately changed' }],
        })
        expect(JSON.stringify(commit.mock.calls[0]).length).toBeLessThan(256)
    })

    it('adopts a small production root edit without decoding an unchanged large background in the renderer', async () => {
        const initial = {
            username: 'Before', customBackground: 'x'.repeat(6 * 1024 * 1024),
            botPresets: [], plugins: [], characters: [], pluginCustomStorage: {},
            modules: [{ id: 'module', name: 'Before', description: '' }],
        } as unknown as Database
        const store = new IndexedDbPersistentDataStore('cached-root-adoption', new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabaseLite(initial)
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        const runtime = createPersistentDataRuntime({ store, state: adapter, prepareDatabase: async (value) => value })
        await runtime.initializeActiveWorkingSet(getDatabase())
        const coordinator = new SaveCoordinator({ store, ...adapter })
        coordinator.initialize(runtime.revision)
        const originalParse = JSON.parse
        let inBackendCommit = false
        const rendererParseLengths: number[] = []
        const parse = vi.spyOn(JSON, 'parse').mockImplementation((value, reviver) => {
            if (!inBackendCommit) rendererParseLengths.push(value.length)
            return originalParse(value, reviver)
        })
        const originalCommit = store.commit.bind(store)
        // IndexedDB's backend root clone is outside the renderer capture/adoption path.
        const commit = vi.spyOn(store, 'commit').mockImplementation(async (request) => {
            inBackendCommit = true
            try { return await originalCommit(request) }
            finally { inBackendCommit = false }
        })
        try {
            getDatabase().modules[0].name = 'After'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingData('cached-root-adoption')
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingData('cached-root-no-echo')
            expect(rendererParseLengths.some((length) => length > 1024 * 1024)).toBe(false)
        } finally {
            parse.mockRestore()
        }
        expect(commit).toHaveBeenCalledTimes(1)
        const persisted = (await store.readRoot()).value
        expect(persisted.modules[0].name).toBe('After')
        expect(persisted.customBackground).toBe(initial.customBackground)
    })

    it.each(['root', 'preset', 'mirror', 'selection'] as const)('retains concurrent catalog preset edits during async %s unit projection', async (scope) => {
        const initial = {
            language: 'en', mainPrompt: 'Initial prompt', botPresetsId: 0,
            botPresets: [{ id: 'resident-preset', name: 'Initial preset', mainPrompt: 'Initial prompt' },
                { id: 'other-preset', name: 'Other preset', mainPrompt: 'Other prompt' }],
            plugins: [], characters: [], pluginCustomStorage: {},
        } as unknown as Database
        const store = new IndexedDbPersistentDataStore(`catalog-preset-race-${scope}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabaseLite(projectCompleteScalableWorkingSet(initial, null, revision))
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        const runtime = createPersistentDataRuntime({store, state: adapter, prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        expect(adapter.capturePresets?.()).toBeNull()
        expect(adapter.capturePresetRecords?.()).toHaveLength(1)
        let entered!: () => void
        const reading = new Promise<void>((resolve) => { entered = resolve })
        let release!: () => void
        const blocked = new Promise<void>((resolve) => { release = resolve })
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementationOnce(async (requested) => {
            const lease = await acquire(requested)
            if (scope === 'preset' || scope === 'selection') {
                const read = lease.readPreset.bind(lease)
                vi.spyOn(lease, 'readPreset').mockImplementationOnce(async (id) => {
                    const value = await read(id)
                    entered()
                    await blocked
                    return value
                })
            } else {
                const read = lease.readRootSelection.bind(lease)
                vi.spyOn(lease, 'readRootSelection').mockImplementationOnce(async (selection) => {
                    const value = await read(selection)
                    entered()
                    await blocked
                    return value
                })
            }
            return lease
        })
        const commit = vi.spyOn(store, 'commit')
        const mirrorEdit = scope === 'mirror' || scope === 'selection'
        const projected = runtime.commitPersistentUnitIntent('catalog-preset-race', [{
            key: scope === 'selection' ? '["root","botPresetsId"]' : scope === 'preset' ? '["preset","resident-preset","name"]' : '["root","language"]',
            type: 'set', value: scope === 'selection' ? 'other-preset' : scope === 'preset' ? 'Received preset' : 'ko',
        }])
        await reading
        if (mirrorEdit) getDatabase().mainPrompt = 'Concurrent prompt'
        else getDatabase().botPresets[0].name = 'Concurrent preset'
        runtime.markPersistentDataDirty(1)
        release()
        await projected
        if (mirrorEdit) {
            expect(getDatabase().mainPrompt).toBe(scope === 'selection' ? 'Other prompt' : 'Concurrent prompt')
            expect(getDatabase().botPresets.find((value) => value['id'] === 'resident-preset')?.mainPrompt).toBe('Concurrent prompt')
            expect((await store.readPreset('resident-preset'))?.value.mainPrompt).toBe('Initial prompt')
        } else {
            expect(getDatabase().botPresets[0].name).toBe('Concurrent preset')
            expect((await store.readPreset('resident-preset'))?.value.name).toBe(scope === 'root' ? 'Initial preset' : 'Received preset')
        }
        await runtime.flushPendingDataLocally('persist-concurrent-catalog-preset')
        if (mirrorEdit) {
            expect((await store.readPreset('resident-preset'))?.value.mainPrompt).toBe('Concurrent prompt')
            expect((await store.readPreset('other-preset'))?.value.mainPrompt).toBe('Other prompt')
        } else expect((await store.readPreset('resident-preset'))?.value.name).toBe('Concurrent preset')
        expect(commit).toHaveBeenCalledTimes(2)
        await runtime.flushPendingDataLocally('catalog-preset-no-echo')
        expect(commit).toHaveBeenCalledTimes(2)
    })

    it('writes nothing to the working set for receives that affected nothing', async () => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'resident-preset'
        initial.personas[0].id = 'resident-persona'
        const store = new IndexedDbPersistentDataStore('receive-without-affected-keys', new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(projectCompleteScalableWorkingSet(initial, null, revision))
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        const runtime = createPersistentDataRuntime({store, state: adapter, prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('receive-without-affected-keys-settle')
        const flush = vi.spyOn(adapter, 'beforeCapture')
        const derive = vi.spyOn(adapter, 'afterRemoteApply')
        const lease = vi.spyOn(store, 'acquireRevision')
        store.lwwStageReceive = async () => undefined
        store.lwwApplyReceive = async () => ({revision: runtime.revision, affectedKeys: [], heldKeys: [], deferredKeys: []})
        store.lwwFinishReceive = async () => undefined
        const committedRevision = runtime.revision
        const markDirty = vi.fn()
        const dispose = observePersistentSaveChanges({readDatabase: getDatabase, readSelectedCharacter: () => null, markDirty})
        try {
            flushSync()
            markDirty.mockClear()
            const database = getDatabase()
            const keys = Object.keys(database)
            const variables = database.globalChatVariables
            const template = database.promptTemplate
            const commit = vi.spyOn(store, 'commit')
            for (const requestId of ['empty', 'echo']) {
                await runtime.applyLwwReceive({bindingAuthority: '1', requestId, changes: [], progress: {kind: 'server', cursor: '1'}, admittedTimeUpperMs: '100'})
            }
            flushSync()
            expect(flush).not.toHaveBeenCalled()
            expect(derive).not.toHaveBeenCalled()
            expect(lease).not.toHaveBeenCalled()
            expect(markDirty).not.toHaveBeenCalled()
            expect(getDatabase()).toBe(database)
            expect(Object.keys(database)).toEqual(keys)
            expect(database.globalChatVariables).toBe(variables)
            expect(database.promptTemplate).toBe(template)
            expect(runtime.revision).toBe(committedRevision)
            await runtime.flushPendingDataLocally('receive-without-affected-keys')
            expect(commit).not.toHaveBeenCalled()
        } finally {
            dispose()
        }
    })

    it('adopts received protected flags and explicit toggles without creating preset or toggle echoes', async () => {
        const initial = {
            botPresetsId: 0, doNotChangeSeperateModels: false, seperateModels: {memory: 'initial'},
            protectedPresetValues: {}, explicitGlobalChatVariables: {toggle_mode: 'initial'},
            globalChatVariables: {toggle_mode: 'initial'},
            botPresets: [{id: 'resident-preset', name: 'Preset', seperateModels: {memory: 'initial'}}],
            plugins: [], characters: [], pluginCustomStorage: {},
        } as unknown as Database
        const store = new IndexedDbPersistentDataStore('catalog-protected-no-echo', new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(projectCompleteScalableWorkingSet(initial, null, revision))
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        const runtime = createPersistentDataRuntime({store, state: adapter, prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const mutations = [
            {key: '["root","doNotChangeSeperateModels"]', type: 'set' as const, value: true},
            {key: '["preset-protected","seperateModels"]', type: 'set' as const, value: {memory: 'received'}},
            {key: '["toggle","toggle_mode"]', type: 'set' as const, value: 'received-toggle'},
        ]
        store.lwwStageReceive = async () => undefined
        store.lwwApplyReceive = async () => {
            const result = await store.commit({expectedRevision: runtime.revision, unitMutations: mutations})
            return {...result, affectedKeys: mutations.map((value) => value.key), heldKeys: [], deferredKeys: []}
        }
        store.lwwFinishReceive = async () => undefined
        const commit = vi.spyOn(store, 'commit')
        await runtime.applyLwwReceive({bindingAuthority: '1', requestId: 'protected-receive', changes: [], progress: {kind: 'server', cursor: '1'}, admittedTimeUpperMs: '100'})
        expect(getDatabase().doNotChangeSeperateModels).toBe(true)
        expect(getDatabase().protectedPresetValues?.seperateModels).toEqual({memory: 'received'})
        expect(getDatabase().seperateModels).toEqual({memory: 'received', emotion: '', translate: '', otherAx: ''})
        expect(getDatabase().globalChatVariables.toggle_mode).toBe('received-toggle')
        expect(getDatabase().explicitGlobalChatVariables?.toggle_mode).toBe('received-toggle')
        expect((await store.readPreset('resident-preset'))?.value.seperateModels).toEqual({memory: 'initial'})
        commit.mockClear()
        await runtime.flushPendingDataLocally('protected-receive-no-echo')
        expect(commit).not.toHaveBeenCalled()
    })

    it('restores only affected activation entries, selection and residency', () => {
        const selected = {
            type: 'character',
            chaId: 'char-a',
            name: 'Selected',
            chats: [
                {
                    id: 'chat-a',
                    name: 'Chat',
                    note: '',
                    localLore: [],
                    message: [],
                },
            ],
            chatPage: 0,
        }
        const related = createCatalogCharacterStub({
            id: 'char-b',
            configuredIndex: 1,
            conversationCount: 2,
            name: 'Related',
            type: 'character',
            recentAt: 0,
            trashed: false,
        })
        const unaffected = {
            type: 'character',
            chaId: 'char-c',
            name: 'Unaffected',
            chats: [],
        }
        setDatabaseLite({
            botPresets: [],
            plugins: [],
            characters: [selected, related, unaffected],
        } as unknown as Database)
        selectedCharID.set(0)
        const residentSelected = getDatabase().characters[0]
        const residentRelated = getDatabase().characters[1]
        workingSetResidency.markCharacterHydrated('char-a')
        workingSetResidency.reconcileConversationResidency(residentSelected)
        workingSetResidency.markCharacterReleased('char-b')
        const restore = createProductionStateAdapter()
            .captureActivationRollback!(['char-a', 'char-b'])

        getDatabase().characters[0] = {
            type: 'character',
            chaId: 'char-a',
            name: 'Tentative selected',
            chats: [],
        } as any
        getDatabase().characters[1] = {
            type: 'character',
            chaId: 'char-b',
            name: 'Tentative related',
            chats: [],
        } as any
        getDatabase().characters[2].name = 'Concurrent unaffected edit'
        selectedCharID.set(1)
        workingSetResidency.markCharacterReleased('char-a')
        workingSetResidency.markCharacterHydrated('char-b')

        restore()

        expect(getDatabase().characters[0]).toBe(residentSelected)
        expect(getDatabase().characters[1]).toBe(residentRelated)
        expect(getDatabase().characters[2].name).toBe(
            'Concurrent unaffected edit',
        )
        expect(get(selectedCharID)).toBe(0)
        expect(workingSetResidency.isCharacterReleased('char-a')).toBe(false)
        expect(
            workingSetResidency.canReleaseConversation(
                residentSelected,
                'chat-a',
            ),
        ).toBe(false)
        expect(workingSetResidency.isCharacterReleased('char-b')).toBe(true)
    })

    it.each([
        { released: 'char-b', eviction: true, selectedAfter: -1, stub: true },
        { released: 'char-a', eviction: true, selectedAfter: 1, stub: true },
        { released: 'char-b', eviction: false, selectedAfter: 1, stub: false },
    ])('never leaves the selection on a released character ($released, eviction=$eviction)', ({ released, eviction, selectedAfter, stub }) => {
        const character = (chaId: string) => ({
            type: 'character', chaId, name: chaId, chatPage: 0, chatFolders: [],
            chats: [{ id: `${chaId}-chat`, name: 'Chat', note: '', localLore: [], message: [] }],
        })
        setDatabaseLite({
            botPresets: [],
            plugins: [],
            characters: [character('char-a'), character('char-b')],
        } as unknown as Database)
        selectedCharID.set(1)
        workingSetResidency.setEvictionAllowed(eviction)

        createProductionStateAdapter().releaseInactiveCharacter!(released)

        const releasedCharacter = getDatabase().characters.find((value) => value.chaId === released)!
        expect(isCatalogCharacterStub(releasedCharacter)).toBe(stub)
        expect(get(selectedCharID)).toBe(selectedAfter)
        expect(workingSetResidency.isCharacterReleased(released)).toBe(stub)
    })

    it('reports selected lifecycle policy, operation and viewport budget', () => {
        setDatabaseLite({
            botPresets: [],
            characters: [],
            plugins: [],
        } as unknown as Database)
        workingSetResidency.setEvictionAllowed(true)
        doingChat.set(false)
        const adapter = createProductionStateAdapter()
        const operationTransitions: boolean[] = []
        const unsubscribeOperation = adapter.subscribeConversationOperationActive?.(
            (active) => operationTransitions.push(active),
        )

        expect(adapter.canUseWindowedSelectedConversation?.()).toBe(true)
        expect(adapter.isConversationOperationActive?.()).toBe(false)
        expect(adapter.conversationViewportRowBudget).toBe(
            getRuntimePerformanceBudgets().chatMountedMessageBudget,
        )

        workingSetResidency.setEvictionAllowed(false)
        doingChat.set(true)

        expect(adapter.canUseWindowedSelectedConversation?.()).toBe(false)
        expect(adapter.isConversationOperationActive?.()).toBe(true)
        doingChat.set(false)
        expect(operationTransitions).toEqual([false, true, false])
        unsubscribeOperation?.()
    })

    it('clears old residency before the synchronous projector records the replacement', () => {
        const initial = {
            botPresetsId: 0,
            botPresets: [{ name: 'Active' }],
            characters: [{
                type: 'character',
                chaId: 'selected-a',
                name: 'Selected',
                chats: [],
            }],
        } as unknown as Database
        const replacement = {
            ...initial,
            characters: [{
                type: 'character',
                chaId: 'member-a',
                name: 'Member',
                personality: 'resident detail',
                chats: [],
            }, initial.characters[0], {
                type: 'character',
                chaId: 'inactive',
                name: 'Inactive',
                personality: 'must be released',
                chats: [],
            }],
        } as unknown as Database
        setDatabaseLite(initial)
        selectedCharID.set(0)
        workingSetResidency.markCharacterReleased('stale')
        let oldResidencyClearedBeforeProjection = false
        configurePersistentDataRuntime({
            projectWorkingSet(database, selectedCharacterId, selectedConversationId, activeIds) {
                oldResidencyClearedBeforeProjection =
                    !workingSetResidency.isCharacterReleased('stale')
                const projected = projectCompleteScalableWorkingSet(
                    database,
                    selectedCharacterId,
                    2,
                    activeIds,
                    selectedConversationId,
                )
                for (const character of projected.characters) {
                    if (isCatalogCharacterStub(character)) {
                        workingSetResidency.markCharacterReleased(character.chaId)
                    }
                }
                return projected
            },
        })

        createProductionStateAdapter().replaceDatabase(
            replacement,
            new Set(['selected-a', 'member-a']),
            true,
        )

        expect(oldResidencyClearedBeforeProjection).toBe(true)
        expect(workingSetResidency.isCharacterReleased('inactive')).toBe(true)
        expect(getDatabase().characters[0].personality).toBe('resident detail')
        expect(isCatalogCharacterStub(getDatabase().characters[2])).toBe(true)
    })

    it.each([false, true])('takes streaming state across a whole replacement from running generations only (running: %s)', (running) => {
        const chat = (id: string) => ({ id, name: 'Synthetic chat', message: [] })
        setDatabaseLite({ botPresetsId: 0, botPresets: [{ name: 'Active' }], characters: [] } as unknown as Database)
        selectedCharID.set(-1)
        // The replacement carries a saved flag and mode; only a running generation decides either.
        const replacement = { botPresetsId: 0, botPresets: [{ name: 'Active' }], characters: [{
            type: 'character', chaId: 'streaming-owner', name: 'Owner',
            chats: [{ ...chat('streaming-chat'), isStreaming: true, activeStreamingDisplayOptimizationMode: 'strong' }, chat('idle-chat')],
        }] } as unknown as Database
        if (running) setStreamingConversation('streaming-chat', 'balanced')
        try {
            createProductionStateAdapter().replaceDatabase(replacement, new Set(['streaming-owner']), false)
            const [streamed, idle] = getDatabase().characters[0].chats
            expect([streamed.isStreaming, streamed.activeStreamingDisplayOptimizationMode]).toEqual(running ? [true, 'balanced'] : [false, undefined])
            expect([idle.isStreaming, idle.activeStreamingDisplayOptimizationMode]).toEqual([false, undefined])
        } finally {
            clearStreamingConversation('streaming-chat')
        }
    })

    it.each(['replaceDatabase', 'publishCharacter', 'publishConversation'] as const)('fills the lorebook text a stored entry lacks when it installs a character (%s)', (seam) => {
        const stored = () => ({ key: null, secondkey: null, comment: null, content: null, mode: 'normal', insertorder: 100, alwaysActive: true, selective: false })
        const chat = (localLore: unknown[]) => ({ id: 'lore-chat', name: 'Synthetic chat', message: [], localLore })
        const owner = (globalLore: unknown[], localLore: unknown[]) => ({ type: 'character', chaId: 'lore-owner', name: 'Owner', globalLore, chats: [chat(localLore)] })
        const database = (characters: unknown[]) => ({ botPresetsId: 0, botPresets: [{ name: 'Active' }], characters }) as unknown as Database
        setDatabaseLite(database(seam === 'replaceDatabase' ? [] : [owner([], [])]))
        selectedCharID.set(-1)
        const adapter = createProductionStateAdapter()
        // Each seam receives entries as a store or an older writer left them.
        if (seam === 'replaceDatabase') adapter.replaceDatabase(database([owner([stored()], [stored()])]), new Set(['lore-owner']), false)
        else if (seam === 'publishCharacter') adapter.publishCharacter(owner([stored()], [stored()]) as never)
        else adapter.publishConversation('lore-owner', chat([stored()]) as never)
        const installed = getDatabase().characters[0]
        const filled = expect.objectContaining({ key: '', secondkey: '', comment: '', content: '' })
        expect(installed.chats[0].localLore).toEqual([filled])
        expect(installed.globalLore).toEqual(seam === 'publishConversation' ? [] : [filled])
    })

    it('preloads nested maximum plugin values from the installed plain database', async () => {
        const nestedValue = {
            list: [{ enabled: true }],
            settings: { mode: 'maximum' },
        }
        const storage = createPluginStorageStore({
            getStorageAuthorityEpoch: () => 0,
            assertPersistentMutationAllowed: vi.fn(),
            store: createStoreStub({
                open: async () => undefined,
                queryPluginStorage: async () => ({
                    revision: 1,
                    items: [{ owner: UNOWNED_PLUGIN_OWNER, key: 'nested', byteSize: 1 }],
                }),
                readPluginStorage: async () => ({ revision: 1, value: nestedValue }),
            }),
            mutate: async () => undefined,
        })
        const unregister = registerPluginStorageLifecycle(storage)
        const complete = {
            botPresets: [],
            pluginCustomStorage: { nested: nestedValue },
            characters: [],
        } as unknown as Database
        try {
            createProductionStateAdapter().installCompleteDatabase!(complete)

            await expect(storage.forOwner(UNOWNED_PLUGIN_OWNER).keys()).resolves.toEqual(['nested'])
            await expect(storage.forOwner(UNOWNED_PLUGIN_OWNER).getItem('nested')).resolves.toEqual(nestedValue)
            expect(await storage.forOwner(UNOWNED_PLUGIN_OWNER).getItem('nested')).not.toBe(nestedValue)
        } finally {
            unregister()
        }
    })
})

describe('preset chain override across a whole working-set replacement', () => {
    function presetDatabase(): Database {
        const database = normalizeDatabaseDefaults({} as Database)
        database.botPresets[0].id = 'preset-a'
        database.botPresets[0].mainPrompt = 'Prompt A'
        database.botPresets.push({ ...structuredClone(database.botPresets[0]), id: 'preset-b', name: 'Preset B', mainPrompt: 'Prompt B' })
        database.botPresetsId = 0
        database.mainPrompt = 'Prompt A'
        database.personas[0].id = 'persona'
        return database
    }

    it.each([true, false])('keeps the override when its preset is still present (resident=%s)', async (resident) => {
        const initial = presetDatabase()
        const store = new IndexedDbPersistentDataStore(`override-carry-${resident}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        setEffectivePresetOverride('preset-b')
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        const replacement = resident ? structuredClone(initial) : projectCompleteScalableWorkingSet(initial, null, revision, new Set())
        createProductionStateAdapter().replaceDatabase(replacement, new Set(), false)
        expect(getEffectivePresetId()).toBe('preset-b')
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        expect(getDatabase().botPresets.find((preset) => preset.id === 'preset-a')!.mainPrompt).toBe('Prompt A')
    })

    it.each([[true, true], [false, true], [true, false], [false, false]])('keeps the applied conversation binding only while a request runs (resident=%s, generating=%s)', async (resident, generating) => {
        const initial = presetDatabase()
        const store = new IndexedDbPersistentDataStore(`binding-carry-${resident}-${generating}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        await applyConversationPresetBinding(getDatabase(), { id: 'chat', promptPresetId: 'preset-b' } as Chat)
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        // A running request reads the mirrors as soon as the replacement is installed. Otherwise
        // the conversation the replacement selects, here none, gives the binding.
        doingChat.set(generating)
        const replacement = resident ? structuredClone(initial) : projectCompleteScalableWorkingSet(initial, null, revision, new Set())
        createProductionStateAdapter().replaceDatabase(replacement, new Set(), false)
        expect(getEffectivePresetId()).toBe(generating ? 'preset-b' : 'preset-a')
        expect(getDatabase().mainPrompt).toBe(generating ? 'Prompt B' : 'Prompt A')
        expect(getDatabase().botPresetsId).toBe(0)
    })

    it.each([undefined, 'fenced', 'failed'] as const)('reads the body of a binding the replacement holds as a summary, reporting no fenced read (%s)', async (refusal) => {
        const initial = presetDatabase()
        const store = new IndexedDbPersistentDataStore(`binding-carry-read-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        // Projected before the request applied its binding.
        const replacement = projectCompleteScalableWorkingSet(initial, null, revision, new Set())
        await applyConversationPresetBinding(getDatabase(), { id: 'chat', promptPresetId: 'preset-b' } as Chat)
        doingChat.set(true)
        const backgroundErrors: unknown[] = []
        // Before the page has started, nothing shows the error and the log keeps it.
        const failure = new Error('offline')
        const logged = vi.spyOn(console, 'error').mockImplementation(() => {})
        if (refusal !== 'failed') configurePersistentDataRuntime({ onBackgroundError: (error) => { backgroundErrors.push(error) } })
        let refused = false
        const presets: PresetSource = { store, withPausedPersistentWrites: refusal
            ? () => { refused = true; throw refusal === 'failed' ? failure : new PersistentMutationFencedError() }
            : (_reason, operation) => operation({ revision, mutationGeneration: 0 }) }
        try {
            createProductionStateAdapter({ presets: () => presets }).replaceDatabase(replacement, new Set(), false)
            if (refusal) {
                expect(refused).toBe(true)
                await new Promise((resolve) => setTimeout(resolve, 0))
            } else {
                await vi.waitFor(() => expect(getEffectivePresetId()).toBe('preset-b'))
                expect(getDatabase().mainPrompt).toBe('Prompt B')
            }
            expect(backgroundErrors).toEqual([])
            expect(logged.mock.calls.filter((call) => call.includes(failure))).toHaveLength(refusal === 'failed' ? 1 : 0)
        } finally {
            logged.mockRestore()
            configurePersistentDataRuntime({ onBackgroundError: undefined })
        }
    })

    it('keeps the applied conversation binding across a working set projected from the store', async () => {
        const initial = presetDatabase()
        const store = new IndexedDbPersistentDataStore(`binding-carry-pinned-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabase(projectCompleteScalableWorkingSet(initial, null, revision, new Set()))
        selectedCharID.set(-1)
        await carryPresetBinding('preset-b', {store, withPausedPersistentWrites: (_reason, operation) => operation({revision, mutationGeneration: 0})})
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        doingChat.set(true)
        const replacement = await projectScalableWorkingSetAtRevision(store, revision, { selectedCharacterId: null })
        createProductionStateAdapter().replaceDatabase(replacement, new Set(), false)
        expect(getEffectivePresetId()).toBe('preset-b')
        expect(getDatabase().mainPrompt).toBe('Prompt B')
    })

    it.each([['queryCharacters', 'binding'], ['preset-a', 'binding'], ['preset-a', 'override'], ['preset-c', 'binding']] as const)('keeps the preset a request applied while the replacement was read (paused on %s, %s)', async (paused, applied) => {
        const initial = presetDatabase()
        initial.botPresets.push({ ...structuredClone(initial.botPresets[0]), id: 'preset-c', name: 'Preset C', mainPrompt: 'Prompt C' })
        const store = new IndexedDbPersistentDataStore(`binding-during-projection-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabase(projectCompleteScalableWorkingSet(initial, null, revision, new Set()))
        selectedCharID.set(-1)
        const source: PresetSource = {store, withPausedPersistentWrites: (_reason, operation) => operation({revision, mutationGeneration: 0})}
        // The chain applied C before the replacement, so the projection reads it after the selection.
        if (paused === 'preset-c') await carryPresetOverride('preset-c', source)
        const lease = await store.acquireRevision(revision)
        let reading!: () => void
        const characterRead = new Promise<void>((resolve) => { reading = resolve })
        let resume!: () => void
        const resumed = new Promise<void>((resolve) => { resume = resolve })
        // The projection waits on a read while the request applies its preset.
        const reader = new Proxy(lease, { get: (target, key, receiver) => {
            const value = Reflect.get(target, key, receiver)
            return key === 'queryCharacters' || key === 'readPreset' ? async (...args: unknown[]) => {
                if (key === paused || args[0] === paused) { reading(); await resumed }
                return value.apply(target, args)
            } : value
        } })
        const projection = projectPinnedScalableWorkingSet(reader, { selectedCharacterId: null })
        await characterRead
        doingChat.set(true)
        await (applied === 'binding' ? carryPresetBinding : carryPresetOverride)('preset-b', source)
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        resume()
        const replacement = await projection
        await lease.release()
        createProductionStateAdapter().replaceDatabase(replacement, new Set(), false)
        expect(getEffectivePresetId()).toBe('preset-b')
        expect(getDatabase().mainPrompt).toBe('Prompt B')
    })

    it('reads the selected body when the projected selection fell back to a catalog summary', async () => {
        const initial = presetDatabase()
        initial.botPresetsId = 1
        initial.mainPrompt = 'Prompt B'
        const store = new IndexedDbPersistentDataStore(`selection-fallback-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        // The selected preset was removed on another device.
        const removed = await store.commit({ expectedRevision: revision, unitMutations: [{ key: '["root","botPresetsId"]', type: 'set', value: 'preset-removed' }] })
        const replacement = await projectScalableWorkingSetAtRevision(store, removed.revision, { selectedCharacterId: null })
        createProductionStateAdapter().replaceDatabase(replacement, new Set(), false)
        expect(getDatabase().mainPrompt).toBe('Prompt A')
        expect(getDatabase().botPresetsId).toBe(0)
        expect(getDatabase().botPresets[0].mainPrompt).toBe('Prompt A')
    })

    it('clears the override when its preset is gone', () => {
        const initial = presetDatabase()
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        setEffectivePresetOverride('preset-b')
        const replacement = structuredClone(initial)
        replacement.botPresets.pop()
        createProductionStateAdapter().replaceDatabase(replacement, new Set(), false)
        expect(getEffectivePresetId()).toBe('preset-a')
    })
})

function installNativeReceive(store: PersistentDataStore, invoke: (command: string, args?: Record<string, unknown>) => Promise<unknown>) {
    receiveInvoke.mockImplementation(invoke)
    onTestFinished(() => { receiveInvoke.mockReset() })
    const sqlite = new SqlitePersistentDataStore()
    Object.assign(store, { nativeReceive: sqlite.nativeReceive })
    keepRootChangeLog(store)
    store.readNativeReceiveEvidence = async lease => nativeReceiveEvidence(lease.revision)
    store.lwwBindingState = async () => ({ targetAuthority: '1' })
    return sqlite
}

/** Receives one stored page whose single native step runs `apply`. */
function receiveStoredPage(store: PersistentDataStore, runtime: ReturnType<typeof createPersistentDataRuntime>,
    page: Parameters<PersistentDataRuntime['applyStoredLwwReceive']>[0], apply: () => Promise<LwwApplyResult>) {
    installNativeReceive(store, nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply }))
    return runtime.applyStoredLwwReceive(page)
}

/** Installs a native receive whose app core stops answering once `apply` is stored. The result lets it answer again. */
function installSilentAfterAdvance(store: PersistentDataStore, apply: () => Promise<LwwApplyResult>) {
    let silent = false
    const ipc = nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply })
    installNativeReceive(store, async (command, args) => {
        const reply = silent ? undefined : await ipc(command, args)
        silent ||= command === 'pds_native_receive_advance'
        if (silent) throw new Error('No answer from the app core')
        return reply
    })
    return () => { receiveInvoke.mockImplementation(ipc) }
}

async function receiveNativeCommit(store: PersistentDataStore, runtime: ReturnType<typeof createPersistentDataRuntime>,
    commit: Omit<WorkingSetCommit, 'expectedRevision'>, affectedKeys: string[]) {
    installNativeReceive(store, nativeReceiveIpc({
        revision: async () => (await store.readRoot()).revision,
        apply: async () => {
            const committed = await store.commit({ expectedRevision: runtime.revision, ...commit })
            return { ...committed, affectedKeys, heldKeys: [], deferredKeys: [] }
        },
    }))
    await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), incomingKeys: affectedKeys })
}

describe('received changes around the selected character or conversation', () => {
    const nativeHistoryProofs = JSON.parse(readFileSync('tests/fixtures/nativeConversationHistory.json', 'utf8')) as Array<{ name: string; mapping: ConversationHistoryMapping }>
    const installNativeHistoryProof = (store: PersistentDataStore, name: string) => {
        const packet = nativeHistoryProofs.find(value => value.name === name)!.mapping
        // The native store contract validates these proof packets; this is the IPC boundary for runtime tests.
        store.rebaseConversationHistory = async request => {
            expect(request.baseline.revision).toBeLessThanOrEqual(request.current.revision)
            expect([request.characterId, request.conversationId]).toEqual(['char-b', 'b-chat-1'])
            return structuredClone(packet)
        }
    }
    const chat = (id: string) => ({ id, name: id, note: '', localLore: [], message: [{ role: 'char', data: `${id} message`, chatId: `${id}-message` }] })
    const character = (chaId: string, chats: string[]) => ({ type: 'character', chaId, name: chaId, chatPage: 0, chatFolders: [], chats: chats.map(chat) })

    async function receiveRuntime(windowed: boolean, selected: number, chatPage = 0, conversations = ['b-chat-1', 'b-chat-2'],
        beforeStartup?: (store: PersistentDataStore) => void | Promise<void>, content: object = {}) {
        workingSetResidency.setEvictionAllowed(windowed)
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        initial.characters = [character('char-a', ['a-chat']), character('char-b', conversations)] as unknown as Database['characters']
        initial.characters[1].chatPage = chatPage
        for (const value of initial.characters[1].chats) Object.assign(value, structuredClone(content))
        const name = `received-selection-removal-${crypto.randomUUID()}`
        const indexedDB = new IDBFactory()
        const openStore = async () => {
            const reopened = new IndexedDbPersistentDataStore(name, indexedDB, IDBKeyRange)
            await reopened.open()
            return reopened
        }
        const store = await openStore() as PersistentDataStore
        const { revision } = await store.replaceFromDatabase(initial)
        const selectedId = initial.characters[selected].chaId
        await beforeStartup?.(store)
        setDatabaseLite(projectCompleteScalableWorkingSet(initial, selectedId, revision, new Set([selectedId])))
        selectedCharID.set(selected)
        const saveFailures: unknown[] = []
        const backgroundErrors: unknown[] = []
        const state = createProductionStateAdapter()
        let conflict: PersistentReceiveConflict | null = null
        const runtime = createPersistentDataRuntime({
            store, state, prepareDatabase: async (value) => value,
            onBackgroundError: error => { backgroundErrors.push(error) },
            onReceiveConflictChanged: value => { conflict = value },
            onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) },
            nativeGenerationRetry: { attempts: 4, delayMs: 0 },
        })
        await runtime.initializeActiveWorkingSet(getDatabase())
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        await runtime.flushPendingDataLocally('received-selection-removal-settle')
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        // Mirror derivation runs in the same turn as the projection, before any view can render it.
        const atProjection: { selected: number; character: string | undefined; conversation: string | undefined }[] = []
        const deriveMirrors = state.afterRemoteApply!
        state.afterRemoteApply = () => {
            const current = getDatabase().characters[get(selectedCharID)]
            atProjection.push({ selected: get(selectedCharID), character: current?.chaId, conversation: current?.chats[current.chatPage ?? 0]?.id })
            deriveMirrors()
        }
        const receive = async (units: (string | PersistentUnitMutation)[], messages: ConversationMutation[] = [], meanwhile?: () => void) => {
            const mutations = units.map((unit): PersistentUnitMutation => typeof unit === 'string' ? { key: unit, type: 'delete' } : unit)
            store.lwwStageReceive = async () => undefined
            store.lwwFinishReceive = async () => undefined
            store.lwwApplyReceive = async () => {
                meanwhile?.()
                const result = mutations.length + messages.length === 0
                    ? { revision: runtime.revision }
                    : await store.commit({ expectedRevision: runtime.revision, unitMutations: mutations, conversations: messages })
                const messageKeys = messages.map((value) => JSON.stringify(['messages', value.characterId, 'conversationId' in value ? value.conversationId : '']))
                return { ...result, affectedKeys: [...mutations.map((value) => value.key), ...messageKeys], heldKeys: [], deferredKeys: [] }
            }
            await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), changes: [], progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
        }
        return { store, runtime, receive, saveFailures, backgroundErrors, atProjection, state, openStore, conflict: () => conflict }
    }

    /**
     * As in the app core, an open receive refuses every commit but its own, which go through the returned function.
     * So does a kept receive whose records cannot be read.
     */
    function refuseCommitsBesideReceive(store: PersistentDataStore, ipc: ReturnType<typeof nativeReceiveIpc>) {
        keepRootChangeLog(store)
        const write = store.commit.bind(store)
        store.commit = async commit => {
            const kept = await ipc('pds_native_receive_recover') as { state: { phase: string }; damaged?: boolean }[]
            if (kept.some(({ damaged }) => damaged)) throw { code: 'validation', message: 'native-receive-library-manifest-missing' }
            if (kept.some(({ state }) => ['admitting', 'producing', 'finalizing'].includes(state.phase))) throw { code: 'commit-busy' }
            return write(commit)
        }
        return write
    }
    const leaveReceiveOpen = async (ipc: ReturnType<typeof nativeReceiveIpc>, source: NativeReceiveSource) => {
        await ipc('pds_native_receive_begin', { request: { source, candidate: await ipc('pds_native_receive_prepare', { request: source }) } })
    }
    const storedPage: NativeReceiveSource = { mode: 'stored', header: { bindingAuthority: '1', requestId: 'interrupted-page' } }

    it.each(['receive', 'write'] as const)('keeps a saved streaming flag off the open conversation after a %s', async route => {
        const saved = route === 'receive'
        const { store, runtime, receive, saveFailures } = await receiveRuntime(true, 0, 0, undefined, undefined, { isStreaming: saved })
        expect(await runtime.activateCharacter('char-b')).toBe(true)
        const unit = (field: string, value: unknown): PersistentUnitMutation => ({ key: JSON.stringify(['conversation', 'char-b', 'b-chat-1', field]), type: 'set', value })
        if (saved) await receive([unit('note', 'New note')])
        else await runtime.commitPersistentUnitIntent('plugin-setChatToIndex', [unit('note', 'New note'), unit('isStreaming', true)])
        expect((await store.readConversationMetadata('char-b', 'b-chat-1'))!.value.conversation.isStreaming).toBe(true)
        const { note, isStreaming } = getDatabase().characters[1].chats[0]
        expect({ note, isStreaming }).toEqual({ note: 'New note', isStreaming: false })
        expect(await runtime.activateConversation('b-chat-2')).toBe(true)
        expect(await runtime.activateConversation('b-chat-1')).toBe(true)
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        expect(isCatalogCharacterStub(getDatabase().characters[1])).toBe(true)
        await runtime.flushPendingDataLocally('left-flagged-conversation')
        expect(saveFailures).toEqual([])
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.message.map(message => message.data)).toEqual(['b-chat-1 message'])
    })

    it.each([false, true])('publishes a native startup drain and saves edits made during it (windowed=%s)', async windowed => {
        const deliveries: number[] = []
        let width: boolean
        const { store, runtime, saveFailures } = await receiveRuntime(windowed, 1, 0, undefined, store => {
            installNativeReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                apply: async source => {
                    expect(source).toEqual({ mode: 'drain', bindingAuthority: '1' })
                    width = !getDatabase().classicMaxWidth
                    const committed = await store.commit({ expectedRevision: (await store.readRoot()).revision,
                        rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                    getDatabase().username = 'Typed during startup'
                    return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
                },
                delivered: request => {
                    expect(getDatabase().classicMaxWidth).toBe(width)
                    deliveries.push(request.projection.identity.revision)
                },
            }))
        })
        expect(deliveries).toHaveLength(1)
        expect(getDatabase().username).toBe('Typed during startup')
        expect((await store.readRoot()).value).toMatchObject({ username: 'Typed during startup', classicMaxWidth: width! })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
    })

    it.each(['quarantined', 'empty'])('allows local saves after startup ends a drain that is %s before admission', async drain => {
        let asked = false
        const { runtime, store } = await receiveRuntime(false, 1, 0, undefined, store => {
            installNativeReceive(store, async (command, args) => {
                if (command === 'pds_native_receive_recover') return []
                if (command === 'pds_native_receive_prepare') {
                    // Only against what the page has loaded can the core tell that nothing changed since.
                    expect(args!.nativeBaseline).toEqual(nativeReceiveEvidence((await store.readRoot()).revision))
                    asked = true
                    if (drain === 'empty') return null
                    throw { code: 'validation', message: 'native-receive-drain-quarantined' }
                }
                throw new Error('Unexpected native command ' + command)
            })
        })
        expect(asked).toBe(true)
        getDatabase().username = 'Saved after the drain'
        await runtime.flushPendingDataLocally('after-drain')
        expect((await store.readRoot()).value.username).toBe('Saved after the drain')
    })

    it.each(['commit-busy', 'library-operation-busy'])('keeps local saves available after a rejected native admission (%s)', async code => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const stored = code === 'library-operation-busy'
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => { throw new Error('Unexpected receive after rejected admission') },
        })
        installNativeReceive(store, async (command, args) => {
            if (command === 'pds_native_receive_begin') throw JSON.stringify(stored ? { code, status: 409, retryable: true } : { code })
            return ipc(command, args)
        })
        store.lwwStageReceive = async () => undefined
        const header = { bindingAuthority: '1', requestId: 'rejected-admission' }
        const receive = stored
            ? runtime.applyStoredLwwReceive({ ...header, incomingKeys: [] })
            : runtime.applyLwwReceive({ ...header, changes: [], progress: { kind: 'external', cursor: '1', writerId: 'writer' }, admittedTimeUpperMs: '100' })
        await expect(receive).rejects.toMatchObject({ code })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        getDatabase().username = 'Typed after rejected admission'
        await runtime.flushPendingDataLocally('after-rejected-admission')
        expect((await store.readRoot()).value.username).toBe('Typed after rejected admission')
    })

    it.each(['drain', 'stored'] as const)('completes a %s receive that finds the store busy at every step', async mode => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const before = runtime.revision
        const width = !getDatabase().classicMaxWidth
        const refused = new Map<string, number>()
        const refuse = (command: string) => {
            const times = refused.get(command) ?? 0
            if (times === 2) return
            refused.set(command, times + 1)
            throw mode === 'stored' ? { code: 'library-operation-busy', status: 409, retryable: true } : { code: 'commit-busy' }
        }
        const steps = ['pds_native_receive_advance', 'pds_native_receive_read_page', 'pds_native_receive_acknowledge_delivery', 'pds_native_receive_retire',
            ...(mode === 'stored' ? ['pds_lww_finish_receive'] : ['pds_native_receive_begin', 'pds_native_receive_cleanup'])]
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const committed = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        installNativeReceive(store, async (command, args) => {
            if (steps.includes(command)) refuse(command)
            return ipc(command, args)
        })
        store.readNativeReceiveEvidence = async lease => {
            if (lease.revision !== before) refuse('projection')
            else if (mode === 'drain') refuse('start')
            return nativeReceiveEvidence(lease.revision)
        }
        if (mode === 'drain') await runtime.drainLwwDeferred()
        else await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'busy-store', incomingKeys: ['["root","classicMaxWidth"]'] })
        await vi.waitFor(async () => {
            expect(getDatabase().classicMaxWidth).toBe(width)
            expect(await ipc('pds_native_receive_recover')).toEqual(mode === 'drain' ? [] : [expect.objectContaining({ finished: true })])
        }, 5_000)
        expect(Object.fromEntries(refused)).toEqual(Object.fromEntries([...steps, 'projection', ...(mode === 'drain' ? ['start'] : [])].map(step => [step, 2])))
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        getDatabase().username = 'Typed after a busy receive'
        await runtime.flushPendingDataLocally('after-busy-receive')
        expect((await store.readRoot()).value.username).toBe('Typed after a busy receive')
    })

    it('keeps the texts of a new character that is opened between a stopped receive and the next one', async () => {
        const { runtime, store } = await receiveRuntime(true, 0)
        const texts = { desc: 'Remote description', firstMessage: 'Remote greeting', personality: 'Remote personality' }
        const read = async () => (await store.readCharacter('new'))?.value as unknown as Record<string, unknown> | undefined
        let online = false
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const expectedRevision = async () => (await store.readRoot()).revision
                // As in the app core, a new character arrives together with all its rows.
                if (!await read()) {
                    await write({ expectedRevision: await expectedRevision(), addCharacter: { ...character('new', ['new-chat']), ...texts } as never })
                }
                if (!online) throw { code: 'receive-needs-custody', status: 409, retryable: true }
                // What this device stored in the meantime is newer than the page.
                const stored = (await read())!
                const missing = Object.entries(texts).filter(([field]) => stored[field] === undefined)
                const committed = await write({ expectedRevision: await expectedRevision(), rootMutations: [{ type: 'set', key: 'theme', value: 'received' }],
                    unitMutations: missing.map(([field, value]) => ({ key: JSON.stringify(['character', 'new', field]), type: 'set', value })) })
                return { ...committed, affectedKeys: ['["exists","character","new"]', '["root","theme"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        installNativeReceive(store, ipc)
        await expect(runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: [] })).rejects.toMatchObject({ code: 'receive-needs-custody' })

        await runtime.activateCharacter('new', { normalize: candidate => characterFormatUpdate(candidate, { updateInteraction: true }) })
        const opened = getDatabase().characters.find(value => value.chaId === 'new')!
        expect(opened).toMatchObject(texts)
        opened.name = 'Typed between the receives'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('between-receives')

        online = true
        await expect(runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: [] })).resolves.toMatchObject({ outcome: 'processed' })
        await runtime.flushPendingDataLocally('after-both-receives')
        expect(await read()).toMatchObject({ ...texts, name: 'Typed between the receives' })
        expect(getDatabase().characters.find(value => value.chaId === 'new')).toMatchObject({ ...texts, name: 'Typed between the receives' })
        expect((await store.readRoot()).value.theme).toBe('received')
    })

    it('tells once that saving is delayed while the store stays busy, and completes the receive when it is free', async () => {
        const { runtime, store, backgroundErrors } = await receiveRuntime(false, 1)
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const committed = await write({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'theme', value: 'received' }] })
                return { ...committed, affectedKeys: ['["root","theme"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        const now = Date.now
        let waited = 0
        const refused = { pds_native_receive_advance: 0, pds_native_receive_retire: 0 }
        installNativeReceive(store, async (command, args) => {
            if (command in refused && refused[command as keyof typeof refused]++ < 2) {
                waited += 40_000
                throw { code: 'commit-busy' }
            }
            return ipc(command, args)
        })
        const clock = vi.spyOn(Date, 'now').mockImplementation(() => now() + waited)
        try {
            getDatabase().username = 'Typed before the busy receive'
            await expect(runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: ['["root","theme"]'] })).resolves.toMatchObject({ outcome: 'processed' })
        } finally { clock.mockRestore() }
        expect(backgroundErrors).toEqual([{ code: 'saving-delayed' }])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        await runtime.flushPendingDataLocally('after-delayed-receive')
        expect((await store.readRoot()).value).toMatchObject({ username: 'Typed before the busy receive', theme: 'received' })
    })

    it.each(['drain', 'stored'] as const)('finishes the %s receive that an earlier process left open before it saves an edit', async mode => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const width = !getDatabase().classicMaxWidth
        let busy = 2
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            stageStored: async () => { if (busy-- > 0) throw { code: 'library-operation-busy', status: 409, retryable: true } },
            apply: async () => {
                const committed = await write({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        await leaveReceiveOpen(ipc, mode === 'stored' ? storedPage : { mode, bindingAuthority: '1' })
        installNativeReceive(store, ipc)
        getDatabase().username = 'Typed before the first drain'
        runtime.markPersistentDataDirty(1)
        await runtime.drainLwwDeferred()
        await vi.waitFor(async () => expect(await ipc('pds_native_receive_recover')).toEqual(mode === 'drain' ? []
            : [expect.objectContaining({ finished: true, state: expect.objectContaining({ outcome: 'processed' }) })]), 5_000)
        expect(getDatabase()).toMatchObject({ username: 'Typed before the first drain', classicMaxWidth: width })
        await runtime.flushPendingDataLocally('after-leftover-receive')
        expect((await store.readRoot()).value).toMatchObject({ username: 'Typed before the first drain', classicMaxWidth: width })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it.each([
        { code: 'receive-needs-custody', status: 409, retryable: true, busy: true },
        { code: 'validation', message: 'synthetic-damaged-body', busy: false },
    ])('starts with working saves when an interrupted receive cannot go on ($code), and takes its page again', async ({ busy, ...failure }) => {
        let failing = true
        let refusal: { code: string } | undefined = busy ? { code: 'commit-busy' } : undefined
        const asked: boolean[] = []
        let ipc!: ReturnType<typeof nativeReceiveIpc>
        const { runtime, store, backgroundErrors } = await receiveRuntime(false, 1, 0, undefined, async store => {
            ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                stageStored: async (_header, offline) => {
                    asked.push(!offline)
                    if (failing) throw failure
                },
                apply: async source => {
                    if (source.mode === 'drain') {
                        const waiting = await write({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'additionalPrompt', value: 'waiting row' }] })
                        return { ...waiting, affectedKeys: ['["root","additionalPrompt"]'], heldKeys: [], deferredKeys: [] }
                    }
                    const committed = await write({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'theme', value: 'received' }] })
                    return { ...committed, affectedKeys: ['["root","theme"]'], heldKeys: [], deferredKeys: [] }
                },
            })
            const write = refuseCommitsBesideReceive(store, ipc)
            await leaveReceiveOpen(ipc, storedPage)
            installNativeReceive(store, async (command, args) => {
                if (refusal && command === 'pds_native_receive_prepare' && (args!.request as NativeReceiveSource).mode === 'drain') {
                    const error = refusal
                    refusal = undefined
                    throw error
                }
                return ipc(command, args)
            })
        })
        await vi.waitFor(async () => {
            expect(getDatabase().additionalPrompt, 'a row that an earlier page left waiting').toBe('waiting row')
            expect(await ipc('pds_native_receive_recover')).toEqual([])
        })
        expect(await runtime.receiveInterrupted()).toBe(false)
        expect(backgroundErrors).toEqual([])
        expect(asked, 'the start does not wait for the server').toEqual([false])
        getDatabase().username = 'Typed after the start'
        await runtime.flushPendingDataLocally('after-interrupted-receive')
        expect((await store.readRoot()).value.username).toBe('Typed after the start')

        const broken = refusal = { code: 'store-error' }
        await leaveReceiveOpen(ipc, storedPage)
        await expect(runtime.drainLwwDeferred(), 'the drain after an ended page tells its own failure').rejects.toEqual(broken)
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        expect(await runtime.receiveInterrupted()).toBe(false)
        expect(backgroundErrors).toEqual([])
        const receive = () => runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: ['["root","theme"]'] })
        await expect(receive()).rejects.toMatchObject(failure)
        failing = false
        await expect(receive()).resolves.toMatchObject({ outcome: 'processed' })
        expect(asked).toEqual([false, false, true, true])
        expect(getDatabase()).toMatchObject({ username: 'Typed after the start', theme: 'received' })
    })

    it.each(['records', 'seal'] as const)('gives up an interrupted receive with a damaged history (%s), reports it once and takes the page again', async damage => {
        let damaged: 'records' | 'seal' | null = damage
        let ipc!: ReturnType<typeof nativeReceiveIpc>
        const { runtime, store, backgroundErrors } = await receiveRuntime(false, 1, 0, undefined, async store => {
            ipc = nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision,
                damaged: () => damaged,
                apply: async source => {
                    if (damaged) throw { code: 'validation', message: 'native-receive-record-integrity' }
                    if (source.mode === 'drain') return { revision: (await store.readRoot()).revision, affectedKeys: [], heldKeys: [], deferredKeys: [] }
                    const committed = await write({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'theme', value: 'received' }] })
                    return { ...committed, affectedKeys: ['["root","theme"]'], heldKeys: [], deferredKeys: [] }
                },
            })
            const write = refuseCommitsBesideReceive(store, ipc)
            await leaveReceiveOpen(ipc, storedPage)
            installNativeReceive(store, ipc)
        })
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        expect(await runtime.receiveInterrupted()).toBe(false)
        expect(backgroundErrors).toHaveLength(1)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        getDatabase().username = 'Typed after the damage'
        await runtime.flushPendingDataLocally('after-damaged-receive')
        expect((await store.readRoot()).value.username).toBe('Typed after the damage')
        damaged = null
        await expect(runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: ['["root","theme"]'] })).resolves.toMatchObject({ outcome: 'processed' })
        expect(getDatabase()).toMatchObject({ username: 'Typed after the damage', theme: 'received' })
        expect(backgroundErrors).toHaveLength(1)
    })

    it.each(['drain', 'receive'] as const)('gives up a damaged history that a %s finds while an edit waits, and stores the edit', async found => {
        const { runtime, store, backgroundErrors } = await receiveRuntime(false, 1)
        let damaged = false
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            damaged: () => damaged ? 'records' : null,
            apply: async () => ({ revision: (await store.readRoot()).revision, affectedKeys: [], heldKeys: [], deferredKeys: [] }),
        })
        refuseCommitsBesideReceive(store, ipc)
        await leaveReceiveOpen(ipc, storedPage)
        installNativeReceive(store, ipc)
        damaged = true
        getDatabase().username = 'Typed beside the damage'
        runtime.markPersistentDataDirty(1)
        if (found === 'drain') {
            await runtime.drainLwwDeferred()
            expect(backgroundErrors).toEqual([{ code: 'native-receive-damaged' }])
        } else {
            await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'next-page', incomingKeys: [] }))
                .rejects.toEqual({ code: 'native-receive-damaged' })
        }
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        expect(await runtime.receiveInterrupted()).toBe(false)
        await runtime.flushPendingDataLocally('beside-damaged-receive')
        expect((await store.readRoot()).value.username).toBe('Typed beside the damage')
        expect(getDatabase().username).toBe('Typed beside the damage')
    })

    it('shows and finishes a receive whose list of changes is damaged', async () => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            damaged: () => 'pages',
            apply: async () => {
                const committed = await store.commit({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'theme', value: 'received' }] })
                return { ...committed, affectedKeys: ['["root","theme"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        installNativeReceive(store, ipc)
        await expect(runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: ['["root","theme"]'] })).resolves.toMatchObject({ outcome: 'processed' })
        expect(getDatabase().theme).toBe('received')
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it('reports a row that a startup drain cannot apply and keeps saving', async () => {
        const failure = { code: 'validation', message: 'synthetic-damaged-row' }
        let ipc!: ReturnType<typeof nativeReceiveIpc>
        const { runtime, store, backgroundErrors } = await receiveRuntime(false, 1, 0, undefined, store => {
            ipc = nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply: async () => { throw failure } })
            refuseCommitsBesideReceive(store, ipc)
            installNativeReceive(store, ipc)
        })
        expect(backgroundErrors).toEqual([expect.objectContaining(failure)])
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        getDatabase().username = 'Typed after the refused row'
        await runtime.flushPendingDataLocally('after-refused-row')
        expect((await store.readRoot()).value.username).toBe('Typed after the refused row')
    })

    it('recovers lost native admission and advance replies without duplicating the receive', async () => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const before = runtime.revision
        const width = !getDatabase().classicMaxWidth
        const lost = new Set(['pds_native_receive_begin', 'pds_native_receive_advance'])
        let savedAtApply: string | undefined
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            stageStored: async () => {
                getDatabase().username = 'Typed while fetching attachments'
                runtime.markPersistentDataDirty(1)
            },
            apply: async () => {
                savedAtApply = (await store.readRoot()).value.username
                const committed = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        installNativeReceive(store, async (command, args) => {
            const reply = await ipc(command, args)
            if (lost.delete(command)) throw new Error('Lost native reply')
            return reply
        })
        const result = await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'lost-replies', incomingKeys: ['["root","classicMaxWidth"]'] })
        expect(savedAtApply).toBe('Typed while fetching attachments')
        expect(result).toEqual({ revision: before + 2, outcome: 'processed', capability: expect.objectContaining({ mode: 'stored', sequence: '1' }) })
        expect(getDatabase().classicMaxWidth).toBe(width)
        expect(await ipc('pds_native_receive_recover')).toMatchObject([{ finished: true, state: { phase: 'delivered' } }])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it.each([
        { code: 'receive-needs-custody', status: 409, retryable: true },
        { code: 'validation', message: 'synthetic-damaged-row' },
        { code: 'validation', message: 'synthetic-damaged-history', damaged: 'seal' as const },
        { code: 'cancelled' },
    ])('ends a receive that stops with $code, saves edits at once and takes the page again', async ({ damaged, ...failure }) => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const width = !getDatabase().classicMaxWidth
        const sync = new AbortController()
        let failing = true
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            damaged: () => failing && damaged || null,
            apply: async () => {
                const committed = await write({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                if (failing) {
                    getDatabase().username = 'Typed during the receive'
                    runtime.markPersistentDataDirty(1)
                    if (failure.code === 'cancelled') sync.abort()
                    throw failure
                }
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        installNativeReceive(store, ipc)
        const receive = (signal?: AbortSignal) => runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: ['["root","classicMaxWidth"]'] }, signal)
        await expect(receive(sync.signal)).rejects.toMatchObject(failure.code === 'cancelled' ? { name: 'AbortError' } : failure)
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        // The step before the failure stays stored and shown.
        expect(getDatabase()).toMatchObject({ username: 'Typed during the receive', classicMaxWidth: width })
        await runtime.flushPendingDataLocally('after-ended-receive')
        expect((await store.readRoot()).value).toMatchObject({ username: 'Typed during the receive', classicMaxWidth: width })
        failing = false
        await expect(receive()).resolves.toMatchObject({ outcome: 'processed' })
        expect(getDatabase().username).toBe('Typed during the receive')
    })

    // What the app core is doing when a receive is stopped. The second advance seals the page.
    const openSteps = ['pds_native_receive_prepare', 'pds_native_receive_begin', 'first advance']
    const sealedSteps = ['last advance', 'pds_native_receive_read_page', 'projection', 'pds_native_receive_acknowledge_delivery',
        'pds_lww_finish_receive', 'pds_native_receive_retire', 'pds_native_receive_cleanup']
    const receiveStops = (...modes: NativeReceiveSource['mode'][]) => modes.flatMap(mode => [...openSteps, ...sealedSteps]
        .filter(step => step !== (mode === 'stored' ? 'pds_native_receive_cleanup' : mode === 'drain' ? 'pds_lww_finish_receive' : undefined))
        .flatMap(step => [[mode, step, true], [mode, step, false]] as const))
    /** Receives one page in two steps, and stops it once the app core has done the given one. */
    async function stoppableReceive(mode: NativeReceiveSource['mode'], windowed: boolean) {
        const fixture = await receiveRuntime(windowed, 1)
        const { runtime, store } = fixture
        const width = !getDatabase().classicMaxWidth
        const before = runtime.revision
        let stop: { step: string; run(): void } | undefined
        const passed = (step: string) => {
            if (stop?.step !== step) return
            const { run } = stop
            stop = undefined
            run()
        }
        let advances = 0
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            firstFence: [],
            apply: async () => {
                const committed = await write({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        installNativeReceive(store, async (command, args) => {
            const reply = await ipc(command, args)
            passed(command !== 'pds_native_receive_advance' ? command : ++advances === 1 ? 'first advance' : 'last advance')
            return reply
        })
        store.readNativeReceiveEvidence = async lease => {
            if (lease.revision !== before) passed('projection')
            return nativeReceiveEvidence(lease.revision)
        }
        store.lwwStageReceive = async () => undefined
        const header = { bindingAuthority: '1', requestId: 'stopped-page' }
        const receive = (signal?: AbortSignal): Promise<unknown> => mode === 'drain' ? runtime.drainLwwDeferred()
            : mode === 'stored' ? runtime.applyStoredLwwReceive({ ...header, incomingKeys: ['["root","classicMaxWidth"]'] }, signal)
            : runtime.applyLwwReceive({ ...header, changes: [], progress: { kind: 'external', cursor: '1', writerId: 'writer' }, admittedTimeUpperMs: '100' }, signal)
        return { ...fixture, width, receive, kept: () => ipc('pds_native_receive_recover'), stopAfter: (step: string, run: () => void) => { stop = { step, run } } }
    }
    const finishedPage = (mode: NativeReceiveSource['mode']) => mode === 'stored'
        ? [expect.objectContaining({ finished: true, state: expect.objectContaining({ phase: 'delivered', outcome: 'processed' }) })] : []

    it.each(receiveStops('stored', 'staged'))('keeps editing open when sync stops during a %s receive (%s, windowed=%s)', async (mode, step, windowed) => {
        const { runtime, store, width, receive, kept, stopAfter, saveFailures } = await stoppableReceive(mode, windowed)
        const sync = new AbortController()
        stopAfter(step, () => {
            getDatabase().username = 'Typed when sync stopped'
            runtime.markPersistentDataDirty(1)
            sync.abort()
        })
        if (openSteps.includes(step)) {
            await expect(receive(sync.signal)).rejects.toMatchObject({ name: 'AbortError' })
            expect(await kept()).toEqual([])
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            await receive()
        } else await expect(receive(sync.signal)).resolves.toMatchObject({ outcome: 'processed' })
        expect(sync.signal.aborted).toBe(true)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(await kept()).toEqual(finishedPage(mode))
        await runtime.flushPendingDataLocally('after-stopped-receive')
        expect(saveFailures).toEqual([])
        const both = { username: 'Typed when sync stopped', classicMaxWidth: width }
        expect(getDatabase()).toMatchObject(both)
        expect((await store.readRoot()).value).toMatchObject(both)
    })

    it.each(receiveStops('stored', 'drain'))('keeps editing open when a replacement is asked for during a %s receive (%s, windowed=%s)', async (mode, step, windowed) => {
        const { runtime, store, width, receive, kept, stopAfter, saveFailures, backgroundErrors } = await stoppableReceive(mode, windowed)
        const token = await runtime.capturePersistentMutationToken('replacement')
        let fence: ReturnType<typeof runtime.acquireDestructiveReplacementFence> | undefined
        stopAfter(step, () => {
            fence = runtime.acquireDestructiveReplacementFence(token)
            fence.catch(() => {})
        })
        if (openSteps.includes(step)) {
            await expect(receive()).rejects.toBeInstanceOf(PersistentMutationFencedError)
            expect(await kept()).toEqual([]);
            (await fence!).release()
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            await receive()
        } else {
            await receive()
            await expect(fence!, 'the replacement was prepared for the library before the page').rejects.toBeInstanceOf(RevisionConflictError)
        }
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(await kept()).toEqual(finishedPage(mode))
        getDatabase().username = 'Typed after the replacement'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-asked-replacement')
        expect(saveFailures).toEqual([])
        expect(backgroundErrors).toEqual([])
        const both = { username: 'Typed after the replacement', classicMaxWidth: width }
        expect(getDatabase()).toMatchObject(both)
        expect((await store.readRoot()).value).toMatchObject(both)
    })

    /** Asks for a replacement once the next change is stored, or while that change is read to be shown. */
    async function replacementBesideCommit({ store, runtime }: { store: PersistentDataStore; runtime: PersistentDataRuntime }, when: 'stored' | 'being shown') {
        const token = await runtime.capturePersistentMutationToken('replacement')
        let stored = false
        let fence: Promise<unknown> | undefined
        const ask = () => {
            if (fence) return
            fence = runtime.acquireDestructiveReplacementFence(token)
            fence.catch(() => {})
        }
        const commit = store.commit.bind(store)
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'commit').mockImplementation(async input => {
            const committed = await commit(input)
            stored = true
            if (when === 'stored') ask()
            return committed
        })
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            if (stored) ask()
            return lease
        })
        return { refused: () => expect(fence, 'the replacement was prepared for the library before the change').rejects.toBeInstanceOf(RevisionConflictError) }
    }

    it.each((['stored', 'being shown'] as const).flatMap(when => [true, false].map(windowed => [when, windowed] as const)))(
        'keeps editing open when a replacement is asked for while a local write is %s (windowed=%s)', async (when, windowed) => {
        const fixture = await receiveRuntime(windowed, 1)
        const { store, runtime, saveFailures } = fixture
        const width = !getDatabase().classicMaxWidth
        const replacement = await replacementBesideCommit(fixture, when)
        await runtime.commitPersistentUnitIntent('plugin-write', [{ key: '["root","classicMaxWidth"]', type: 'set', value: width }])
        await replacement.refused()
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        getDatabase().username = 'Typed after the replacement'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-asked-replacement')
        expect(saveFailures).toEqual([])
        const both = { username: 'Typed after the replacement', classicMaxWidth: width }
        expect(getDatabase()).toMatchObject(both)
        expect((await store.readRoot()).value).toMatchObject(both)
    })

    it.each((['asked for during the drain', 'held', 'held and storing a change'] as const).flatMap(replacement => [true, false].map(windowed => [replacement, windowed] as const)))(
        'shows the rows of a refused drain once the replacement is done (%s, windowed=%s)', async (replacement, windowed) => {
        const { runtime, store, width, receive, stopAfter, backgroundErrors } = await stoppableReceive('drain', windowed)
        const token = await runtime.capturePersistentMutationToken('replacement')
        let fence: ReturnType<typeof runtime.acquireDestructiveReplacementFence> | undefined
        const ask = () => { fence = runtime.acquireDestructiveReplacementFence(token) }
        if (replacement === 'asked for during the drain') stopAfter('first advance', ask)
        else {
            ask()
            await fence
        }
        await expect(receive()).rejects.toBeInstanceOf(PersistentMutationFencedError)
        const held = await fence!
        expect(getDatabase().classicMaxWidth).toBe(!width)
        if (replacement === 'held and storing a change') {
            const { revision } = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'theme', value: 'replaced' }] })
            await held.refreshCommittedWorkingSet(revision, { forceScalableProjection: false })
        }
        held.release()
        await vi.waitFor(() => expect(getDatabase().classicMaxWidth).toBe(width))
        await runtime.flushPendingDataLocally('after-refused-drain')
        expect((await store.readRoot()).value).toMatchObject({ classicMaxWidth: width, ...replacement === 'held and storing a change' && { theme: 'replaced' } })
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(backgroundErrors).toEqual([])
    })

    // REVIEW throwaway scenarios of the re-check
    const reviewSleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms))
    const reviewName = (error: unknown) => (error as Error)?.name ?? String(error)
    /** Asks for a replacement in the turn that removed the open chat, with a token that is still right, so it gets its turn. */
    async function reviewReplacementAtRemoval(windowed: boolean) {
        const fixture = await receiveRuntime(windowed, 1)
        const { store, runtime, atProjection } = fixture
        const { mutationGeneration } = await runtime.capturePersistentMutationToken('replacement')
        let revision = 0
        const commit = store.commit.bind(store)
        store.commit = async input => { const committed = await commit(input); revision = committed.revision; return committed }
        const asked: { fence?: ReturnType<typeof runtime.acquireDestructiveReplacementFence> } = {}
        atProjection.push = (...values) => {
            if (!asked.fence) {
                asked.fence = runtime.acquireDestructiveReplacementFence({ revision, mutationGeneration })
                asked.fence.catch(() => {})
            }
            return Array.prototype.push.apply(atProjection, values)
        }
        await fixture.receive(['["exists","conversation","char-b","b-chat-1"]'])
        return { ...fixture, held: await asked.fence!.then(value => value, reviewName) }
    }
    const reviewOpened = (runtime: PersistentDataRuntime) => {
        const database = getDatabase()
        const owner = database.characters[get(selectedCharID)]
        const open = owner?.chats[owner.chatPage ?? 0]
        return { target: runtime.captureSelectedConversationTarget()?.conversationId ?? null, mode: runtime.getSelectedConversationMode(), owner: owner?.chaId, page: open?.id,
            rows: runtime.getSelectedConversationMode() === 'windowed' ? runtime.getActiveConversationViewportSource()?.snapshot().totalMessages : open?.message?.map(value => value.data) }
    }

    it.each((['gives up', 'stores a change', 'ends with a reload due', 'is left behind by the person'] as const).flatMap(end => [true, false].map(windowed => [end, windowed] as const)))(
        'REVIEW the next chat after a replacement that %s (windowed=%s)', async (end, windowed) => {
        const { store, runtime, saveFailures, held } = await reviewReplacementAtRemoval(windowed)
        if (typeof held === 'string') { console.log('REVIEW_NEXT', JSON.stringify({ end, windowed, held })); throw new Error('The replacement had no turn') }
        const whileHeld = reviewOpened(runtime)
        let elsewhere: unknown
        if (end === 'stores a change') {
            const { revision } = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'theme', value: 'replaced' }] })
            await held.refreshCommittedWorkingSet(revision, { forceScalableProjection: false })
        }
        if (end === 'ends with a reload due') runtime.markCommittedWorkingSetRefreshRequired(runtime.revision, new Error('Synthetic projection failure'))
        held.release()
        if (end === 'is left behind by the person') elsewhere = await runtime.activateCharacter('char-a').catch(reviewName)
        if (end === 'ends with a reload due') {
            await reviewSleep(20)
            elsewhere = [reviewOpened(runtime).target, (await runtime.retryCommittedWorkingSetRefresh())?.projection]
        }
        await reviewSleep(60)
        const generation = runtime.getNavigationGeneration()
        await reviewSleep(60)
        const after = reviewOpened(runtime)
        getDatabase().username = 'Typed afterwards'
        runtime.markPersistentDataDirty(1)
        const saved = await runtime.flushPendingDataLocally('review').then(() => 'yes', reviewName)
        console.log('REVIEW_NEXT', JSON.stringify({ end, windowed, whileHeld, elsewhere, after, quiet: generation === runtime.getNavigationGeneration(), saved,
            stored: (await store.readRoot()).value.username, paused: runtime.pendingWorkingSetRefreshRevision, saveFailures: saveFailures.map(String) }))
        expect(after.target).toBe(end === 'is left behind by the person' ? 'a-chat' : 'b-chat-2')
        expect(saved).toBe('yes')
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('REVIEW the next chat behind one replacement after another (windowed=%s)', async windowed => {
        const fixture = await receiveRuntime(windowed, 1)
        const { runtime, saveFailures } = fixture
        const token = await runtime.capturePersistentMutationToken('first')
        const outcomes: string[] = []
        let chain: Promise<void> | undefined
        const acquire = fixture.store.acquireRevision.bind(fixture.store)
        fixture.store.acquireRevision = async revision => {
            chain ??= (async () => {
                for (let round = 0, current = token; round < 4; round++) {
                    try {
                        const held = await runtime.acquireDestructiveReplacementFence(current)
                        await reviewSleep(10)
                        held.release()
                        outcomes.push('held')
                    } catch (error) { outcomes.push(reviewName(error)) }
                    current = await runtime.capturePersistentMutationToken('again').catch(() => current)
                }
            })()
            return acquire(revision)
        }
        await fixture.receive(['["exists","conversation","char-b","b-chat-1"]'])
        await chain
        await reviewSleep(100)
        const after = reviewOpened(runtime)
        console.log('REVIEW_CHAIN', JSON.stringify({ windowed, outcomes, after, paused: runtime.pendingWorkingSetRefreshRevision, saveFailures: saveFailures.map(String) }))
        expect(after.target).toBe('b-chat-2')
        expect(saveFailures).toEqual([])
    })

    const reviewWrites = {
        preset: (runtime: PersistentDataRuntime) => runtime.mutatePersistentPresets('add-preset', state => { state.presets = [...state.presets, { id: 'added', name: 'Added' } as Database['botPresets'][number]] }),
        module: (runtime: PersistentDataRuntime) => runtime.appendPersistentRootModule('add-module', { module: { id: 'new-module', name: 'New module', description: '' }, assetAliases: [], ownerHead: { present: false, manifestHash: null, entryCount: 0 } } as Parameters<PersistentDataRuntime['appendPersistentRootModule']>[1]),
        'open character': (runtime: PersistentDataRuntime) => runtime.mutatePersistentCharacterDetail('char-b', 'edit', ({ character }) => { character.name = 'Renamed' }),
        'other character': (runtime: PersistentDataRuntime) => runtime.mutatePersistentCharacterDetail('char-a', 'edit', ({ character }) => { character.name = 'Renamed' }),
    }
    const reviewShown = () => ({ preset: getDatabase().botPresets.some(value => value.id === 'added'), module: getDatabase().modules.some(value => value.id === 'new-module'),
        'open character': getDatabase().characters[1].name === 'Renamed', 'other character': getDatabase().characters[0].name === 'Renamed' })
    it.each(Object.keys(reviewWrites).flatMap(kind => (['stored', 'being shown'] as const).flatMap(when => [true, false].map(windowed => [kind as keyof typeof reviewWrites, when, windowed] as const))))(
        'REVIEW a write without sync: %s, a replacement asked for while it is %s (windowed=%s)', async (kind, when, windowed) => {
        const fixture = await receiveRuntime(windowed, 1)
        const { store, runtime, saveFailures } = fixture
        const replacement = await replacementBesideCommit(fixture, when)
        const outcome = await Promise.resolve(reviewWrites[kind](runtime)).then(() => 'done', reviewName)
        const refused = await Promise.resolve(replacement.refused()).then(() => 'conflict', () => 'other')
        const paused = runtime.pendingWorkingSetRefreshRevision
        const shown = reviewShown()[kind]
        getDatabase().username = 'Typed afterwards'
        let saved: unknown
        try { runtime.markPersistentDataDirty(1); saved = await runtime.flushPendingDataLocally('review').then(() => 'yes', reviewName) } catch (error) { saved = reviewName(error) }
        const revision = runtime.revision
        await runtime.flushPendingDataLocally('review-twice').catch(() => {})
        console.log('REVIEW_WRITE', JSON.stringify({ kind, when, windowed, outcome, refused, paused, shown, saved, again: runtime.revision - revision, stored: (await store.readRoot()).value.username, saveFailures: saveFailures.map(String) }))
        expect({ outcome, paused, shown, saved, again: runtime.revision - revision }).toEqual({ outcome: 'done', paused: null, shown: true, saved: 'yes', again: 0 })
    })

    it.each((['held', 'reload due', 'authority changed'] as const).flatMap(state => (['a local write', 'a page'] as const).flatMap(work => [true, false].map(windowed => [state, work, windowed] as const))))(
        'REVIEW what still has to be refused: %s beside %s (windowed=%s)', async (state, work, windowed) => {
        const fixture = await receiveRuntime(windowed, 1)
        const { store, runtime } = fixture
        const width = !getDatabase().classicMaxWidth
        const change: PersistentUnitMutation = { key: '["root","classicMaxWidth"]', type: 'set', value: width }
        const write = () => work === 'a page' ? fixture.receive([change]) : runtime.commitPersistentUnitIntent('plugin-write', [change])
        let release = () => {}
        const before = (await store.readRoot()).revision
        if (state === 'held') {
            const held = await runtime.acquireDestructiveReplacementFence(await runtime.capturePersistentMutationToken('replacement'))
            release = () => held.release()
        } else {
            const acquire = store.acquireRevision.bind(store)
            let done = false
            store.acquireRevision = async revision => {
                const lease = await acquire(revision)
                if (!done && revision > before) { done = true; runtime.markCommittedWorkingSetRefreshRequired(revision + (state === 'authority changed' ? 1 : 0), new Error('Synthetic')) }
                return lease
            }
        }
        const outcome = await Promise.resolve().then(write).then(() => 'done', reviewName)
        const shown = getDatabase().classicMaxWidth === width
        const stored = (await store.readRoot()).revision - before
        release()
        console.log('REVIEW_REFUSE', JSON.stringify({ state, work, windowed, outcome, shown, stored, paused: runtime.pendingWorkingSetRefreshRevision }))
        expect(shown).toBe(false)
    })

    it.each((['nothing', 'a change'] as const).flatMap(stores => [true, false].map(windowed => [stores, windowed] as const)))(
        'REVIEW a replacement that is first asked for while the next chat opens, and stores %s (windowed=%s)', async (stores, windowed) => {
        const { store, runtime, receive, saveFailures } = await receiveRuntime(windowed, 1)
        await receive(['["exists","conversation","char-b","b-chat-1"]'])
        const fence = await runtime.capturePersistentMutationToken('replacement').then(token => runtime.acquireDestructiveReplacementFence(token)).then(held => held, reviewName)
        if (typeof fence !== 'string') {
            await reviewSleep(20)
            if (stores === 'a change') {
                const { revision } = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'theme', value: 'replaced' }] })
                await fence.refreshCommittedWorkingSet(revision, { forceScalableProjection: false })
            }
            fence.release()
        }
        await reviewSleep(80)
        const after = reviewOpened(runtime)
        const byHand = after.target ? null : await runtime.activateConversation('b-chat-2').catch(reviewName)
        console.log('REVIEW_OPENING', JSON.stringify({ stores, windowed, fence: typeof fence === 'string' ? fence : 'held', after, byHand, saveFailures: saveFailures.map(String) }))
        expect(after.target).toBe('b-chat-2')
    })

    it.each((['a typed note', 'a plugin write', 'a renamed character'] as const).flatMap(edit => [true, false].map(windowed => [edit, windowed] as const)))(
        'REVIEW a branch without sync beside %s (windowed=%s)', async (edit, windowed) => {
        const rows = ['zero', 'one', 'two'].map(data => ({ role: 'char', data, chatId: `row-${data}` }))
        const { store, runtime, saveFailures } = await receiveRuntime(windowed, 1, 0, undefined, undefined, { message: rows })
        const context = {
            captureCurrent: () => {
                const character = getDatabase().characters[get(selectedCharID)]
                return { character, conversation: character.chats[character.chatPage ?? 0] }
            },
            getCurrentSession: () => runtime.getActiveConversationSession(),
        }
        const editor = await runtime.acquireCompleteConversation('branch', runtime.captureSelectedConversationTarget()!)
        const target = captureChatMessageTarget({ ...context, absoluteIndex: 1 })!
        let asked = 0
        let ids = 0
        const outcome = await createCapturedConversationBranch({ target, context, runtime: {
            store, capturePersistentMutationToken: runtime.capturePersistentMutationToken.bind(runtime),
            acquireDestructiveReplacementFence: async token => {
                if (!asked++) {
                    if (edit === 'a typed note') { getDatabase().characters[1].chats[0].note = 'Typed meanwhile'; runtime.markPersistentDataDirty(1) }
                    if (edit === 'a renamed character') { getDatabase().characters[1].name = 'Typed meanwhile'; runtime.markPersistentDataDirty(1) }
                    if (edit === 'a plugin write') await runtime.commitPersistentUnitIntent('plugin-write', [{ key: '["root","classicMaxWidth"]', type: 'set', value: !getDatabase().classicMaxWidth }])
                }
                return runtime.acquireDestructiveReplacementFence(token)
            },
        }, createFolderOnBranch: true, createId: () => `new-${ids++}`, createBranchName: name => name, navigateToBranch: async () => true }).then(String, reviewName)
        editor.release()
        await runtime.flushPendingDataLocally('review').catch(() => {})
        const owner = (await store.materializeDatabase()).characters[1]
        console.log('REVIEW_LOCAL', JSON.stringify({ edit, windowed, asked, outcome, name: owner.name, chats: owner.chats.map(value => [value.id.startsWith('new-') ? 'branch' : value.id, value.note, value.message.length]),
            paused: runtime.pendingWorkingSetRefreshRevision, saveFailures: saveFailures.map(String) }))
        expect(owner.chats).toHaveLength(outcome === 'true' ? 3 : 2)
        expect(rows).toHaveLength(3)
    })

    it.each(([0, 1, 3, 4, 9] as const).flatMap(pages => (['another chat', 'an earlier row', 'a later row'] as const).flatMap(changed => [true, false].map(windowed => [pages, changed, windowed] as const))))(
        'REVIEW a branch beside %s pages that change %s (windowed=%s)', async (pages, changed, windowed) => {
        const rows = ['zero', 'one', 'two'].map(data => ({ role: 'char', data, chatId: `row-${data}` }))
        const { store, runtime, receive } = await receiveRuntime(windowed, 1, 0, undefined, undefined, { message: rows })
        const context = {
            captureCurrent: () => {
                const character = getDatabase().characters[get(selectedCharID)]
                return { character, conversation: character.chats[character.chatPage ?? 0] }
            },
            getCurrentSession: () => runtime.getActiveConversationSession(),
        }
        const editor = await runtime.acquireCompleteConversation('branch', runtime.captureSelectedConversationTarget()!)
        const target = captureChatMessageTarget({ ...context, absoluteIndex: 1 })!
        let page = 0
        let ids = 0
        const branches = vi.fn()
        const commit = store.commit.bind(store)
        store.commit = async input => { if (input.conversations?.some(value => 'conversationId' in value && value.conversationId.startsWith('new-'))) branches(); return commit(input) }
        const outcome = await createCapturedConversationBranch({ target, context, runtime: {
            store, capturePersistentMutationToken: runtime.capturePersistentMutationToken.bind(runtime),
            acquireDestructiveReplacementFence: async token => {
                if (page < pages) {
                    page++
                    const [conversationId, index] = changed === 'another chat' ? ['b-chat-2', 0] : ['b-chat-1', changed === 'an earlier row' ? 0 : 2]
                    await receive([], [{ type: 'replace-range', characterId: 'char-b', conversationId, start: index, deleteCount: 1, messages: [{ ...rows[index], data: `page ${page}` }] }] as ConversationMutation[])
                }
                return runtime.acquireDestructiveReplacementFence(token)
            },
        }, createFolderOnBranch: true, createId: () => `new-${ids++}`, createBranchName: name => name, navigateToBranch: async () => true }).then(String, reviewName)
        editor.release()
        const owner = (await store.materializeDatabase()).characters[1]
        const chats = owner.chats.map(value => [value.id.startsWith('new-') ? 'branch' : value.id, value.message.map(row => row.data.slice(0, 12))])
        console.log('REVIEW_BRANCHES', JSON.stringify({ pages, changed, windowed, page, outcome, branches: branches.mock.calls.length, folders: owner.chatFolders?.length ?? 0, chats, paused: runtime.pendingWorkingSetRefreshRevision }))
        const made = chats.filter(([id]) => id === 'branch')
        expect(made).toHaveLength(outcome === 'true' ? 1 : 0)
        expect(owner.chatFolders?.length ?? 0).toBe(outcome === 'true' ? 1 : 0)
        if (made.length) expect((made[0][1] as string[]).slice(0, 2)).toEqual([changed === 'an earlier row' && page ? `page ${page}` : 'zero', 'one'])
    }, 20_000)

    it.each([true, false])('REVIEW drains that one replacement after another refuses (windowed=%s)', async windowed => {
        const { runtime, store, width, receive, backgroundErrors } = await stoppableReceive('drain', windowed)
        const recover = vi.spyOn(store.nativeReceive!, 'recover')
        const { mutationGeneration } = await runtime.capturePersistentMutationToken('replacement')
        const ask = () => runtime.acquireDestructiveReplacementFence({ revision: runtime.revision, mutationGeneration })
        const refused: string[] = []
        const perRound: number[] = []
        let fence = ask()
        for (let round = 0; round < 8; round++) {
            const held = await fence
            for (let call = 0; call < 3; call++) refused.push(await receive().then(() => 'done', reviewName))
            const calls = recover.mock.calls.length
            held.release()
            if (round < 7) fence = ask()
            await reviewSleep(15)
            perRound.push(recover.mock.calls.length - calls)
        }
        await vi.waitFor(() => expect(getDatabase().classicMaxWidth).toBe(width))
        const settled = recover.mock.calls.length
        await reviewSleep(300)
        console.log('REVIEW_DRAINS', JSON.stringify({ windowed, refused: [...new Set(refused)], perRound, afterwards: recover.mock.calls.length - settled, paused: runtime.pendingWorkingSetRefreshRevision, backgroundErrors: backgroundErrors.map(String) }))
        expect(recover.mock.calls.length).toBe(settled)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(backgroundErrors).toEqual([])
    })

    it.each([
        ['sync stops', 'left open by an earlier process'], ['a replacement is asked for', 'left open by an earlier process'],
        ['sync stops', 'refused by a busy library'], ['a replacement is asked for', 'refused by a busy library'],
    ])('ends an open page when %s (%s)', async (reason, page) => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const token = await runtime.capturePersistentMutationToken('replacement')
        const sync = new AbortController()
        let fence: Promise<unknown> | undefined
        let stopped = false
        const stop = () => {
            if (stopped) return
            stopped = true
            if (reason === 'sync stops') sync.abort()
            else (fence = runtime.acquireDestructiveReplacementFence(token).then(held => held.release())).catch(() => {})
        }
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => { throw new Error('Unexpected step of a stopped receive') },
        })
        refuseCommitsBesideReceive(store, ipc)
        const leftOpen = page === 'left open by an earlier process'
        if (leftOpen) await leaveReceiveOpen(ipc, storedPage)
        let refused = 0
        installNativeReceive(store, async (command, args) => {
            // As beside a file job that itself waits for the replacement.
            if (!leftOpen && command === 'pds_native_receive_advance') {
                if (++refused === 3) stop()
                throw { code: 'library-operation-busy', status: 409, retryable: true }
            }
            return ipc(command, args)
        })
        store.readNativeReceiveEvidence = async lease => {
            if (leftOpen) stop()
            return nativeReceiveEvidence(lease.revision)
        }
        await expect(runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: [] }, sync.signal))
            .rejects.toMatchObject({ name: reason === 'sync stops' ? 'AbortError' : 'PersistentMutationFencedError' })
        await fence
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        getDatabase().username = 'Typed after the open page'
        await runtime.flushPendingDataLocally('after-open-page')
        expect((await store.readRoot()).value.username).toBe('Typed after the open page')
    })

    it.each([true, false])('opens the next chat when a page removes the open one while a replacement waits (windowed=%s)', async windowed => {
        const { runtime, store, backgroundErrors } = await receiveRuntime(windowed, 1)
        const token = await runtime.capturePersistentMutationToken('replacement')
        const key = '["exists","conversation","char-b","b-chat-1"]'
        let fence: Promise<unknown> | undefined
        installNativeReceive(store, nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const committed = await store.commit({ expectedRevision: runtime.revision, unitMutations: [{ key, type: 'delete' }] })
                return { ...committed, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
            },
            delivered: () => {
                // The replacement saves this first, so it is still waiting when the receive is done.
                getDatabase().username = 'Typed before the replacement'
                runtime.markPersistentDataDirty(1)
                fence = runtime.acquireDestructiveReplacementFence(token)
                fence.catch(() => {})
            },
        }))
        await runtime.applyStoredLwwReceive({ ...storedPage.header, incomingKeys: [key] })
        await expect(fence).rejects.toBeInstanceOf(RevisionConflictError)
        expect((await store.readRoot()).value.username).toBe('Typed before the replacement')
        await vi.waitFor(() => expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-2' }))
        expect(backgroundErrors).toEqual([])
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it('leaves a receive that another window began in between open, and finishes it on the retry', async () => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async source => {
                expect(source).toEqual(storedPage)
                const committed = await write({ expectedRevision: (await store.readRoot()).revision, rootMutations: [{ type: 'set', key: 'theme', value: 'received' }] })
                return { ...committed, affectedKeys: ['["root","theme"]'], heldKeys: [], deferredKeys: [] }
            },
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        let begun = false
        installNativeReceive(store, async (command, args) => {
            if (command !== 'pds_native_receive_begin' || begun) return ipc(command, args)
            begun = true
            await leaveReceiveOpen(ipc, storedPage)
            const [{ state }] = await ipc('pds_native_receive_recover') as { state: unknown }[]
            return { status: 'recovery', state }
        })
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'own-page', incomingKeys: [] })).rejects.toMatchObject({ code: 'commit-busy' })
        expect(await ipc('pds_native_receive_recover')).toMatchObject([{ source: storedPage, state: { phase: 'producing' } }])
        await runtime.retryCommittedWorkingSetRefresh()
        expect(await ipc('pds_native_receive_recover')).toMatchObject([{ source: storedPage, finished: true, state: { outcome: 'processed' } }])
        expect(getDatabase().theme).toBe('received')
    })

    it('preserves edits when a disconnect retires a receive that is still open', async () => {
        const { runtime, store } = await receiveRuntime(false, 1)
        const previous = (await store.readRoot()).value.username
        let disconnected = false
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            outcome: source => disconnected && source.mode === 'stored' ? 'superseded' : 'processed',
            apply: async () => ({ revision: (await store.readRoot()).revision, affectedKeys: [], heldKeys: [], deferredKeys: [] }),
        })
        refuseCommitsBesideReceive(store, ipc)
        await leaveReceiveOpen(ipc, storedPage)
        installNativeReceive(store, ipc)
        store.readNativeReceiveEvidence = async lease => {
            const evidence = nativeReceiveEvidence(lease.revision, disconnected ? '2' : '1')
            if (disconnected) evidence.identity.selectionEpoch = '2'
            return evidence
        }
        expect(await runtime.receiveInterrupted()).toBe(true)
        getDatabase().username = 'Typed while disconnected'
        runtime.markPersistentDataDirty(1)
        await runtime.withPausedSyncBindingWrites!('unbind', async () => {
            expect((await store.readRoot()).value.username).toBe(previous)
            disconnected = true
        })
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        expect(await runtime.receiveInterrupted()).toBe(false)
        expect(getDatabase().username).toBe('Typed while disconnected')
        await runtime.flushPendingDataLocally('after-disconnect')
        expect((await store.readRoot()).value.username).toBe('Typed while disconnected')
    })

    it('resumes staged delivery after publication without losing edits or retaining old leases', async () => {
        const { runtime, store } = await receiveRuntime(true, 1)
        const width = !getDatabase().classicMaxWidth
        const before = runtime.revision
        const held = new Set<object>()
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            held.add(lease)
            const release = lease.release.bind(lease)
            lease.release = async () => { await release(); held.delete(lease) }
            return lease
        })
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const committed = await store.commit({ expectedRevision: before, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }] })
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
            delivered: () => { throw new Error('Lost staged delivery response') },
        })
        installNativeReceive(store, ipc)
        store.lwwStageReceive = async () => undefined
        await expect(runtime.applyLwwReceive({ bindingAuthority: '1', requestId: 'lost-staged-delivery', changes: [],
            progress: { kind: 'external', cursor: '1', writerId: 'writer' }, admittedTimeUpperMs: '100' })).rejects.toThrow('Lost staged delivery response')
        expect(held.size).toBe(1)
        expect(getDatabase().classicMaxWidth).toBe(width)
        getDatabase().username = 'Typed after delivery'
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        expect(held.size).toBe(0)
        expect(await ipc('pds_native_receive_recover')).toEqual([])
        await runtime.flushPendingDataLocally('after-lost-staged-delivery')
        expect((await store.readRoot()).value).toMatchObject({ username: 'Typed after delivery', classicMaxWidth: width })
    })

    it('keeps the current library untouched when native receive evidence changes before publication', async () => {
        const { runtime, store, conflict } = await receiveRuntime(false, 1)
        const width = getDatabase().classicMaxWidth
        const before = runtime.revision
        let delivered = false
        installNativeReceive(store, nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const committed = await store.commit({ expectedRevision: before, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: !width }] })
                getDatabase().username = 'Pending local edit'
                return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
            },
            delivered: () => { delivered = true },
        }))
        store.readNativeReceiveEvidence = async lease => {
            const evidence = nativeReceiveEvidence(lease.revision)
            if (lease.revision !== before) evidence.identity.libraryEpoch = '2'
            return evidence
        }
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'replaced', incomingKeys: ['["root","classicMaxWidth"]'] })).rejects.toThrow()
        expect(getDatabase()).toMatchObject({ username: 'Pending local edit', classicMaxWidth: width })
        expect(conflict()).toBeNull()
        expect(delivered).toBe(false)
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
    })

    it('fences plugin writes between native steps and releases one reload before projection', async () => {
        const { runtime, store } = await receiveRuntime(true, 1)
        const { requestPluginReloadAfterSync } = await vi.importActual<typeof import('../plugins/plugins.svelte')>('../plugins/plugins.svelte')
        const owner = 'synthetic-owner'
        const unit = JSON.stringify(['plugin', owner, 'counter'])
        const observation = new PluginStorageObservation(owner)
        const reload = vi.fn()
        setPluginStorageReloadHandler(reload)
        onTestFinished(() => { observation.dispose(); setPluginStorageReloadHandler(requestPluginReloadAfterSync) })
        const mutation = { type: 'set' as const, owner, key: 'counter', value: 2 }
        observation.observe('counter')
        let pending = observation.prepareWrite([mutation])
        const snapshot = () => {
            let stale = false
            try { pending.validate() } catch (error) { stale = error instanceof StalePluginStorageError }
            return { stale, reloads: reload.mock.calls.length }
        }
        let betweenSteps: ReturnType<typeof snapshot> | undefined
        let beforeProjection: ReturnType<typeof snapshot> | undefined
        const before = runtime.revision
        installNativeReceive(store, nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            firstFence: [unit],
            apply: async () => {
                betweenSteps ??= snapshot()
                observation.observe('counter')
                pending = observation.prepareWrite([mutation])
                const committed = await store.commit({ expectedRevision: before, pluginStorage: [mutation] })
                return { ...committed, affectedKeys: [unit], pluginStorageChangedKeys: [unit], heldKeys: [], deferredKeys: [] }
            },
        }))
        store.readNativeReceiveEvidence = async lease => {
            if (lease.revision !== before) beforeProjection ??= snapshot()
            return nativeReceiveEvidence(lease.revision)
        }
        await runtime.drainLwwDeferred()
        expect(betweenSteps).toEqual({ stale: true, reloads: 0 })
        expect(beforeProjection).toEqual({ stale: true, reloads: 1 })
        expect(reload).toHaveBeenCalledOnce()
        expect(runtime.revision).toBe(before + 1)
    })

    it.each([true, false])('projects a received archive without reading archived detail, and opens the character when it returns (windowed=%s)', async (windowed) => {
        const { store, runtime, saveFailures } = await receiveRuntime(windowed, 1)
        let archived = false
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            const summary = lease.readCharacterSummary.bind(lease)
            const detail = lease.readCharacter.bind(lease)
            lease.readCharacterSummary = async id => {
                const value = await summary(id)
                return value && archived && id === 'char-b' ? { ...value, archived: { archivedAt: 1, conversationCount: 2, messageCount: 2 } } : value
            }
            lease.readCharacter = async id => {
                if (archived && id === 'char-b') throw new ArchivedCharacterError(id)
                return detail(id)
            }
            return lease
        })
        await receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'archive-selected', incomingKeys: ['["archive","char-b"]'] }, async () => {
            const committed = await store.commit({ expectedRevision: runtime.revision, unitMutations: [{ type: 'set', key: '["character","char-b","creatorNotes"]', value: 'Native archive revision' }] })
            archived = true
            return { ...committed, affectedKeys: ['["archive","char-b"]'], heldKeys: [], deferredKeys: [] }
        })
        expect(getCatalogCharacterMetadata(getDatabase().characters[1])?.residency).toBe('archived')
        expect(get(selectedCharID)).toBe(1)
        expect(runtime.captureSelectedConversationTarget()).toBeNull()
        expect(runtime.getSelectedConversationMode()).toBeNull()
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        getDatabase().username = 'Local root after archive'
        await runtime.flushPendingDataLocally('after-received-archive')
        expect((await store.readRoot()).value.username).toBe('Local root after archive')

        // The send of a reply has not been released yet, so nothing can be opened.
        doingChat.set(true)
        try {
            await receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'return-selected', incomingKeys: ['["archive","char-b"]'] }, async () => {
                const committed = await store.commit({ expectedRevision: runtime.revision, unitMutations: [{ type: 'set', key: '["character","char-b","creatorNotes"]', value: 'Returned' }] })
                archived = false
                return { ...committed, affectedKeys: ['["archive","char-b"]'], heldKeys: [], deferredKeys: [] }
            })
            await new Promise(resolve => setTimeout(resolve, 30))
            expect(runtime.captureSelectedConversationTarget()).toBeNull()
            if (windowed) {
                // A save during the read makes it read again, and then the end of the next reply comes in between.
                const read = store.readCharacter.bind(store)
                vi.spyOn(store, 'readCharacter').mockImplementationOnce(async id => {
                    await runtime.commitPersistentUnitIntent('save-during-read', [{ key: '["root","classicMaxWidth"]', type: 'set', value: !getDatabase().classicMaxWidth }])
                    return read(id)
                }).mockImplementationOnce(async id => {
                    const value = await read(id)
                    doingChat.set(true)
                    return value
                })
                doingChat.set(false)
                await vi.waitFor(() => expect(get(doingChat)).toBe(true))
                await new Promise(resolve => setTimeout(resolve, 30))
                expect(runtime.captureSelectedConversationTarget()).toBeNull()
            }
        } finally {
            doingChat.set(false)
        }
        await vi.waitFor(() => expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-1' }))
        expect(saveFailures).toEqual([])
    })

    it.each([
        [true, 'selected'], [false, 'selected'], [false, 'sibling'], [false, 'journal'], [false, 'undone row'],
    ] as const)('retains live edits when a received archive conflicts until the choice or the refresh gives them up (locally added=%s, edit=%s)', async (introduced, edit) => {
        const { store, runtime, conflict } = await receiveRuntime(edit === 'journal', 1)
        const controller = edit === 'journal' ? await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0,
            { role: 'char', data: 'b-chat-1 message', chatId: 'b-chat-1-message' }) : null
        const index = edit === 'sibling' ? 1 : 0
        const acquire = store.acquireRevision.bind(store)
        const targetId = introduced ? 'local-archive-owner' : 'char-b'
        const incomingOwner = introduced ? { ...safeStructuredClone(getDatabase().characters[1]), chaId: targetId } : undefined
        let archived = false
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            const summary = lease.readCharacterSummary.bind(lease), query = lease.queryCharacters.bind(lease)
            const mark = <T extends { id: string }>(value: T) => archived && value.id === targetId ? { ...value, archived: { archivedAt: 1, conversationCount: 2, messageCount: 2 } } : value
            lease.readCharacterSummary = async id => {
                const value = await summary(id)
                return value && mark(value)
            }
            lease.queryCharacters = async input => {
                const page = await query(input)
                return { ...page, items: page.items.map(mark) }
            }
            return lease
        })
        let result: { revision: number; affectedKeys: string[]; heldKeys: string[]; deferredKeys: string[] } | undefined
        const apply = async () => {
            if (!result) {
                const committed = await store.commit(incomingOwner ? { expectedRevision: runtime.revision, addCharacter: incomingOwner } :
                    { expectedRevision: runtime.revision, unitMutations: [{ type: 'set', key: '["character","char-b","creatorNotes"]', value: 'Native archive revision' }] })
                archived = true
                result = { ...committed, affectedKeys: [JSON.stringify(['archive', targetId])], heldKeys: [], deferredKeys: [] }
                if (incomingOwner) getDatabase().characters.push(structuredClone(incomingOwner))
                if (edit === 'journal') {
                    expect(controller!.applyRange(0, 1, [{ role: 'char', data: 'Pending archive edit', chatId: 'b-chat-1-message' }], 'edit')).toBe(true)
                    controller!.release()
                } else if (edit === 'undone row') {
                    const session = runtime.getActiveConversationSession()!
                    session.append({ role: 'user', data: 'Temporary local row' })
                    session.replaceRange(session.positionAt(1), 1, [])
                } else {
                    getDatabase().characters.find(owner => owner.chaId === targetId)!.chats[index].note = 'Local note during archive'
                    runtime.markPersistentDataDirty(1)
                }
            }
            return result
        }
        let delivered = false
        installNativeReceive(store, nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision, apply, delivered: () => { delivered = true },
        }))
        const receive = () => runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'archive-dirty', incomingKeys: [JSON.stringify(['archive', targetId])] })
        const offersChoice = !introduced && edit !== 'sibling'
        await expect(receive()).rejects.toThrow(edit === 'journal' || edit === 'undone row' ? /journal-owner-changed|Received archive conflicts/ : 'Received archive conflicts with unsaved character edits')
        if (offersChoice) await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
        expect(delivered).toBe(false)
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        if (edit === 'selected' || edit === 'sibling') expect(getDatabase().characters.find(owner => owner.chaId === targetId)!.chats[index].note).toBe('Local note during archive')
        if (!offersChoice) {
            expect(conflict()?.canDiscard ?? false).toBe(false)
            // A reload would drop a reply that the page still writes.
            const endReply = registerGeneratingConversation({ characterId: 'char-a', conversationId: 'a-chat' })
            try { await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' }) }
            finally { endReply() }
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
            expect(getCatalogCharacterMetadata(getDatabase().characters.find(owner => owner.chaId === targetId)!)?.residency).toBe('archived')
            getDatabase().username = 'Edit after the refresh'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-archive-refresh')
            expect((await store.readRoot()).value.username).toBe('Edit after the refresh')
            await receive()
            expect(delivered).toBe(true)
            return
        }
        expect(conflict()).toMatchObject({ kind: 'archived-owner', canDiscard: true })
        await expect(runtime.resolveStoredReceiveConflict({ id: conflict()!.id, action: 'discard-covered-edits' })).resolves.toEqual({ kind: 'resolved' })
        expect(getCatalogCharacterMetadata(getDatabase().characters[1])?.residency).toBe('archived')
        expect(delivered).toBe(true)
        expect(conflict()).toBeNull()
    })

    it('takes a received appearance preset field beside an unsaved edit and leaves a preset that another device deleted', async () => {
        const { store, runtime } = await receiveRuntime(false, 0)
        const set = (key: string[], value: unknown): PersistentUnitMutation => ({ key: JSON.stringify(key), type: 'set', value })
        const received = ['a', 'b'].map(id => createAppearancePreset(id, { id, customCSS: `.${id}{}` })).flatMap(({ id, ...fields }) => [
            set(['exists', 'appearance-preset', id], true),
            ...Object.entries(fields).map(([field, value]) => set(['appearance-preset', id, field], value)),
        ])
        received.push(set(['order', 'appearancePresets'], ['a', 'b']), set(['root', 'appearancePresetId'], 'b'))
        await receiveNativeCommit(store, runtime, { unitMutations: received }, received.map(unit => unit.key))
        expect(getDatabase()).toMatchObject({ appearancePresetId: 1, customCSS: '.b{}', appearancePresets: [{ id: 'a' }, { id: 'b' }] })

        const changed = [set(['appearance-preset', 'a', 'customCSS'], '.received{}'), set(['order', 'appearancePresets'], ['a']),
            { key: JSON.stringify(['exists', 'appearance-preset', 'b']), type: 'delete' } as const]
        await receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'appearance', incomingKeys: changed.map(unit => unit.key) }, async () => {
            const committed = await store.commit({ expectedRevision: runtime.revision, unitMutations: changed })
            getDatabase().appearancePresets[0].name = 'Renamed here'
            runtime.markPersistentDataDirty(1)
            return { ...committed, affectedKeys: changed.map(unit => unit.key), heldKeys: [], deferredKeys: [] }
        })
        const preset = { id: 'a', name: 'Renamed here', customCSS: '.received{}' }
        expect(getDatabase()).toMatchObject({ appearancePresetId: 0, customCSS: '.received{}', appearancePresets: [preset] })
        await runtime.flushPendingDataLocally('received-appearance')
        const root = (await store.readRoot()).value
        expect(root.appearancePresets).toMatchObject([preset])
        expect(root.appearancePresets).toHaveLength(1)
    })

    it.each([
        ['preset', 'presets', 'botPresetsId'], ['persona', 'personas', 'selectedPersona'], ['appearance-preset', 'appearancePresets', 'appearancePresetId'],
    ] as const)('stays on the %s it fell back to when a later receive reorders them', async (kind, order, selection) => {
        const { store, runtime } = await receiveRuntime(false, 0)
        const set = (key: string[], value: unknown): PersistentUnitMutation => ({ key: JSON.stringify(key), type: 'set', value })
        const remove = (id: string): PersistentUnitMutation => ({ key: JSON.stringify(['exists', kind, id]), type: 'delete' })
        const receive = (unitMutations: PersistentUnitMutation[]) => receiveNativeCommit(store, runtime, { unitMutations }, unitMutations.map(unit => unit.key))
        const existing = kind === 'appearance-preset' ? [] : [kind]
        await receive([
            ...['a', 'b', 'c'].flatMap(id => [set(['exists', kind, id], true), set([kind, id, 'name'], id)]),
            ...existing.map(remove), set(['order', order], ['a', 'b', 'c']), set(['root', selection], 'b'),
        ])
        const list = () => getDatabase()[order === 'presets' ? 'botPresets' : order] as { id?: string }[]
        const selected = () => list()[getDatabase()[selection]].id
        expect(selected()).toBe('b')
        await receive([remove('b'), set(['order', order], ['a', 'c'])])
        expect(selected()).toBe('a')
        await receive([set(['order', order], ['c', 'a']), set(['root', 'classicMaxWidth'], true)])
        expect(getDatabase().classicMaxWidth).toBe(true)
        expect(list().map(({ id }) => id)).toEqual(['c', 'a'])
        expect(selected()).toBe('a')
    })

    it('keeps the look of the last appearance preset when another device deletes it', async () => {
        const { store, runtime } = await receiveRuntime(false, 0)
        const set = (key: string[], value: unknown): PersistentUnitMutation => ({ key: JSON.stringify(key), type: 'set', value })
        const receive = (unitMutations: PersistentUnitMutation[]) => receiveNativeCommit(store, runtime, { unitMutations }, unitMutations.map(unit => unit.key))
        const { id, ...fields } = createAppearancePreset('Last', { id: 'last', customCSS: '.last{}' })
        await receive([
            set(['exists', 'appearance-preset', id], true), set(['order', 'appearancePresets'], [id]), set(['root', 'appearancePresetId'], id),
            ...Object.entries(fields).map(([field, value]) => set(['appearance-preset', id, field], value)),
        ])
        expect(getDatabase().customCSS).toBe('.last{}')
        await receive([{ key: JSON.stringify(['exists', 'appearance-preset', id]), type: 'delete' }, set(['order', 'appearancePresets'], [])])
        expect(getDatabase()).toMatchObject({ appearancePresets: [], customCSS: '.last{}' })
        await receive([set(['root', 'customCSS'], '.received{}')])
        expect(getDatabase().customCSS).toBe('.received{}')
    })

    it.each([['root', false], ['history', false], ['history', true]] as const)('rebases a pending windowed message edit across a native %s change (generation drain=%s)', async (change, drain) => {
        const { store, runtime, saveFailures } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, change === 'history' ? 'prefix-single' : 'unchanged-single')
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0,
            { role: 'char', data: 'b-chat-1 message', chatId: 'b-chat-1-message' })
        expect(controller).not.toBeNull()
        let result: { revision: number; affectedKeys: string[]; heldKeys: string[]; deferredKeys: string[] } | undefined
        const receivedWidth = !getDatabase().classicMaxWidth
        const affectedKeys = change === 'root' ? ['["root","classicMaxWidth"]'] : ['["messages","char-b","b-chat-1"]']
        const apply = async () => {
            if (!result) {
                const committed = await store.commit({ expectedRevision: runtime.revision,
                    ...(change === 'root' ? { rootMutations: [{ type: 'set' as const, key: 'classicMaxWidth', value: receivedWidth }] }
                        : { conversations: [{ type: 'replace-range' as const, characterId: 'char-b', conversationId: 'b-chat-1', start: 0, deleteCount: 0,
                            messages: [{ role: 'user' as const, data: 'Native earlier row', chatId: 'native-earlier-row' }] }] }),
                })
                expect(controller!.applyRange(0, 1,
                    [{ role: 'char', data: 'Local edited row', chatId: 'b-chat-1-message' }], 'edit')).toBe(true)
                controller!.release()
                result = { ...committed, affectedKeys, heldKeys: [], deferredKeys: [] }
            }
            return result
        }
        if (drain) {
            installNativeReceive(store, nativeReceiveIpc({ revision: async () => (await store.readRoot()).revision, apply }))
            await runtime.acknowledgeGenerationCompletion()
        } else {
            await receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'windowed-journal-rebase', incomingKeys: affectedKeys }, apply)
        }
        await runtime.flushPendingDataLocally('windowed-received-journal-rebase')
        expect((await store.readConversation('char-b', 'b-chat-1'))?.value.message).toEqual([
            ...(change === 'history' ? [{ role: 'user', data: 'Native earlier row', chatId: 'native-earlier-row' }] : []),
            { role: 'char', data: 'Local edited row', chatId: 'b-chat-1-message' },
        ])
        if (change === 'root') expect(getDatabase().classicMaxWidth).toBe(receivedWidth)
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(saveFailures).toEqual([])
    })

    it('fences a receive that overlaps an edit recorded during the windowed metadata read', async () => {
        const { store, runtime } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, 'changed-single')
        const original = { role: 'char' as const, data: 'b-chat-1 message', chatId: 'b-chat-1-message' }
        const local = { ...original, data: 'Edited during the metadata read' }
        const received = { role: 'char' as const, data: 'Received replacement', chatId: 'received-replacement' }
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, original)
        const acquire = store.acquireRevision.bind(store)
        let receivedRevision: number | undefined
        let selectedMetadataReads = 0
        let editRecorded = false
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            const read = lease.readConversationMetadata.bind(lease)
            vi.spyOn(lease, 'readConversationMetadata').mockImplementation(async (characterId, conversationId) => {
                const result = await read(characterId, conversationId)
                if (revision === receivedRevision && characterId === 'char-b' && conversationId === 'b-chat-1' &&
                    ++selectedMetadataReads === 2) {
                    editRecorded = controller!.applyRange(0, 1, [local], 'edit')
                }
                return result
            })
            return lease
        })
        const key = '["messages","char-b","b-chat-1"]'
        await expect(receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'edit-during-receive-metadata', incomingKeys: [key] }, async () => {
            const result = await store.commit({ expectedRevision: runtime.revision, conversations: [{
                type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1', start: 0, deleteCount: 1, messages: [received],
            }] })
            receivedRevision = result.revision
            return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
        })).rejects.toMatchObject({ reason: 'overlapping-history' })
        expect(editRecorded).toBe(true)
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        const source = runtime.getActiveConversationViewportSource()!
        expect(source.snapshot().rowAt(0)?.message).toEqual(local)
        expect((await store.readConversation('char-b', 'b-chat-1'))?.value.message).toEqual([received])
        controller!.release()
    })

    it('gives up the journal of a deleted selected chat and stores every other edit', async () => {
        const { runtime, store, conflict, saveFailures } = await receiveRuntime(true, 1)
        const row = { role: 'char' as const, data: 'b-chat-1 message', chatId: 'b-chat-1-message' }
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row)
        const key = '["exists","conversation","char-b","b-chat-1"]'
        installNativeReceive(store, nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const result = await store.commit({ expectedRevision: runtime.revision, unitMutations: [{ type: 'delete', key }] })
                expect(controller!.applyRange(0, 1, [{ ...row, data: 'Unsaved row' }], 'edit')).toBe(true)
                controller!.release()
                getDatabase().characters[1].chats[1].note = 'Edit of the other chat'
                getDatabase().username = 'Edit elsewhere'
                runtime.markPersistentDataDirty(1)
                return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
            },
        }))
        await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'native-deletion', incomingKeys: [key] })
        expect(conflict()).toBeNull()
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        await runtime.flushPendingDataLocally('after-native-deletion')
        const stored = await store.materializeDatabase()
        expect(stored.username).toBe('Edit elsewhere')
        expect(stored.characters[1].chats.map(chat => [chat.id, chat.note])).toEqual([['b-chat-2', 'Edit of the other chat']])
        expect(saveFailures).toEqual([])
    })

    it.each(['archive', 'character', 'conversation', 'messages'] as const)('keeps a received %s away from a reply that starts before it is shown, and shows it afterwards', async scope => {
        // The history of a chat loaded whole has no journal that would refuse the messages by itself.
        const { runtime, store } = await receiveRuntime(scope !== 'messages', 1)
        const key = JSON.stringify(scope === 'archive' ? ['archive', 'char-b'] : scope === 'messages' ? ['messages', 'char-b', 'b-chat-1']
            : ['exists', scope, 'char-b', ...(scope === 'conversation' ? ['b-chat-1'] : [])])
        const row = { role: 'char' as const, data: 'Received row', chatId: 'b-chat-1-message' }
        const open = () => runtime.getActiveConversationViewportSource()?.snapshot().rowAt(0)?.message.data
        const readRow = () => runtime.getActiveConversationViewportSource()!.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
        await readRow()
        if (scope === 'archive') {
            const baseline = runtime.revision
            const acquire = store.acquireRevision.bind(store)
            vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
                const lease = await acquire(revision)
                const summary = lease.readCharacterSummary.bind(lease)
                lease.readCharacterSummary = async id => {
                    const value = await summary(id)
                    return value && revision > baseline && id === 'char-b' ? { ...value, archived: { archivedAt: 1, conversationCount: 2, messageCount: 2 } } : value
                }
                return lease
            })
        }
        let release = () => {}
        onTestFinished(() => release())
        const receive = receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'reply-before-publication', incomingKeys: [key] }, async () => {
            const result = await store.commit({ expectedRevision: runtime.revision, ...(scope === 'messages'
                ? { conversations: [{ type: 'replace-range' as const, characterId: 'char-b', conversationId: 'b-chat-1', start: 0, deleteCount: 1, messages: [row] }] }
                : { unitMutations: [scope === 'archive' ? { type: 'set' as const, key: '["character","char-b","creatorNotes"]', value: 'Received notes' } : { type: 'delete' as const, key }] }) })
            release = registerGeneratingConversation({ characterId: 'char-b', conversationId: 'b-chat-1' })
            return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
        })
        await expect(receive).rejects.toThrow(scope === 'archive' ? 'Received archive conflicts with active generation' : 'active-generation')
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-1' })
        expect(open()).toBe('b-chat-1 message')
        expect(getCatalogCharacterMetadata(getDatabase().characters[1])?.residency).not.toBe('archived')
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()

        release()
        await runtime.retryCommittedWorkingSetRefresh()
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        const shown = getDatabase().characters.find(({ chaId }) => chaId === 'char-b')
        if (scope === 'character') expect(shown).toBeUndefined()
        else if (scope === 'conversation') expect(shown!.chats.map(({ id }) => id)).toEqual(['b-chat-2'])
        else if (scope === 'archive') expect(getCatalogCharacterMetadata(shown!)?.residency).toBe('archived')
        else {
            await readRow()
            expect(open()).toBe('Received row')
        }
    })

    it.each(['retry', 'selection', 'note', 'seal', 'scope', 'late-selection', 'ended', 'given up'] as const)('applies confirmed discard only to the current native history conflict after a %s change', async change => {
        const { runtime, store, conflict } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, 'changed-single')
        const row = { role: 'char' as const, data: 'b-chat-1 message', chatId: 'b-chat-1-message' }
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row)
        const key = '["messages","char-b","b-chat-1"]'
        let delivered = false
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            damaged: () => change === 'given up' ? 'seal' : null,
            apply: async () => {
                const result = await store.commit({ expectedRevision: runtime.revision, conversations: [{
                    type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1', start: 0, deleteCount: 1,
                    messages: [{ ...row, data: 'Received row' }],
                }] })
                expect(controller!.applyRange(0, 1, [{ ...row, data: 'Local row' }], 'edit')).toBe(true)
                controller!.release()
                getDatabase().username = 'Independent edit'
                if (change === 'ended' || change === 'given up') throw { code: 'receive-needs-custody', status: 409, retryable: true }
                return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
            },
            delivered: () => { delivered = true },
        })
        let duringDiscard = false
        installNativeReceive(store, async (command, args) => {
            const result = await ipc(command, args)
            if (duringDiscard && command === 'pds_native_receive_recover') {
                if (change === 'late-selection') {
                    selectedCharID.set(0)
                    return result
                }
                return (result as NativeReceiveRecovery[]).map(({ state, ...entry }) => ({
                    ...entry, state: change === 'scope' ? { ...state, foreign: { ...state.foreign, scope: true } } : { ...state, phase: 'delivered' },
                }))
            }
            return result
        })
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'native-overlap', incomingKeys: [key] }))
            .rejects.toThrow('overlapping-history')
        const initial = conflict()!
        expect(initial).toEqual({ id: expect.any(String), kind: 'history-conflict', canSaveSeparateCopy: false, canDiscard: true })
        const revision = runtime.pendingWorkingSetRefreshRevision
        expect(revision).not.toBeNull()
        const discard = (id: string) => runtime.resolveStoredReceiveConflict({ id, action: 'discard-covered-edits' })
        const resolved = change === 'retry' || change === 'ended' || change === 'given up'
        if (resolved) {
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
            expect(conflict()!.id).not.toBe(initial.id)
        } else if (change === 'selection') selectedCharID.set(0)
        else if (change === 'note') getDatabase().characters[1].chats[0].note = 'Later note'
        else duringDiscard = true
        await expect(discard(initial.id)).resolves.toEqual({ kind: duringDiscard ? 'committed-refresh-required' : 'conflict-changed' })
        expect(delivered).toBe(false)
        expect(runtime.pendingWorkingSetRefreshRevision).toBe(revision)
        if (change === 'selection' || change === 'late-selection') expect(get(selectedCharID)).toBe(0)
        else expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(0)?.message.data).toBe('Local row')
        if (change === 'note') expect(getDatabase().characters[1].chats[0].note).toBe('Later note')
        if (!resolved) return

        await expect(discard(conflict()!.id)).resolves.toEqual({ kind: 'resolved' })
        expect(delivered).toBe(change !== 'given up')
        expect(conflict()).toBeNull()
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        const source = runtime.getActiveConversationViewportSource()!
        await source.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
        expect(source.snapshot().rowAt(0)?.message.data).toBe('Received row')
        await runtime.flushPendingDataLocally('after-native-discard')
        expect((await store.readRoot()).value.username).toBe('Independent edit')
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.message.map(message => message.data)).toEqual(['Received row'])
    })

    it('does not offer to discard the edits of the open chat while a folder of its character is not saved', async () => {
        const { runtime, store, conflict } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, 'changed-single')
        const row = { role: 'char' as const, data: 'b-chat-1 message', chatId: 'b-chat-1-message' }
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, row)
        const key = '["messages","char-b","b-chat-1"]'
        await expect(receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'folder-beside-conflict', incomingKeys: [key] }, async () => {
            const result = await store.commit({ expectedRevision: runtime.revision, conversations: [{
                type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1', start: 0, deleteCount: 1, messages: [{ ...row, data: 'Received row' }],
            }] })
            expect(controller!.applyRange(0, 1, [{ ...row, data: 'Local row' }], 'edit')).toBe(true)
            controller!.release()
            getDatabase().characters[1].chatFolders = [{ id: 'folder', name: 'Unsaved folder', folded: false }]
            return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
        })).rejects.toThrow('overlapping-history')
        expect(conflict()).toBeNull()
        expect(getDatabase().characters[1].chatFolders).toMatchObject([{ name: 'Unsaved folder' }])
        expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(0)?.message.data).toBe('Local row')
    })

    type CopyCase = 'role' | 'disabled' | 'ended' | 'given up' | 'lost response' | 'archive' | 'complete archive' | 'later edit' | 'missing receipt' | 'delivered elsewhere' | 'wrong replay' | 'rejected'

    async function receiveCopyConflict(scenario: CopyCase) {
        const windowed = scenario !== 'complete archive'
        const archive = scenario === 'archive' || scenario === 'complete archive'
        const sourcePage = archive ? 1 : 0
        const fixture = await receiveRuntime(windowed, 1, sourcePage, archive ? ['b-chat-2', 'b-chat-1'] : undefined)
        const { store, runtime, conflict } = fixture
        const baseline = runtime.revision
        const original = (await store.readCharacter('char-b'))!.value
        const chat = (await store.readConversation('char-b', 'b-chat-1'))!.value
        const row = chat.message[0]
        const local = scenario === 'role' ? { ...row, role: 'user' as const }
            : scenario === 'disabled' ? { ...row, disabled: true }
            : { ...row, data: 'Local correction' }
        const remote = { ...row, data: 'Received correction' }
        const target = runtime.captureSelectedConversationTarget()!
        const controller = windowed ? await runtime.captureWindowedMessageMutation(target, 0, row) : null
        if (!archive) installNativeHistoryProof(store, 'changed-single')
        const acquire = store.acquireRevision.bind(store)
        store.acquireRevision = async revision => {
            const lease = await acquire(revision)
            if (archive && revision > baseline) {
                const summary = lease.readCharacterSummary.bind(lease)
                lease.readCharacterSummary = async id => {
                    const value = await summary(id)
                    return value && id === 'char-b' ? { ...value, archived: { archivedAt: 1, conversationCount: 2, messageCount: 2 } } : value
                }
            }
            if (windowed) lease.readConversation = async () => { throw new Error('Unexpected full history read during conflict copy') }
            return Object.assign(lease, { [nativePersistentRevisionLease]: String(revision) })
        }
        const key = archive ? '["archive","char-b"]' : '["messages","char-b","b-chat-1"]'
        const observed = {
            hydrated: undefined as NativeConflictCopyRequest | undefined, issued: undefined as NativeConflictCopyRequest | undefined,
            replayed: undefined as NativeConflictCopyRequest | undefined, verified: 0, committed: 0, delivered: 0,
        }
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            damaged: () => scenario === 'given up' ? 'seal' : null,
            apply: async () => {
                const result = await store.commit(archive
                    ? { expectedRevision: baseline, unitMutations: [{ type: 'set', key: '["character","char-b","creatorNotes"]', value: 'Archive revision' }] }
                    : { expectedRevision: baseline, conversations: [{ type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1',
                        start: 0, deleteCount: 1, messages: [remote] }] })
                if (windowed) {
                    expect(controller!.applyRange(0, 1, [local], 'edit')).toBe(true)
                    controller!.release()
                } else {
                    getDatabase().characters[1].chats[sourcePage].message[0].data = local.data
                    runtime.markPersistentDataDirty(1)
                }
                getDatabase().username = 'Independent edit'
                if (scenario === 'ended' || scenario === 'given up') throw { code: 'receive-needs-custody', status: 409, retryable: true }
                return { ...result, affectedKeys: [key], heldKeys: [], deferredKeys: [] }
            },
            delivered: ({ projection }) => { observed.delivered = projection.identity.revision },
        })
        const sqlite = installNativeReceive(store, async (command, args) => {
            const request = args?.request as NativeConflictCopyRequest
            if (command === 'pds_read_native_receive_evidence') return nativeReceiveEvidence(Number(args!.lease))
            if (command === 'pds_read_conflict_copy_source') {
                return { ...args, identity: nativeReceiveEvidence(Number(args!.lease)).identity, messageCount: chat.message.length }
            }
            if (command === 'pds_hydrate_conflict_copy') {
                if (observed.committed) throw new Error('Hydration unavailable after losing the copy response')
                observed.hydrated = structuredClone(request)
                return
            }
            if (command === 'pds_copy_conflicted_conversation') {
                const { targetCharacterId, targetConversationId, expectedRevision } = request
                const ids = { sourceCharacterId: 'char-b', sourceConversationId: 'b-chat-1', targetCharacterId, targetConversationId }
                if (observed.committed) {
                    observed.replayed = structuredClone(request)
                    return { ...ids, status: 'replayed', committedRevision: observed.committed,
                        requiresCurrentRecovery: true, currentIdentityMatches: scenario !== 'wrong replay' }
                }
                observed.issued = structuredClone(request)
                if (scenario === 'rejected') return { status: 'conflict', kind: 'asset-binding' }
                const copied = { ...chat, id: targetConversationId, message: request.ranges[0].messages }
                const result = await store.commit({ expectedRevision, addCharacter: { ...original, chaId: targetCharacterId, chatPage: 0, chats: [copied] } })
                observed.committed = result.revision
                if (scenario === 'lost response' || scenario === 'wrong replay') throw new Error('Copy response lost')
                return { ...ids, status: 'committed', revision: result.revision }
            }
            if (command === 'pds_verify_conflict_copy_target') {
                if (canonicalJson(request) !== canonicalJson(observed.issued)) throw new Error('Missing matching receipt')
                observed.verified = Number(args!.lease)
                if (scenario === 'missing receipt') throw new Error('Copy receipt not found')
                if (scenario === 'later edit') getDatabase().characters[1].chats[0].note = 'Edited while verifying'
                return
            }
            const result = await ipc(command, args)
            if (scenario === 'archive' && command === 'pds_native_receive_acknowledge_delivery') throw new Error('Delivery response lost')
            if (scenario === 'delivered elsewhere' && observed.committed && command === 'pds_native_receive_recover') {
                return (result as NativeReceiveRecovery[]).map(entry => ({ ...entry, state: { ...entry.state, phase: 'delivered' } }))
            }
            return result
        })
        store.readNativeReceiveEvidence = sqlite.readNativeReceiveEvidence.bind(sqlite)
        store.readConflictCopySource = sqlite.readConflictCopySource.bind(sqlite)
        store.hydrateConflictCopy = sqlite.hydrateConflictCopy.bind(sqlite)
        store.copyConflictedConversation = sqlite.copyConflictedConversation.bind(sqlite)
        store.verifyConflictCopyTarget = sqlite.verifyConflictCopyTarget.bind(sqlite)
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'native-copy', incomingKeys: [key] }))
            .rejects.toThrow(archive ? /journal-owner-changed|Received archive conflicts/ : /overlapping-history/)
        const initial = conflict()!
        expect(initial).toEqual({ id: expect.any(String), kind: archive ? 'archived-owner' : 'history-conflict', canSaveSeparateCopy: true, canDiscard: true })
        const outcome = await runtime.resolveStoredReceiveConflict({ id: initial.id, action: 'save-separate-copy' })
        expect(observed.issued).toEqual(observed.hydrated)
        expect(observed.issued).toMatchObject({
            source: { lease: String(baseline), characterId: 'char-b', conversationId: 'b-chat-1', messageCount: 1 },
            expectedRevision: baseline + 1, header: { bindingAuthority: '1', requestId: expect.any(String) },
            ranges: [{ start: 0, deleteCount: 1, messages: [local] }],
        })
        return { ...fixture, initial, observed, outcome, archive, windowed, local, received: archive ? row : remote }
    }

    it.each(['role', 'disabled', 'ended', 'given up', 'lost response', 'archive', 'complete archive'] as const)('selects and saves only the separate conversation after a native conflict (%s)', async scenario => {
        const { runtime, store, conflict, atProjection, observed, initial, outcome, archive, windowed, local, received } = await receiveCopyConflict(scenario)
        const { targetCharacterId, targetConversationId } = observed.issued!
        let head = observed.committed
        if (['role', 'disabled', 'ended', 'given up', 'complete archive'].includes(scenario)) expect(outcome).toEqual({ kind: 'resolved' })
        else {
            expect(outcome).toEqual({ kind: 'committed-refresh-required' })
            if (!archive) {
                expect(observed.delivered).toBe(0)
                expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(0)?.message).toEqual(local)
                expect(conflict()?.canDiscard ?? false).toBe(false)
                await expect(runtime.resolveStoredReceiveConflict({ id: initial.id, action: 'discard-covered-edits' })).resolves.toEqual({ kind: 'conflict-changed' })
                head = (await store.commit({ expectedRevision: head, unitMutations: [{ type: 'set', key: '["character","char-a","name"]', value: 'Newer name' }] })).revision
            } else {
                expect(observed.delivered).toBe(head)
                expect(runtime.captureSelectedConversationTarget()?.characterId).toBe(targetCharacterId)
            }
            await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
            if (archive) expect(observed.replayed).toBeUndefined()
            else {
                expect(observed.replayed).toEqual(observed.issued)
                expect(getDatabase().characters.find(value => value.chaId === 'char-a')?.name).toBe('Newer name')
            }
        }
        expect(observed.verified).toBe(head)
        expect(observed.delivered).toBe(scenario === 'given up' ? 0 : head)
        expect(runtime.revision).toBe(head)
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(conflict()).toBeNull()
        expect(atProjection.at(-1)).toMatchObject({ character: targetCharacterId, conversation: targetConversationId })
        const selected = getDatabase().characters[get(selectedCharID)]
        expect(selected.chaId).toBe(targetCharacterId)
        expect(selected.chats.map(value => value.id)).toEqual([targetConversationId])
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: targetCharacterId, conversationId: targetConversationId, storeRevision: head })
        const viewport = runtime.getActiveConversationViewportSource()!
        await viewport.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
        expect(viewport.snapshot().rowAt(0)?.message).toEqual(local)
        const original = getDatabase().characters.find(value => value.chaId === 'char-b')
        expect(original).toBeDefined()
        if (archive) expect(getCatalogCharacterMetadata(original!)?.residency).toBe('archived')
        if (windowed) {
            const edit = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, local)
            expect(edit!.applyRange(0, 1, [{ ...local, data: 'Continued' }], 'edit')).toBe(true)
            edit!.release()
        } else {
            const session = runtime.getActiveConversationSession()!
            expect(session.matchesConversation(targetCharacterId, selected.chats[0])).toBe(true)
            session.append({ role: 'user', data: 'Continued' })
        }
        await runtime.flushPendingDataLocally('continue-conflict-copy')
        expect((await store.readRoot()).value.username).toBe('Independent edit')
        const saved = (await store.readConversation(targetCharacterId, targetConversationId))!.value
        expect(saved.message.map(message => message.data)).toEqual(windowed ? ['Continued'] : [local.data, 'Continued'])
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.message).toEqual([received])
    })

    it.each(['later edit', 'missing receipt', 'delivered elsewhere', 'wrong replay'] as const)('protects the original edit when copy publication is blocked (%s)', async scenario => {
        const { runtime, conflict, observed, outcome, local } = await receiveCopyConflict(scenario)
        expect(outcome).toEqual({ kind: 'committed-refresh-required' })
        expect(observed.committed).toBeGreaterThan(0)
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
        if (scenario === 'wrong replay') expect(observed.replayed).toEqual(observed.issued)
        if (scenario === 'missing receipt') expect(observed.verified).toBe(observed.committed)
        if (scenario === 'later edit') expect(getDatabase().characters[1].chats[0].note).toBe('Edited while verifying')
        expect(observed.delivered).toBe(0)
        expect(conflict()?.canDiscard ?? false).toBe(false)
        expect(runtime.captureSelectedConversationTarget()?.characterId).toBe('char-b')
        expect(runtime.getActiveConversationViewportSource()!.snapshot().rowAt(0)?.message).toEqual(local)
    })

    it('withdraws copy after an asset binding rejection and allows retry and freshly confirmed discard', async () => {
        const { runtime, conflict, initial, observed, outcome, received } = await receiveCopyConflict('rejected')
        expect(outcome).toEqual({ kind: 'conflict-changed' })
        const current = conflict()!
        expect(current.id).not.toBe(initial.id)
        expect(current).toMatchObject({ canSaveSeparateCopy: false, canDiscard: true })
        expect(current.operationError).toBeDefined()
        await expect(runtime.resolveStoredReceiveConflict({ id: initial.id, action: 'discard-covered-edits' })).resolves.toEqual({ kind: 'conflict-changed' })
        await expect(runtime.resolveStoredReceiveConflict({ id: current.id, action: 'save-separate-copy' })).resolves.toEqual({ kind: 'conflict-changed' })
        expect(conflict()?.id).toBe(current.id)
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
        const retried = conflict()!
        expect(retried).toMatchObject({ canSaveSeparateCopy: false, canDiscard: true })
        expect(observed.delivered).toBe(0)
        await expect(runtime.resolveStoredReceiveConflict({ id: retried.id, action: 'discard-covered-edits' })).resolves.toEqual({ kind: 'resolved' })
        const viewport = runtime.getActiveConversationViewportSource()!
        await viewport.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
        expect(viewport.snapshot().rowAt(0)?.message).toEqual(received)
    })

    it.each(['none', 'finish', 'derive'] as const)('discards a confirmed conflicting windowed journal without loading history (later failure: %s)', async failure => {
        const { store, runtime, state } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, 'changed-single')
        const originalAuthority = runtime.captureSelectedConversationAuthority()!
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0,
            { role: 'char', data: 'b-chat-1 message', chatId: 'b-chat-1-message' })
        const fullReads: { mock: { calls: unknown[][] } }[] = []
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            fullReads.push(vi.spyOn(lease, 'readConversation'))
            return lease
        })
        let failNextFinish = false
        const key = '["messages","char-b","b-chat-1"]'
        let result: LwwApplyResult | undefined
        await expect(receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'discard-windowed-conflict', incomingKeys: [key] }, async () => {
            if (!result) {
                result = { ...(await store.commit({ expectedRevision: runtime.revision, conversations: [{ type: 'replace-range',
                    characterId: 'char-b', conversationId: 'b-chat-1', start: 0, deleteCount: 1,
                    messages: [{ role: 'char', data: 'Received conflicting row', chatId: 'b-chat-1-message' }] }] })), affectedKeys: [key], heldKeys: [], deferredKeys: [] }
                expect(controller!.applyRange(0, 1, [{ role: 'char', data: 'Unsaved local row', chatId: 'b-chat-1-message' }], 'edit')).toBe(true)
            }
            return result
        })).rejects.toThrow()
        const reply = receiveInvoke.getMockImplementation()!
        receiveInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
            if (failNextFinish && command === 'pds_lww_finish_receive') { failNextFinish = false; throw new Error('Discard finish response lost') }
            return reply(command, args)
        })
        const action = runtime.captureStoredReceiveDiscard('char-b', 'b-chat-1')!
        const observations: Array<{ revision: number; authorityRevision: number; cleanVersion: boolean; coherent: boolean }> = []
        const unsubscribe = runtime.subscribeActiveConversationViewportSource(() => {
            const current = runtime.captureSelectedConversationAuthority()
            if (!current || current.sessionToken === originalAuthority.sessionToken) return
            let coherent = false
            try { runtime.captureStoredReceiveDiscard('char-b', 'b-chat-1'); coherent = true } catch { /* Collected below, never hidden by observer error handling. */ }
            observations.push({ revision: runtime.revision, authorityRevision: current.storeRevision,
                cleanVersion: current.sessionVersion === current.persistedSessionVersion, coherent })
        })
        failNextFinish = failure === 'finish'
        let failNextDerivation = failure === 'derive'
        const derive = state.afterRemoteApply!
        state.afterRemoteApply = () => {
            derive()
            if (failNextDerivation) { failNextDerivation = false; throw new Error('Discard derivation failed after publication') }
        }
        expect(await action.discard()).toMatchObject({ projection: failure === 'none' ? 'applied' : 'refresh-required' })
        const authority = runtime.captureSelectedConversationAuthority()!
        expect(authority.sessionToken).not.toBe(originalAuthority.sessionToken)
        expect(authority).toMatchObject({ sessionVersion: 0, persistedSessionVersion: 0, totalMessages: 1 })
        expect(controller!.isCurrent()).toBe(false)
        expect(observations).toContainEqual({ revision: result!.revision, authorityRevision: result!.revision, cleanVersion: true, coherent: true })
        expect(observations.every(value => value.revision === value.authorityRevision && value.cleanVersion && value.coherent)).toBe(true)
        unsubscribe()
        if (failure !== 'none') {
            const fenced = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0,
                { role: 'char', data: 'Received conflicting row', chatId: 'b-chat-1-message' })
            expect(fenced).not.toBeNull()
            expect(() => fenced!.applyRange(0, 1, [{ role: 'char', data: 'Forbidden fenced edit' }], 'edit')).toThrow()
            fenced!.release()
            getDatabase().characters.find(owner => owner.chaId === 'char-b')!.chats[0].note = 'Later metadata after published discard'
            installNativeHistoryProof(store, 'unchanged-single')
            expect(await runtime.retryCommittedWorkingSetRefresh()).toMatchObject({ projection: 'applied' })
            expect(getDatabase().characters.find(owner => owner.chaId === 'char-b')!.chats[0].note).toBe('Later metadata after published discard')
        }
        expect(fullReads.every(read => read.mock.calls.length === 0)).toBe(true)
        const source = runtime.getActiveConversationViewportSource()!
        await source.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
        expect(source.snapshot().rowAt(0)!.message.data).toBe('Received conflicting row')
        const later = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0,
            { role: 'char', data: 'Received conflicting row', chatId: 'b-chat-1-message' })
        expect(later!.applyRange(0, 1, [{ role: 'char', data: 'Edit after discard', chatId: 'b-chat-1-message' }], 'edit')).toBe(true)
        later!.release()
        await runtime.flushPendingDataLocally('after-windowed-discard')
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.message.map(message => message.data)).toEqual(['Edit after discard'])
        if (failure !== 'none') expect((await store.readConversation('char-b', 'b-chat-1'))!.value.note).toBe('Later metadata after published discard')
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it.each(['apply', 'history-proof', 'opaque history proof'] as const)('rebases metadata-only windowed recency changed during %s without replacing native fields', async timing => {
        const { store, runtime } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, 'unchanged-single')
        const character = getDatabase().characters.find(value => value.chaId === 'char-b')!
        const before = character.lastInteraction
        const localRecency = timing === 'history-proof' ? 333 : 222
        const opaque = timing === 'opaque history proof'
        const receivedRow = { role: 'user' as const, data: 'Received row past the history proof budget', chatId: 'received-opaque-row' }
        if (opaque) store.rebaseConversationHistory = async () => ({ kind: 'conflict', reason: 'history-budget' })
        if (timing === 'history-proof') {
            const readProof = store.rebaseConversationHistory!
            let edited = false
            store.rebaseConversationHistory = async request => {
                const proof = await readProof(request)
                if (!edited) {
                    edited = true
                    expect(runtime.recordSelectedCharacterLastInteraction(runtime.captureSelectedConversationAuthority()!, 222, localRecency)).toBe(true)
                }
                return proof
            }
        }
        const affectedKeys = ['["character","char-b","lastInteraction"]', '["character","char-b","creatorNotes"]']
        if (opaque) affectedKeys.push('["messages","char-b","b-chat-1"]')
        await receiveStoredPage(store, runtime, { bindingAuthority: '1', requestId: 'windowed-metadata-only', incomingKeys: affectedKeys }, async () => {
            const committed = await store.commit({ expectedRevision: runtime.revision, unitMutations: [
                { type: 'set', key: affectedKeys[0], value: 111 },
                { type: 'set', key: affectedKeys[1], value: 'Native metadata retained' },
            ], ...(opaque ? { conversations: [{ type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1',
                start: 0, deleteCount: 1, messages: [receivedRow] }] } : {}) })
            expect(runtime.recordSelectedCharacterLastInteraction(runtime.captureSelectedConversationAuthority()!, before, 222)).toBe(true)
            return { ...committed, affectedKeys, heldKeys: [], deferredKeys: [] }
        })
        await runtime.flushPendingDataLocally('windowed-metadata-only-rebase')
        expect((await store.readCharacter('char-b'))?.value).toMatchObject({ lastInteraction: localRecency, creatorNotes: 'Native metadata retained' })
        if (opaque) {
            const source = runtime.getActiveConversationViewportSource()!
            await source.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
            expect(source.snapshot().rowAt(0)?.message).toEqual(receivedRow)
        }
        expect(runtime.pendingWorkingSetRefreshRevision).toBeNull()
    })

    it('retains only the effective windowed snapshot across finish failures and later local edits', async () => {
        const { store, runtime } = await receiveRuntime(true, 1)
        installNativeHistoryProof(store, 'unchanged-single')
        const controller = await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0,
            { role: 'char', data: 'b-chat-1 message', chatId: 'b-chat-1-message' })
        expect(controller).not.toBeNull()
        const active = new Set<object>()
        let maximum = 0
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            active.add(lease)
            maximum = Math.max(maximum, active.size)
            const release = lease.release.bind(lease)
            lease.release = async () => { await release(); active.delete(lease) }
            return lease
        })
        let finishes = 0
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => ({ ...(await store.commit({ expectedRevision: runtime.revision,
                rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: !getDatabase().classicMaxWidth }] })),
                affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }),
        })
        installNativeReceive(store, async (command, args) => {
            if (command === 'pds_lww_finish_receive' && ++finishes <= 2) {
                if (finishes === 1) expect(controller!.applyRange(0, 1,
                    [{ role: 'char', data: 'Local edit 1', chatId: 'b-chat-1-message' }], 'edit')).toBe(true)
                throw new Error('synthetic finish response loss')
            }
            return ipc(command, args)
        })
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'windowed-finish-retry', incomingKeys: ['["root","classicMaxWidth"]'] }))
            .rejects.toThrow('synthetic finish response loss')
        expect(active.size).toBe(1)
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
        expect(active.size).toBe(1)
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        expect(active.size).toBe(0)
        expect(maximum).toBeLessThanOrEqual(2)
        expect(controller!.applyRange(0, 1, [{ role: 'char', data: 'Local edit 2', chatId: 'b-chat-1-message' }], 'edit')).toBe(true)
        controller!.release()
        await runtime.flushPendingDataLocally('windowed-finish-retry-local-edits')
        expect((await store.readConversation('char-b', 'b-chat-1'))?.value.message)
            .toEqual([{ role: 'char', data: 'Local edit 2', chatId: 'b-chat-1-message' }])
    })

    it('recovers a stored receive across native deletion and windowed message changes without loading full histories', async () => {
        const { store, runtime, saveFailures } = await receiveRuntime(true, 1)
        const receivedWidth = !getDatabase().classicMaxWidth
        const fullReads: { mock: { calls: unknown[][] } }[] = []
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            fullReads.push(vi.spyOn(lease, 'readConversation'))
            return lease
        })
        const answer = installSilentAfterAdvance(store, async () => {
            const committed = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{type: 'set', key: 'classicMaxWidth', value: receivedWidth}] })
            getDatabase().characters[1].chats[0].note = 'Local note during receive'
            runtime.markPersistentDataDirty(1)
            return { ...committed, affectedKeys: ['["root","classicMaxWidth"]'], heldKeys: [], deferredKeys: [] }
        })
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'windowed-recovery', incomingKeys: ['["root","classicMaxWidth"]'] })).rejects.toThrow('No answer from the app core')
        answer()
        await store.commit({ expectedRevision: (await store.readRoot()).revision,
            unitMutations: [{type: 'delete', key: '["exists","character","char-a"]'}],
            conversations: [{type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-1', start: 1, deleteCount: 0,
                messages: [{role: 'char', data: 'Later native message', chatId: 'later-native-message'}]}],
        })
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({projection: 'applied'})
        expect(getDatabase().classicMaxWidth).toBe(receivedWidth)
        expect(getDatabase().characters.map(value => value.chaId)).toEqual(['char-b'])
        expect(get(selectedCharID)).toBe(0)
        expect(getDatabase().characters[0].chats[0].note).toBe('Local note during receive')
        expect(runtime.getSelectedConversationMode()).toBe('windowed')
        expect(runtime.getActiveConversationViewportSource()?.snapshot().totalMessages).toBe(2)
        expect(fullReads.flatMap(read => read.mock.calls)).toEqual([])
        await runtime.flushPendingDataLocally('windowed-receive-recovered')
        expect((await store.readConversationMetadata('char-b', 'b-chat-1'))?.value).toMatchObject({totalMessages: 2, conversation: {note: 'Local note during receive'}})
        expect(saveFailures).toEqual([])
    })

    // Holds the whole open chat, as a send or a script does, and writes a row into it.
    const rowForOpenChat = async (runtime: PersistentDataRuntime) => {
        const owner = await runtime.acquireCompleteConversation('row', runtime.captureSelectedConversationTarget()!)
        onTestFinished(() => owner.release())
        return () => { runtime.getActiveConversationSession()!.append({ role: 'user', data: 'unsaved', chatId: 'unsaved' }) }
    }

    it.each([[true, false], [false, false], [true, true], [false, true]])('returns to no selection when the selected character is removed (windowed=%s, unsaved row=%s)', async (windowed, unsaved) => {
        const { store, runtime, receive, saveFailures, atProjection } = await receiveRuntime(windowed, 1)
        await receive(['["exists","character","char-b"]'], [], unsaved ? await rowForOpenChat(runtime) : undefined)

        expect(atProjection[0]).toEqual({ selected: -1, character: undefined, conversation: undefined })
        flushSync()
        expect(get(selectedCharID)).toBe(-1)
        expect(getDatabase().characters.map((value) => value.chaId)).toEqual(['char-a'])
        expect(runtime.captureSelectedConversationTarget()).toBeNull()
        expect(runtime.getSelectedConversationMode()).toBeNull()
        const commit = vi.spyOn(store, 'commit')
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-selected-character-removal')
        await receive([])
        expect(saveFailures).toEqual([])
        expect(JSON.stringify(commit.mock.calls)).not.toContain('char-b')
        expect(await store.readCharacterSummary('char-b')).toBeNull()
    })

    it.each([true, false])('keeps the selected character when an earlier one is removed (windowed=%s)', async (windowed) => {
        const { store, runtime, receive, saveFailures, atProjection } = await receiveRuntime(windowed, 1)
        await receive(['["exists","character","char-a"]'])

        expect(atProjection[0]).toEqual({ selected: 0, character: 'char-b', conversation: 'b-chat-1' })
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-1' })
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        const commit = vi.spyOn(store, 'commit')
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-earlier-character-removal')
        expect(saveFailures).toEqual([])
        expect(commit).not.toHaveBeenCalled()
    })

    it.each([true, false])('keeps the open conversation when an earlier one is removed (windowed=%s)', async (windowed) => {
        const { store, runtime, receive, saveFailures, atProjection } = await receiveRuntime(windowed, 1, 1)
        await receive(['["exists","conversation","char-b","b-chat-1"]'])

        expect(atProjection[0]).toEqual({ selected: 1, character: 'char-b', conversation: 'b-chat-2' })
        expect(getDatabase().characters[1].chatPage).toBe(0)
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-2' })
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('after-earlier-conversation-removal')
        expect(saveFailures).toEqual([])
        // Only the local position of the open conversation follows it.
        expect(commit.mock.calls.flatMap(([input]) => input.unitMutations ?? [])).toEqual([{ key: '["character","char-b","chatPage"]', type: 'set', value: 0 }])
    })

    it.each([[true, false], [false, false], [false, true], [true, true]])('keeps the open conversation when a received order moves it (windowed=%s, native prepend=%s)', async (windowed, prepend) => {
        const { store, runtime, receive, saveFailures, atProjection } = await receiveRuntime(windowed, 1)
        const ids = prepend ? ['new-chat', 'b-chat-1', 'b-chat-2'] : ['b-chat-2', 'b-chat-1']
        const order = { key: '["order","conversations","char-b"]', type: 'set' as const, value: { ids, folders: [] } }
        if (prepend) {
            await receiveNativeCommit(store, runtime, {
                unitMutations: [order],
                conversations: [{ type: 'replace-range', characterId: 'char-b', conversationId: 'new-chat',
                    start: 0, deleteCount: 0, messages: [], conversation: { id: 'new-chat', name: 'New', note: 'New note', localLore: [] } }],
            }, [order.key, '["exists","conversation","char-b","new-chat"]'])
            expect(getCatalogConversationCount(getDatabase().characters[1])).toBe(3)
        } else {
            await receive([order])
        }

        expect(atProjection[0]).toEqual({ selected: 1, character: 'char-b', conversation: 'b-chat-1' })
        expect(getDatabase().characters[1].chats.map((value) => value.id)).toEqual(ids)
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-1' })
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        await runtime.flushPendingDataLocally('after-conversation-order')
        expect(saveFailures).toEqual([])
        if (prepend) expect((await store.readConversationMetadata('char-b', 'new-chat'))!.value.conversation.note).toBe('New note')
    })

    it.each([true, false])('detects a same-length edit of a long character and conversation field (windowed=%s)', async (windowed) => {
        const { openStore, runtime, receive, saveFailures } = await receiveRuntime(windowed, 1)
        const long = (letter: string) => letter.repeat(60)
        await receive([
            { key: '["character","char-b","desc"]', type: 'set', value: long('a') },
            { key: '["conversation","char-b","b-chat-1","note"]', type: 'set', value: long('a') },
        ])
        const selected = getDatabase().characters[1]
        expect([selected.desc, selected.chats[0].note]).toEqual([long('a'), long('a')])
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('settle-after-receive')
        selected.desc = long('b')
        selected.chats[0].note = long('b')
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('same-length-long-fields')
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        const reopened = await openStore()
        expect((await reopened.readCharacter('char-b'))?.value.desc).toBe(long('b'))
        expect((await reopened.readConversation('char-b', 'b-chat-1'))?.value).toMatchObject({
            note: long('b'), message: chat('b-chat-1').message,
        })

        if (windowed) {
            expect(await runtime.activateConversation('b-chat-2')).toBe(true)
            const current = getDatabase().characters[1]
            expect(current.desc).toBe(long('b'))
            current.desc = ''
            current.firstMessage = 'Edited greeting'
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('clear-description-after-switch')
            expect(await runtime.activateConversation('b-chat-1')).toBe(true)
            await runtime.flushPendingDataLocally('return-to-edited-chat')
            expect((await reopened.readCharacter('char-b'))?.value).toMatchObject({
                desc: '', firstMessage: 'Edited greeting', chatPage: 0,
            })
            expect(getDatabase().characters[1].chats[0].note).toBe(long('b'))
            expect((await reopened.readConversation('char-b', 'b-chat-2'))?.value).toMatchObject({
                note: '', message: chat('b-chat-2').message,
            })
        }
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('keeps display and script edits together and invalidates the asset manifest only on deletion (windowed=%s)', async windowed => {
        const { store, runtime, openStore, saveFailures } = await receiveRuntime(windowed, 1)
        const { updateInlayScreen } = await import('../process/inlayScreen')
        const owner = { kind: 'character-additional-assets' as const, characterId: 'char-b' }
        const head = { owner, present: true as const, manifestHash: 'ab'.repeat(32), entryCount: 1 }
        const assets = [['face', 'assets/face.png', 'png']]
        const script = { comment: 'Rule', type: 'editdisplay', in: 'before', out: 'after' }
        const unitMutations: PersistentUnitMutation[] = [
            { key: '["character","char-b","additionalAssets"]', type: 'set', value: assets },
            { key: '["character","char-b","prebuiltAssetExclude"]', type: 'set', value: ['assets/face.png'] },
            { key: '["character","char-b","customscript"]', type: 'set', value: [script] },
            { key: '["character","char-b","alternateGreetings"]', type: 'set', value: ['Alternate'] },
            { key: '["conversation","char-b","b-chat-1","fmIndex"]', type: 'set', value: 0 },
        ]
        await receiveNativeCommit(store, runtime, { unitMutations, assetOwnerHeads: [head] }, unitMutations.map(unit => unit.key))
        const fullReads: { mock: { calls: unknown[][] } }[] = [vi.spyOn(store, 'readConversation')]
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            fullReads.push(vi.spyOn(lease, 'readConversation'))
            return lease
        })
        const selected = getDatabase().characters[1]
        selected.desc = 'Edited description'
        selected.customscript[0].out = 'edited'
        selected.viewScreen = 'emotion'
        selected.emotionImages = [['happy', 'assets/happy.png']]
        selected.inlayViewScreen = true
        updateInlayScreen(selected)
        selected.newGenData!.emotionInstructions = 'Custom emotion instructions'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('save-display-and-script')
        const reader = await openStore()
        const expected = {
            desc: 'Edited description', customscript: [{ ...script, out: 'edited' }],
            viewScreen: 'emotion', emotionImages: [['happy', 'assets/happy.png']], inlayViewScreen: true,
            newGenData: { emotionInstructions: 'Custom emotion instructions' },
        }
        expect((await reader.readCharacter('char-b'))!.value).toMatchObject({ ...expected, additionalAssets: assets })
        expect((await reader.readAssetOwnerHead(owner))?.value).toEqual(head)
        expect((await reader.readConversation('char-b', 'b-chat-1'))!.value.fmIndex).toBe(0)

        const current = getDatabase().characters[1]
        current.additionalAssets!.splice(0, 1)
        current.prebuiltAssetExclude = []
        current.chats[0].fmIndex = -1
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('remove-last-display-asset')
        expect((await reader.readCharacter('char-b'))!.value).toMatchObject({ ...expected, additionalAssets: [], prebuiltAssetExclude: [] })
        expect(await reader.readAssetOwnerHead(owner)).toBeNull()
        expect((await reader.readConversation('char-b', 'b-chat-1'))!.value).toMatchObject({
            fmIndex: -1, message: chat('b-chat-1').message,
        })
        const edited = getDatabase().characters[1]
        edited.inlayViewScreen = false
        edited.additionalAssets = undefined
        updateInlayScreen(edited)
        const reset = safeStructuredClone(edited.newGenData)
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('disable-empty-inlay')
        const detail = (await reader.readCharacter('char-b'))!.value
        expect(detail).not.toHaveProperty('additionalAssets')
        expect(detail).toMatchObject({ inlayViewScreen: false, newGenData: reset })
        expect((await reader.readConversation('char-b', 'b-chat-2'))!.value.message).toEqual(chat('b-chat-2').message)
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        if (windowed) expect(fullReads.flatMap(read => read.mock.calls)).toEqual([])
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('keeps a script edit made during a receive and takes the other received fields (windowed=%s)', async windowed => {
        const { store, runtime, receive, openStore, saveFailures } = await receiveRuntime(windowed, 1)
        const rule = (out: string) => ({ comment: 'Rule', type: 'editdisplay', in: 'before', out })
        const set = (field: string, value: unknown): PersistentUnitMutation => ({ key: JSON.stringify(['character', 'char-b', field]), type: 'set', value })
        await receive([set('customscript', [rule('first')]), set('emotionImages', [['happy', 'assets/happy.png']])])
        const commit = store.commit.bind(store)
        vi.spyOn(store, 'commit').mockImplementationOnce(request => {
            getDatabase().characters[1].customscript[0].out = 'local'
            runtime.markPersistentDataDirty(1)
            return commit(request)
        })
        const received = { emotionImages: [['sad', 'assets/sad.png']], image: 'assets/other.png', backgroundHTML: '<p>Other</p>' }
        await receive([set('customscript', [rule('other')]), ...Object.entries(received).map(([field, value]) => set(field, value))])
        await runtime.flushPendingDataLocally('save-after-received-display-edit')
        const expected = { ...received, customscript: [rule('local')] }
        expect(getDatabase().characters[1]).toMatchObject(expected)
        expect((await (await openStore()).readCharacter('char-b'))!.value).toMatchObject(expected)
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        expect(saveFailures).toEqual([])
    })

    it('rejects untracked folder changes alongside windowed script edits without a partial save', async () => {
        const { store, runtime } = await receiveRuntime(true, 1)
        const selected = getDatabase().characters[1]
        const before = (await store.readCharacter('char-b'))!.value
        selected.desc = 'Edited description'
        selected.customscript = [{ comment: '', type: 'editdisplay', in: 'before', out: 'after' }]
        selected.chatFolders.push({ id: 'folder', name: 'Folder', folded: false })
        runtime.markPersistentDataDirty(1)
        await expect(runtime.flushPendingDataLocally('unsupported-windowed-folders'))
            .rejects.toThrow(WindowedConversationRequiresCompatibilityError)
        expect((await store.readCharacter('char-b'))!.value).toEqual(before)
    })

    it.each([true, false])('uses stored display records only while the live configuration matches (windowed=%s)', async (windowed) => {
        const { runtime, receive, saveFailures } = await receiveRuntime(windowed, 1)
        const displayRevision = () => runtime.peekDisplayRecordRevision('char-b', 'b-chat-1')
        expect(displayRevision()).toBe(runtime.revision)
        const script = { comment: '', type: 'editdisplay', in: 'before', out: 'after' }
        await receive([
            { key: '["character","char-b","customscript"]', type: 'set', value: [script] },
            { key: '["character","char-b","additionalAssets"]', type: 'set', value: [['face', 'assets/a.png', 'png']] },
        ])
        const revision = runtime.revision
        expect(displayRevision()).toBe(revision)
        expect(runtime.peekDisplayRecordRevision('char-b', 'b-chat-2')).toBeNull()

        const db = getDatabase()
        const owner = db.characters[1]
        owner.customscript[0].out = 'edited'
        expect(displayRevision()).toBeNull()
        owner.customscript[0].out = 'after'
        expect(displayRevision()).toBe(revision)
        db.modules.push({ id: 'display', name: 'Display', description: '', regex: [{ ...script }] })
        runtime.markPersistentDataDirty(1)
        expect(displayRevision()).toBeNull()
        await runtime.flushPendingDataLocally('display-records')
        expect(saveFailures).toEqual([])
        expect(runtime.revision).toBeGreaterThan(revision)
        expect(displayRevision()).toBe(runtime.revision)

        owner.additionalAssets![0][1] = 'assets/b.png'
        expect(displayRevision()).toBeNull()
        owner.additionalAssets![0][1] = 'assets/a.png'
        expect(displayRevision()).toBe(runtime.revision)
        const preset = db.botPresets[db.botPresetsId]
        const original = preset.mainPrompt
        preset.mainPrompt += ' edited'
        expect(displayRevision()).toBeNull()
        preset.mainPrompt = original
        expect(displayRevision()).toBe(runtime.revision)
        db.presetRegex.push({ ...script })
        expect(displayRevision()).toBeNull()
        db.presetRegex.pop()
        expect(displayRevision()).toBe(runtime.revision)
        db.enabledModules.push('display')
        expect(displayRevision()).toBeNull()
        db.enabledModules.pop()
        owner.chats[0].scriptstate = { '$seen': true }
        expect(displayRevision()).toBe(runtime.revision)
        owner.chats[0].modules = ['display']
        expect(displayRevision()).toBeNull()
    })

    it('saves a same-length edit of a long message in a complete conversation', async () => {
        const { store, runtime, saveFailures } = await receiveRuntime(false, 1)
        // After the first save the baseline shares the capture, so the second edit must not alias it.
        for (const letter of ['a', 'b']) {
            getDatabase().characters[1].chats[0].message[0].data = letter.repeat(60)
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally(`long-message-${letter}`)
            expect((await store.readConversation('char-b', 'b-chat-1'))!.value.message[0].data).toBe(letter.repeat(60))
        }
        expect(saveFailures).toEqual([])
    })

    it('notifies published changes and reopens the fallback after a failed native derivation', async () => {
        const { runtime, store, state } = await receiveRuntime(false, 1, 1)
        const width = !getDatabase().classicMaxWidth
        const rootChanges = vi.spyOn(state, 'afterRemoteRootChange')
        pluginRuntime.load.mockClear()
        const derive = state.afterRemoteApply!
        state.afterRemoteApply = () => {
            state.afterRemoteApply = derive
            throw new Error('Failed after publication')
        }
        const mutations: PersistentUnitMutation[] = [
            { type: 'delete', key: '["exists","conversation","char-b","b-chat-2"]' },
            { type: 'set', key: '["record","plugins","added"]', value: { name: 'added', displayName: 'Added',
                script: '// synthetic', arguments: {}, realArg: {}, version: '3.0', customLink: [], argMeta: {}, enabled: true } },
        ]
        await expect(receiveNativeCommit(store, runtime, {
            unitMutations: mutations, rootMutations: [{ type: 'set', key: 'classicMaxWidth', value: width }],
        }, [...mutations.map(value => value.key), '["root","classicMaxWidth"]'])).rejects.toThrow('Failed after publication')
        await vi.dynamicImportSettled()
        expect(getDatabase().classicMaxWidth).toBe(width)
        expect(rootChanges.mock.calls.some(([fields]) => fields.has('classicMaxWidth'))).toBe(true)
        expect(pluginRuntime.load).toHaveBeenCalledOnce()
        expect(runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        await vi.waitFor(() => expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-1' }))
        await vi.dynamicImportSettled()
        expect(pluginRuntime.load).toHaveBeenCalledOnce()
    })

    it('leaves a conversation while its reply streams and returns to it', async () => {
        const { runtime, saveFailures } = await receiveRuntime(true, 1)
        const stream = (isStreaming: boolean, mode?: 'balanced') => {
            if (mode) setStreamingConversation('b-chat-1', mode)
            else clearStreamingConversation('b-chat-1')
            Object.assign(getDatabase().characters[1].chats[0], { isStreaming, activeStreamingDisplayOptimizationMode: mode })
        }
        onTestFinished(() => clearStreamingConversation('b-chat-1'))
        stream(true, 'balanced')
        expect(await runtime.activateConversation('b-chat-2')).toBe(true)
        expect(await runtime.activateConversation('b-chat-1')).toBe(true)
        expect(await runtime.activateConversation('b-chat-2')).toBe(true)
        stream(false)
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('ended-reply')
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('keeps the content of a conversation another writer adds (windowed=%s)', async (windowed) => {
        const { store, runtime, receive, saveFailures } = await receiveRuntime(windowed, 1)
        const added = {
            name: 'Added', note: 'Added note', localLore: [{ key: 'word', secondkey: '', comment: '', content: 'Added lore' }], modules: ['module-a'],
            scriptstate: { $hp: '7' }, supaMemoryData: 'Added memory', savedToggleValues: { toggle: '1' }, lastDate: 1_700_000_000_000,
        }
        const message = { role: 'char', data: 'Added message', chatId: 'added-message' } as const
        await receive([
            { key: '["exists","conversation","char-b","added"]', type: 'set', value: true },
            ...Object.entries(added).map(([field, value]) => ({ key: JSON.stringify(['conversation', 'char-b', 'added', field]), type: 'set' as const, value })),
        ], [{ type: 'replace-range', characterId: 'char-b', conversationId: 'added', start: 0, deleteCount: 0, messages: [message] }])
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-added-conversation')

        expect(saveFailures).toEqual([])
        expect((await store.readConversation('char-b', 'added'))!.value).toMatchObject({ ...added, message: [message] })
        await runtime.activateConversation('added')
        expect(getDatabase().characters[1].chats[getDatabase().characters[1].chatPage]).toMatchObject({ id: 'added', ...added })
        await runtime.flushPendingDataLocally('after-opening-added-conversation')
        expect(saveFailures).toEqual([])
        expect((await store.readConversation('char-b', 'added'))!.value).toMatchObject({ ...added, message: [message] })
    })

    it('opens a conversation that received messages while it was closed', async () => {
        const { store, runtime, receive } = await receiveRuntime(true, 1)
        await receive([], [{ type: 'replace-range', characterId: 'char-b', conversationId: 'b-chat-2', start: 1, deleteCount: 0,
            messages: [{ role: 'user', data: 'Received message', chatId: 'received-message' }] }])

        expect(await runtime.activateConversation('b-chat-2')).toBe(true)
        expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-2' })
        expect((await store.readConversation('char-b', 'b-chat-2'))!.value.message).toHaveLength(2)
    })

    it('keeps the content of closed conversations when a character stays loaded after leaving it', async () => {
        const { store, runtime, saveFailures } = await receiveRuntime(true, 1, 0, ['b-chat-1', 'b-chat-2'], undefined, { note: 'Stored note', modules: ['module-a'] })
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        expect(await runtime.activateCharacter('char-b')).toBe(true)
        const left = getDatabase().characters[1]
        // A conversation that still streams keeps its character loaded.
        left.chats[0].isStreaming = true
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        expect(getDatabase().characters[1].chats).toHaveLength(2)
        getDatabase().characters[1].chats[1].name = 'Renamed'
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-leaving-loaded-character')

        expect(saveFailures).toEqual([])
        expect((await store.readConversationMetadata('char-b', 'b-chat-2'))!.value.conversation).toMatchObject({ name: 'Renamed', note: 'Stored note', modules: ['module-a'] })
    })

    it.each([
        [true, 'nothing', false], [false, 'nothing', false], [true, 'a reply ends', false], [false, 'a reply ends', false],
        [true, 'a send starts', false], [false, 'a send starts', false], [true, 'nothing', true], [false, 'nothing', true],
    ] as const)('opens the first remaining conversation when the open one is removed (windowed=%s, %s while it is read, unsaved row=%s)', async (windowed, meanwhile, unsaved) => {
        const { store, runtime, receive, saveFailures, atProjection } = await receiveRuntime(windowed, 1, 1, ['b-chat-1', 'b-chat-2', 'b-chat-3'])
        const remaining = (await store.readConversation('char-b', 'b-chat-1'))!.value
        const row = unsaved ? await rowForOpenChat(runtime) : undefined
        const commit = vi.spyOn(store, 'commit')
        const method = (windowed ? 'readConversationMetadata' : 'readConversation') as 'readConversation'
        const read = store[method].bind(store)
        let send: GenerationReservation | null = null
        if (meanwhile !== 'nothing') vi.spyOn(store, method).mockImplementationOnce(async (...args) => {
            const value = await read(...args)
            if (meanwhile === 'a reply ends') doingChat.set(true)
            else {
                send = reserveGeneration()
                allowNativeGenerationNavigation(send!)
            }
            return value
        })
        await receive(['["exists","conversation","char-b","b-chat-2"]'], [], row)

        expect(atProjection[0]).toEqual({ selected: 1, character: 'char-b', conversation: 'b-chat-1' })
        if (meanwhile !== 'nothing') {
            await vi.waitFor(() => expect(get(doingChat)).toBe(true))
            await new Promise(resolve => setTimeout(resolve, 30))
            expect(runtime.captureSelectedConversationTarget()?.conversationId).not.toBe('b-chat-1')
            send?.release()
            doingChat.set(false)
        }
        await vi.waitFor(() => {
            expect(runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: 'char-b', conversationId: 'b-chat-1' })
        })
        expect(runtime.getSelectedConversationMode()).toBe(windowed ? 'windowed' : 'complete')
        await runtime.flushPendingDataLocally('after-open-conversation-removal')
        await receive([])
        expect(saveFailures).toEqual([])
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value.message).toEqual(remaining.message)
        expect(await store.readConversationMetadata('char-b', 'b-chat-2')).toBeNull()
        // Besides the received removal, only the local position of the newly opened conversation is written.
        expect(commit.mock.calls.map(([input]) => input.unitMutations)).toEqual([
            [{ key: '["exists","conversation","char-b","b-chat-2"]', type: 'delete' }],
            [{ key: '["character","char-b","chatPage"]', type: 'set', value: 0 }],
        ])
    })

    it.each([
        ['character', '["exists","character","char-b"]', -1, undefined],
        ['conversation', '["exists","conversation","char-b","b-chat-1"]', 1, 'b-chat-2'],
    ] as const)('installs a valid selection when a committed refresh removes the selected %s', async (_scope, key, selected, conversation) => {
        for (const [windowed, targeted] of [[true, true], [true, false], [false, true], [false, false]]) {
            const { store, runtime, saveFailures } = await receiveRuntime(windowed, 1)
            // A targeted pass patches only a working set that a refresh projected.
            const projection = await runtime.acquireCommittedWorkingSetRefreshFence()
            try {
                await projection.refreshCommittedWorkingSet(runtime.revision)
            } finally {
                projection.release()
            }
            const { revision } = await store.commit({ expectedRevision: runtime.revision, unitMutations: [{ key, type: 'delete' }] })
            const fence = await runtime.acquireCommittedWorkingSetRefreshFence()
            try {
                // Without a change set this store has no change window, so the working set is reprojected.
                const changeSet = { root: false, presets: false, pluginStorage: false, wholeLibrary: false, characterIds: ['char-b'], conversations: [] }
                await expect(fence.refreshCommittedWorkingSet(revision, targeted ? { changeSet } : undefined)).resolves.toMatchObject({ projection: 'applied' })
            } finally {
                fence.release()
            }

            expect(get(selectedCharID)).toBe(selected)
            const current = getDatabase().characters[get(selectedCharID)]
            expect(current?.chats[current.chatPage ?? 0]?.id).toBe(conversation)
            expect(runtime.captureSelectedConversationTarget()?.conversationId).toBe(conversation)
            await runtime.flushPendingDataLocally('after-refresh-removal')
            expect(saveFailures).toEqual([])
            workingSetResidency.clear()
        }
    })

    // A sync delivers the fields of a record in pages, and the app stays usable between two of them.
    const receiveHalf = async (windowed: boolean, chats: string[], fields: Record<string, unknown> = {}, note?: string) => {
        const fixture = await receiveRuntime(windowed, 0)
        const { store, runtime, receive } = fixture
        const field = (...key: string[]) => JSON.stringify(key)
        await receive([
            { key: field('exists', 'character', 'new'), type: 'set', value: { type: 'character' } },
            ...Object.entries({ name: 'Received name', ...fields }).map(([name, value]): PersistentUnitMutation => ({ key: field('character', 'new', name), type: 'set', value })),
            ...chats.map((id): PersistentUnitMutation => ({ key: field('exists', 'conversation', 'new', id), type: 'set', value: true })),
            ...(note === undefined ? [] : chats).map((id): PersistentUnitMutation => ({ key: field('conversation', 'new', id, 'note'), type: 'set', value: note })),
        ])
        const open = () => runtime.activateCharacter('new', { normalize: (value) => characterFormatUpdate(value, { updateInteraction: true }) })
        const live = () => getDatabase().characters.find((value) => value.chaId === 'new')!
        const storedChats = async () => (await store.queryConversations({ characterId: 'new', order: 'configured', limit: 9 })).items.map((value) => value.id)
        const save = async () => {
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-opening')
        }
        return { ...fixture, field, open, live, save, storedChats, stored: async () => (await store.readCharacter('new'))!.value }
    }
    const openHalfReceived = async (...args: Parameters<typeof receiveHalf>) => {
        const fixture = await receiveHalf(...args), [windowed, chats] = args
        expect(await fixture.open()).toBe(true)
        expect(fixture.runtime.getSelectedConversationMode()).toBe(windowed && chats.length > 0 ? 'windowed' : 'complete')
        return fixture
    }

    it.each([[true, ['new-chat']], [false, ['new-chat']], [true, []], [false, []]])(
        'stores no default for a field a character lacks when it is opened (windowed=%s, chats=%j)', async (windowed, chats) => {
            const { store, runtime, receive, saveFailures, field, live, save, stored, storedChats } = await openHalfReceived(windowed, chats)
            await save()
            const shown = { desc: '', firstMessage: '', personality: '', globalLore: [], alternateGreetings: [], creation_date: expect.any(Number) }
            expect(live()).toMatchObject({ ...shown, chats: [{ fmIndex: -1, localLore: [] }] })
            // The open chat and the time of the last visit belong to this device.
            const { chatPage: _page, lastInteraction: _visit, ...synced } = await stored()
            expect(synced).toEqual({ type: 'character', chaId: 'new', name: 'Received name' })
            expect(await storedChats()).toEqual(chats)
            if (chats.length) expect((await store.readConversationMetadata('new', 'new-chat'))!.value.conversation).not.toHaveProperty('fmIndex')
            // The store holds no rows a windowed conversation could read for the created chat.
            else expect(runtime.tryDemoteSelectedConversation()).toBe(false)

            const texts = { desc: 'Received description', firstMessage: 'Received greeting', globalLore: [{ key: 'a', content: 'Received lore', secondkey: '', comment: '' }] }
            await receive([
                ...Object.entries(texts).map(([name, value]): PersistentUnitMutation => ({ key: field('character', 'new', name), type: 'set', value })),
                ...(chats.length ? [] : [{ key: field('exists', 'conversation', 'new', 'new-chat'), type: 'set' as const, value: true }]),
                { key: field('conversation', 'new', 'new-chat', 'name'), type: 'set', value: 'Received chat' },
                { key: field('conversation', 'new', 'new-chat', 'fmIndex'), type: 'set', value: 2 },
            ])
            await vi.waitFor(() => expect(live().chats).toMatchObject([{ id: 'new-chat', name: 'Received chat', fmIndex: 2 }]))
            expect(live()).toMatchObject({ ...shown, ...texts })
            const commit = vi.spyOn(store, 'commit')
            await save()
            expect(commit).not.toHaveBeenCalled()
            expect(await stored()).toMatchObject(texts)
            expect(await storedChats()).toEqual(['new-chat'])
            expect(saveFailures).toEqual([])
        },
    )

    it.each([[true, ['new-chat']], [false, ['new-chat']], [true, []], [false, []]])(
        'takes the next page when it arrives before the opening is saved (windowed=%s, chats=%j)', async (windowed, chats) => {
            const { receive, saveFailures, field, live, save, stored, storedChats } = await openHalfReceived(windowed, chats)
            await receive([
                { key: field('character', 'new', 'desc'), type: 'set', value: 'Received description' },
                ...(chats.length ? [] : [{ key: field('exists', 'conversation', 'new', 'new-chat'), type: 'set' as const, value: true }]),
                { key: field('conversation', 'new', 'new-chat', 'fmIndex'), type: 'set', value: 2 },
            ])
            await save()
            expect(live()).toMatchObject({ desc: 'Received description', personality: '', chats: [{ id: 'new-chat', fmIndex: 2 }] })
            const { chatPage: _page, lastInteraction: _visit, ...synced } = await stored()
            expect(synced).toEqual({ type: 'character', chaId: 'new', name: 'Received name', desc: 'Received description' })
            expect(await storedChats()).toEqual(['new-chat'])
            expect(saveFailures).toEqual([])
        },
    )

    it.each([true, false])('stores an edit of a field that only showed a default, and no other default with it (windowed=%s)', async (windowed) => {
        const { store, runtime, live, open, save, stored, saveFailures } = await openHalfReceived(windowed, ['new-chat'])
        await save()
        const openedAt = live().creation_date
        const greeting = async () => (await store.readConversationMetadata('new', 'new-chat'))!.value.conversation.fmIndex
        const editor = await runtime.acquireCompleteConversation('character-editor', runtime.captureSelectedConversationTarget()!)
        // Back at the default, the second edit is still a change of its own.
        for (const [desc, fmIndex] of [['Typed description', 0], ['', -1]] as const) {
            live().desc = desc
            live().chats[0].fmIndex = fmIndex
            await save()
            expect(await stored()).toMatchObject({ desc })
            expect(await stored()).not.toHaveProperty('personality')
            expect(await greeting()).toBe(fmIndex)
        }
        editor.release()

        expect(await runtime.activateCharacter('char-a')).toBe(true)
        expect(await open()).toBe(true)
        await save()
        expect(live().creation_date).toBe(openedAt)
        expect(await stored()).not.toHaveProperty('creation_date')
        expect(saveFailures).toEqual([])
    })

    it.each((['a stored edit', 'a received chat field', 'a chat replacement', 'a chat switch', 'a setting and a field a plugin writes', 'a refresh', 'opening it again', 'activating it again'] as const).flatMap((action) =>
        (action === 'a chat replacement' ? [false] : [true, false]).flatMap((windowed) => action.includes('chat') ? [[action, windowed, ['new-chat']] as const] : [[action, windowed, ['new-chat']] as const, [action, windowed, []] as const])),
    )('keeps showing the defaults of an open character after %s (windowed=%s, chats=%j)', async (action, windowed, chats) => {
        const { store, runtime, receive, field, open, live, save, stored, storedChats, saveFailures } = await openHalfReceived(windowed, [...chats])
        await save()
        const { creation_date } = live(), { id } = live().chats[0]
        let page = 0
        if (action === 'a stored edit') await runtime.mutatePersistentCharacterDetail('new', 'rename', ({ character }) => { character.name = 'Renamed' })
        else if (action === 'a received chat field') await receive([{ key: field('conversation', 'new', 'new-chat', 'note'), type: 'set', value: 'Received note' }])
        else if (action === 'a chat replacement') await runtime.replacePersistentConversation('new', 'new-chat', 'replace', { id, name: 'Replaced', message: [] } as unknown as Chat)
        else if (action === 'a setting and a field a plugin writes') {
            const setting: PersistentUnitMutation = { key: field('root', 'loreBookDepth'), type: 'set', value: 7 }
            await runtime.commitPersistentUnitIntent('plugin-write', [setting, { key: field('character', 'new', 'personality'), type: 'set', value: 'Written' }])
            await runtime.commitPreparedUnitIntent('plugin-write', async () => ({ unitMutations: [{ ...setting, value: 8 } as PersistentUnitMutation], conversations: [] }))
        } else if (action === 'a chat switch') {
            await receive([{ key: field('exists', 'conversation', 'new', 'second-chat'), type: 'set', value: true }])
            expect(await runtime.activateCharacter('new')).toBe(true)
            expect(await runtime.activateConversation('second-chat')).toBe(true)
            page = 1
        } else if (action === 'a refresh') {
            const { revision } = await store.commit({ expectedRevision: runtime.revision, unitMutations: [{ key: field('character', 'new', 'name'), type: 'set', value: 'Renamed' }] })
            const fence = await runtime.acquireCommittedWorkingSetRefreshFence()
            try { await fence.refreshCommittedWorkingSet(revision) } finally { fence.release() }
        } else {
            if (action === 'opening it again') expect(await runtime.activateCharacter('char-a')).toBe(true)
            expect(await (action === 'opening it again' ? open() : runtime.activateCharacter('new'))).toBe(true)
        }
        expect(live()).toMatchObject({ desc: '', alternateGreetings: [], creation_date })
        const shown = page ? { id: 'second-chat' } : { id }
        expect(live().chats[page]).toMatchObject({ ...shown, fmIndex: -1, localLore: [] })

        // The next page of the sync still wins over every default, also in a chat that was left.
        const received = page ? [...chats, 'second-chat'] : [...chats]
        await save()
        const greeting = async (chat: string) => (await store.readConversationMetadata('new', chat))!.value.conversation.fmIndex
        for (const chat of received) expect(await greeting(chat)).toBeUndefined()
        await receive([{ key: field('character', 'new', 'desc'), type: 'set', value: 'Received description' },
            ...received.map((chat): PersistentUnitMutation => ({ key: field('conversation', 'new', chat, 'fmIndex'), type: 'set', value: 2 }))])
        expect(live()).toMatchObject({ desc: 'Received description' })
        expect(live().chats[page]).toMatchObject({ ...shown, fmIndex: chats.length ? 2 : -1 })
        const commit = vi.spyOn(store, 'commit')
        await save()
        expect(commit).not.toHaveBeenCalled()
        expect(await stored()).not.toHaveProperty('creation_date')
        expect(await storedChats()).toEqual(received)
        for (const chat of received) expect(await greeting(chat)).toBe(2)
        expect(saveFailures).toEqual([])
    })

    it.each((['an import into a list', 'a module toggle'] as const).flatMap((edit) => [[edit, true], [edit, false]] as const))(
        'hands the shown defaults to %s and stores only what it changed (windowed=%s)', async (edit, windowed) => {
            const { runtime, live, save, stored, saveFailures } = await openHalfReceived(windowed, ['new-chat'])
            await save()
            const entry = { key: 'a', content: 'Imported lore', secondkey: '', comment: '' } as never
            const add = ({ character }: { character: Omit<Database['characters'][number], 'chats'> }) => {
                expect(character).toMatchObject({ desc: '', customscript: [], emotionImages: [] })
                character.globalLore.push(entry)
            }
            if (edit === 'an import into a list') expect(await runtime.mutatePersistentCharacterDetail('new', 'import', add)).toBe(true)
            else expect(await runtime.mutateCharacterDetailFields('new', 'toggle', add, live)).toBe(true)
            expect(live()).toMatchObject({ desc: '', globalLore: [entry] })
            await save()
            const { chatPage: _page, lastInteraction: _visit, ...synced } = await stored()
            expect(synced).toEqual({ type: 'character', chaId: 'new', name: 'Received name', globalLore: [entry] })
            expect(saveFailures).toEqual([])
        },
    )

    it.each([true, false])('stores what the opening converted and not the old default greeting it shows (windowed=%s)', async (windowed) => {
        const { store, live, save, stored, saveFailures } = await openHalfReceived(windowed, ['new-chat'],
            { firstMsgIndex: 0, alternateGreetings: ['Alternate'], postHistoryInstructions: 'Old instruction' }, '')
        expect(live().chats[0]).toMatchObject({ note: 'Old instruction', fmIndex: 0 })
        await save()
        expect(await stored()).toMatchObject({ postHistoryInstructions: null })
        expect(await stored()).not.toHaveProperty('personality')
        const chat = (await store.readConversationMetadata('new', 'new-chat'))!.value.conversation
        expect(chat).toMatchObject({ note: 'Old instruction' })
        expect(chat).not.toHaveProperty('fmIndex')
        expect(live().chats[0]).toMatchObject({ note: 'Old instruction', fmIndex: 0 })
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('stores the original greeting chosen over an old default greeting before the opening is saved (windowed=%s)', async (windowed) => {
        const { store, live, save, saveFailures } = await openHalfReceived(windowed, ['new-chat'], { firstMsgIndex: 0, alternateGreetings: ['Alternate'] })
        expect(live().chats[0].fmIndex).toBe(0)
        live().chats[0].fmIndex = -1
        await save()
        expect((await store.readConversationMetadata('new', 'new-chat'))!.value.conversation.fmIndex).toBe(-1)
        expect(live().chats[0].fmIndex).toBe(-1)
        expect(saveFailures).toEqual([])
    })

    it('keeps the created chat of a character with an old default greeting out of the store until its greeting is chosen', async () => {
        const { store, live, save, storedChats, saveFailures } = await openHalfReceived(false, [], { firstMsgIndex: 0, alternateGreetings: ['Alternate'] })
        await save()
        const chat = live().chats[0]
        expect(chat.fmIndex).toBe(0)
        expect(await storedChats()).toEqual([])
        chat.fmIndex = -1
        await save()
        expect((await store.readConversation('new', chat.id!))!.value.fmIndex).toBe(-1)
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('stores no default with a branch of a chat (windowed=%s)', async (windowed) => {
        const { store, runtime, receive, stored, saveFailures } = await openHalfReceived(windowed, ['new-chat'])
        await receive([], [{ type: 'replace-range', characterId: 'new', conversationId: 'new-chat', start: 0, deleteCount: 0,
            messages: [{ role: 'user', data: 'Branch here', chatId: 'row' }] }])
        const context = {
            captureCurrent: () => {
                const character = getDatabase().characters[get(selectedCharID)]
                return { character, conversation: character.chats[character.chatPage ?? 0] }
            },
            getCurrentSession: () => runtime.getActiveConversationSession(),
        }
        const editor = await runtime.acquireCompleteConversation('branch', runtime.captureSelectedConversationTarget()!)
        const target = captureChatMessageTarget({ ...context, absoluteIndex: 0 })!
        const ids = ['folder', 'branch', 'marker']
        expect(await createCapturedConversationBranch({
            target, context, runtime, createFolderOnBranch: true, createId: () => ids.shift()!,
            createBranchName: (name) => `${name} (branch)`, navigateToBranch: async () => true,
        })).toBe(true)
        editor.release()
        const { chatPage: _page, lastInteraction: _visit, ...synced } = await stored()
        expect(synced).toEqual({ type: 'character', chaId: 'new', name: 'Received name', chatFolders: [{ id: 'folder', name: expect.any(String), folded: false }] })
        const source = (await store.readConversationMetadata('new', 'new-chat'))!.value.conversation
        expect(source).toMatchObject({ folderId: 'folder' })
        expect(source).not.toHaveProperty('fmIndex')
        expect((await store.readConversation('new', 'branch'))!.value.message).toHaveLength(2)
        expect(saveFailures).toEqual([])
    })

    it('keeps showing the default greeting while a reply is written over a head another writer moved', async () => {
        const { store, runtime, live, save, field, saveFailures } = await openHalfReceived(false, ['new-chat'])
        await save()
        const phase = openGenerationOutputPhase({ characterId: 'new', conversationId: 'new-chat' }, 'streaming', () => null, () => true, () => undefined as never)
        onTestFinished(() => phase.close())
        const { revision } = await store.commit({ expectedRevision: runtime.revision,
            unitMutations: [{ key: field('conversation', 'new', 'new-chat', 'note'), type: 'set', value: 'Another writer' }] })
        await runtime.adoptObservedRevision(revision)
        expect(live().chats[0]).toMatchObject({ note: 'Another writer', fmIndex: -1, localLore: [] })
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('stores no default of the open chat when other devices change or remove a value (windowed=%s)', async (windowed) => {
        const { store, receive, field, live, save, saveFailures } = await openHalfReceived(windowed, ['new-chat'])
        const greeting = field('conversation', 'new', 'new-chat', 'fmIndex')
        const steps: [PersistentUnitMutation | string, number][] = [
            [{ key: field('character', 'new', 'firstMsgIndex'), type: 'set', value: 0 }, -1],
            [{ key: greeting, type: 'set', value: 2 }, 2],
            [greeting, -1],
        ]
        for (const [unit, shown] of steps) {
            await receive([unit])
            await save()
            expect(live().chats[0].fmIndex).toBe(shown)
            expect((await store.readConversationMetadata('new', 'new-chat'))!.value.conversation.fmIndex).toBe(shown === -1 ? undefined : shown)
        }
        await receive([{ key: field('character', 'new', 'desc'), type: 'set', value: 'Received' }])
        await save()
        await receive([field('character', 'new', 'desc')])
        await save()
        expect(live().desc).toBe('')
        expect((await store.readCharacter('new'))!.value).not.toHaveProperty('desc')
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('keeps received values and shown defaults when a message is written during a native receive (greeting received=%s)', async (greeting) => {
        const { store, runtime, field, live, save, stored, saveFailures } = await openHalfReceived(true, ['new-chat'])
        await save()
        const values: [string[], unknown][] = [[['character', 'new', 'desc'], 'Received description'], ...(greeting ? [[['conversation', 'new', 'new-chat', 'fmIndex'], 2] as [string[], unknown]] : [])]
        const affectedKeys = values.map(([key]) => field(...key)), message = { role: 'user' as const, data: 'Written during the receive', chatId: 'written' }
        store.rebaseConversationHistory = async () => ({ kind: 'mapped', originalCount: 0, currentCount: 0, spans: [] })
        installNativeReceive(store, nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => {
                const chat = live().chats[0]
                const controller = runtime.captureWindowedConversationMutationController(runtime.captureSelectedConversationTarget()!, { ...chat, message: [] }, 0)!
                expect(controller.applyRange(0, 0, [message], 'append')).toBe(true)
                controller.release()
                return { ...await store.commit({ expectedRevision: runtime.revision, unitMutations: values.map(([key, value]) => ({ key: field(...key), type: 'set', value })) }), affectedKeys, heldKeys: [], deferredKeys: [] }
            },
        }))
        await runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), incomingKeys: affectedKeys })
        const shown = { desc: 'Received description', personality: '', chats: [{ fmIndex: greeting ? 2 : -1, localLore: [] }] }
        expect(live()).toMatchObject(shown)
        await save()
        expect(live()).toMatchObject(shown)
        expect(await stored()).not.toHaveProperty('personality')
        const { message: messages, fmIndex } = (await store.readConversation('new', 'new-chat'))!.value
        expect({ messages, fmIndex }).toEqual({ messages: [message], fmIndex: greeting ? 2 : undefined })
        expect(saveFailures).toEqual([])
    })

    // An earlier process ended in the middle of this receive, and it goes on before anything of the opening can be saved.
    const openBeforeLeftoverReceive = async (fixture: Awaited<ReturnType<typeof receiveHalf>>, commit: Omit<WorkingSetCommit, 'expectedRevision'>, affectedKeys: string[]) => {
        const { store, runtime, open } = fixture
        const ipc = nativeReceiveIpc({
            revision: async () => (await store.readRoot()).revision,
            apply: async () => ({ ...await write({ expectedRevision: runtime.revision, ...commit }), affectedKeys, heldKeys: [], deferredKeys: [] }),
        })
        const write = refuseCommitsBesideReceive(store, ipc)
        await leaveReceiveOpen(ipc, { mode: 'drain', bindingAuthority: '1' })
        installNativeReceive(store, ipc)
        expect(await open()).toBe(true)
        await runtime.drainLwwDeferred()
        await vi.waitFor(async () => expect(await ipc('pds_native_receive_recover')).toEqual([]))
    }

    it.each([true, false])('takes the values of a native receive over the defaults of an opening that is not saved yet (windowed=%s)', async (windowed) => {
        const fixture = await receiveHalf(windowed, ['new-chat'], { postHistoryInstructions: 'Folded into the note' }, '')
        const { store, field, live, save, stored, saveFailures } = fixture
        const values: [string[], unknown][] = [[['character', 'new', 'desc'], 'Received description'], [['conversation', 'new', 'new-chat', 'fmIndex'], 2]]
        store.rebaseConversationHistory = async () => ({ kind: 'mapped', originalCount: 0, currentCount: 0, spans: [] })
        await openBeforeLeftoverReceive(fixture, { unitMutations: values.map(([key, value]) => ({ key: field(...key), type: 'set', value })) }, values.map(([key]) => field(...key)))
        const shown = { desc: 'Received description', personality: '', chats: [{ fmIndex: 2, localLore: [], note: 'Folded into the note' }] }
        expect(live()).toMatchObject(shown)
        const commit = vi.spyOn(store, 'commit')
        await save()
        expect(live()).toMatchObject(shown)
        // Nothing but the conversion and the visit is stored, or the received values would lose the time of their own edit.
        const written = commit.mock.calls.flatMap(([{ unitMutations, conversations }]) => [
            ...(unitMutations ?? []).map(({ key }) => JSON.parse(key).at(-1)),
            ...(conversations ?? []).flatMap((change) => change.type === 'replace-range' ? [...(change.patch?.set ?? []).map(([name]) => name), ...(change.patch?.delete ?? [])] : [change.type]),
        ])
        expect(written.filter((name) => name !== 'chatPage').sort()).toEqual(['lastInteraction', 'note', 'postHistoryInstructions'])
        expect(await stored()).toMatchObject({ desc: 'Received description', postHistoryInstructions: null })
        expect(await stored()).not.toHaveProperty('personality')
        expect((await store.readConversationMetadata('new', 'new-chat'))!.value.conversation).toMatchObject({ fmIndex: 2, note: 'Folded into the note' })
        expect(saveFailures).toEqual([])
    })

    it.each([
        ['deletes', ['new-chat', 'second-chat']], ['archives', ['new-chat', 'second-chat']], ['deletes the chat of', ['new-chat', 'second-chat']], ['deletes', []],
    ])('finds no local edit in a character that was only opened when a native receive %s it (chats=%j)', async (change, chats) => {
        const fixture = await receiveHalf(false, chats)
        const { store, field, conflict } = fixture
        if (change === 'archives') {
            const acquire = store.acquireRevision.bind(store)
            vi.spyOn(store, 'acquireRevision').mockImplementation(async (revision) => {
                const lease = await acquire(revision), summary = lease.readCharacterSummary.bind(lease)
                lease.readCharacterSummary = async (id) => {
                    const value = await summary(id)
                    return value && id === 'new' ? { ...value, archived: { archivedAt: 1, conversationCount: 2, messageCount: 0 } } : value
                }
                return lease
            })
        }
        const key = change === 'archives' ? field('archive', 'new') : change === 'deletes' ? field('exists', 'character', 'new') : field('exists', 'conversation', 'new', 'new-chat')
        await openBeforeLeftoverReceive(fixture, change === 'archives'
            ? { rootMutations: [{ type: 'set', key: 'theme', value: 'received' }] } : { unitMutations: [{ key, type: 'delete' }] }, [key])
        expect(conflict()).toBeNull()
        const left = getDatabase().characters.find((value) => value.chaId === 'new')
        if (change === 'deletes the chat of') expect(left!.chats.map(({ id }) => id)).toEqual(['second-chat'])
        else expect(!left || isWorkingSetCharacterStub(left)).toBe(true)
    })

    it.each([true, false])('displays an opened character from its stored record (windowed=%s)', async (windowed) => {
        const { runtime } = await openHalfReceived(windowed, ['new-chat'])
        expect(runtime.peekDisplayRecordRevision('new', 'new-chat')).toBe(runtime.revision)
    })

    it.each([true, false])('commits nothing for an opening that only filled in defaults (windowed=%s)', async (windowed) => {
        vi.spyOn(Date, 'now').mockReturnValue(1_700_000_000_000)
        onTestFinished(() => { vi.mocked(Date.now).mockRestore() })
        const { store, runtime, live, open, save, saveFailures } = await openHalfReceived(windowed, ['new-chat'])
        await save()
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        await save()
        const commit = vi.spyOn(store, 'commit')
        expect(await open()).toBe(true)
        await save()
        expect(live()).toMatchObject({ desc: '' })
        expect(commit).not.toHaveBeenCalled()
        expect(saveFailures).toEqual([])
    })

    const pluginAccess = ({ store, runtime }: Pick<Awaited<ReturnType<typeof receiveRuntime>>, 'store' | 'runtime'>) => createPluginDatabaseAccess({
        owner: { name: 'synthetic', source: 'plugin' } as never, store, getLiveRuntime: () => runtime,
        flushPendingData: (reason) => runtime.flushPendingDataLocally(reason),
        getCompatibilityDatabase: getDatabase,
        getSelectedCharacterId: () => 'new',
        captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
        acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
        refreshSelectedConversationAfterReplacement: (target, session) => runtime.refreshSelectedConversationAfterReplacement(target, session),
        getPersistentRevision: () => runtime.revision,
        commitPersistentUnitIntent: (reason, units, conversations, messages) => runtime.commitPersistentUnitIntent(reason, units, conversations, messages),
        reportIdentityReplacementRejected: () => undefined,
        getNavigationGeneration: () => runtime.getNavigationGeneration(),
        readPluginStorageSnapshot: async () => ({}),
        getStorageAuthorityEpoch: () => runtime.getStorageAuthorityEpoch(),
        assertPersistentMutationAllowed: (epoch) => runtime.assertPersistentMutationAllowed(epoch),
        snapshot: safeStructuredClone,
    })

    const patchAccess = (runtime: ReturnType<typeof createPersistentDataRuntime>) => createConversationPatchAccess({
        commitStreamingPatch: async () => null, flushPendingData: (reason) => runtime.flushPendingDataLocally(reason),
        getPersistentRevision: () => runtime.revision, captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
        acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
        getActiveConversationSession: () => runtime.getActiveConversationSession(), getSelectedConversation: () => null,
        isConversationGenerating: () => false, isGenerationRequestPhaseOpen: () => false, trackConversationPatch: () => () => undefined,
        commitPreparedUnitIntent: (reason, prepare) => runtime.commitPreparedUnitIntent(reason, prepare),
    })

    it.each([
        ['a field', ['chats', 0, 'note'], 'patched', { note: 'patched' }],
        ['a message list', ['chats', 0, 'message'], [{ role: 'user', data: 'patched', chatId: 'row' }], { message: [{ data: 'patched' }] }],
        ['the folders of the chats', ['chatFolders'], [{ id: 'folder', name: 'patched', folded: false }], {}],
    ])('stores the first chat of an open character when a plugin patches %s', async (_name, path, value, chat) => {
        const { runtime, store, live, save, stored, storedChats, saveFailures } = await openHalfReceived(false, [])
        const access = pluginAccess({ runtime, store })
        const index = getDatabase().characters.findIndex((value) => value.chaId === 'new'), id = live().chats[0].id!
        await access.patchDatabase([{ op: 'replace', path: ['characters', index, ...path], value }],
            { allowedKeys: ['characters'], readOnlyPaths: [] }, { pluginName: 'synthetic', signal: new AbortController().signal })
        expect(await storedChats()).toEqual([id])
        expect(live().chats).toMatchObject([{ id, ...chat }])
        live().name = 'Edited after the patch'
        await save()
        expect((await stored()).name).toBe('Edited after the patch')
        expect((await store.readConversation('new', id))!.value).toMatchObject(chat)
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('gives a plugin the first chat of an open character without storing it (windowed=%s)', async (windowed) => {
        const { runtime, store, live, save, storedChats, saveFailures } = await openHalfReceived(windowed, [])
        await save()
        const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const id = live().chats[0].id!, chat = { id, name: 'Chat 1', note: '', message: [], localLore: [], fmIndex: -1 }
        const index = getDatabase().characters.findIndex((value) => value.chaId === 'new')
        const read = (await access.getCurrentCharacter(context))!
        expect(read.chats).toEqual([chat])
        expect(await access.getChatFromIndex(index, 0, context)).toEqual(chat)
        expect((await access.queryConversations({ characterId: 'new' })).items).toMatchObject([{ id, name: 'Chat 1', messageCount: 0 }])
        expect(await access.queryConversationMessages({ characterId: 'new', conversationId: id, limit: 5 })).toMatchObject({ messages: [], totalMessages: 0 })
        expect(await access.queryConversationMessages({ characterId: 'new', conversationId: 'other', limit: 5 })).toBeNull()
        expect(await access.readConversationContext(normalizeConversationContextInput({ characterId: 'new', conversationId: id, messages: { limit: 5 } }), { allowPrivate: true }))
            .toMatchObject({ messages: { messages: [], totalMessages: 0 } })
        const streamed: Array<{ type: string; value?: unknown }> = []
        for await (const chunk of (await access.getFullObjectSnapshotStream({}, context))!.value as any) streamed.push(...(chunk.type === 'batch' ? chunk.chunks : [chunk]))
        expect(streamed.find((chunk) => chunk.type === 'conversationStart')?.value).toMatchObject({ id, fmIndex: -1 })
        await save()
        expect(await storedChats()).toEqual([])

        await access.setCurrentCharacter({ ...read, chats: [{ ...read.chats[0], note: 'Written by a plugin' }] }, context)
        expect(await storedChats()).toEqual([id])
        expect((await store.readConversation('new', id))!.value).toMatchObject({ name: 'Chat 1', note: 'Written by a plugin' })
        expect(live().chats).toMatchObject([{ id, note: 'Written by a plugin' }])
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('gives a plugin every stored chat with its greeting and lorebook (open=%s)', async (open) => {
        const { runtime, store, receive, field, save } = await openHalfReceived(false, ['new-chat'], { firstMsgIndex: 1 })
        await save()
        if (!open) {
            await receive([
                { key: field('exists', 'character', 'closed'), type: 'set', value: { type: 'character' } },
                { key: field('character', 'closed', 'firstMsgIndex'), type: 'set', value: 1 },
                { key: field('exists', 'conversation', 'closed', 'closed-chat'), type: 'set', value: true },
            ])
        }
        const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const characterId = open ? 'new' : 'closed', id = `${characterId}-chat`
        const index = getDatabase().characters.findIndex((value) => value.chaId === characterId)
        await receive([field('conversation', characterId, id, 'localLore')])
        expect((await access.queryConversations({ characterId })).items).toMatchObject([{ id, fmIndex: 1 }])
        const read = (await access.getCharacterFromIndex(index, context))!
        expect(read.chats).toMatchObject([{ id, fmIndex: 1, localLore: [] }])
        await access.setCharacterToIndex(index, { ...read, name: 'Written by a plugin' }, context)
        expect((await store.readCharacter(characterId))!.value).toMatchObject({ name: 'Written by a plugin' })
        expect((await store.readConversationMetadata(characterId, id))!.value.conversation).not.toHaveProperty('fmIndex')
        // A plugin that leaves the shown fields out removes nothing.
        const commit = vi.spyOn(store, 'commit')
        const { desc: _desc, ...rest } = (await access.getCharacterFromIndex(index, context))!
        const { fmIndex: _greeting, localLore: _lore, ...chat } = rest.chats[0]
        await access.setCharacterToIndex(index, { ...rest, name: 'Written again', chats: [chat] } as never, context)
        expect(commit.mock.calls.flatMap(([input]) => input.unitMutations ?? [])).toEqual([{ key: field('character', characterId, 'name'), type: 'set', value: 'Written again' }])
    })

    it.each([true, false])('keeps what a plugin writes beside a created first chat that the received ones replaced (windowed=%s)', async (windowed) => {
        const { runtime, store, receive, field, save, stored, storedChats, saveFailures } = await openHalfReceived(windowed, [])
        await save()
        const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const read = (await access.getCurrentCharacter(context))!
        await receive([{ key: field('exists', 'conversation', 'new', 'new-chat'), type: 'set', value: true }])
        await access.setCurrentCharacter({ ...read, personality: 'Written late', chats: [{ ...read.chats[0], note: 'Late note' }] }, context)
        expect(await stored()).toMatchObject({ personality: 'Written late' })
        expect(await storedChats()).toEqual(['new-chat'])
        // A message is never lost, so the chat is stored beside the received one.
        const id = read.chats[0].id!, message = [{ role: 'user' as const, data: 'Late message' }]
        const write = (messages: typeof message) => runtime.commitPersistentUnitIntent('plugin-write', [], [], [{ characterId: 'new', conversationId: id, messages }])
        await write([])
        expect(await storedChats()).toEqual(['new-chat'])
        await write(message)
        expect((await storedChats()).sort()).toEqual([id, 'new-chat'].sort())
        expect((await store.readConversation('new', id))!.value).toMatchObject({ name: 'Chat 1', note: '', message })
        await save()
        // Another device deletes it, and a later write does not bring it back.
        await receive([field('exists', 'conversation', 'new', id)])
        await Promise.allSettled([write(message)])
        expect(await storedChats()).toEqual(['new-chat'])
        await save()
        expect(saveFailures).toEqual([])
    })

    it.each([[false, 'messages'], [false, 'note'], [true, 'messages'], [true, 'note']] as const)(
        'shows a chat that a late plugin write created, so that chats can still be added and ordered (windowed=%s, write=%s)', async (windowed, write) => {
            const { runtime, receive, field, live, save, storedChats, saveFailures } = await openHalfReceived(windowed, [])
            await save()
            const id = live().chats[0].id!, received = field('exists', 'conversation', 'new', 'new-chat')
            await receive([{ key: received, type: 'set', value: true }])
            // A note alone creates the chat only when no other one is stored.
            if (write === 'note') {
                await receive([received])
                await runtime.commitPersistentUnitIntent('plugin-write', [{ key: field('conversation', 'new', id, 'note'), type: 'set', value: 'Late note' }])
            } else await runtime.commitPersistentUnitIntent('plugin-write', [], [], [{ characterId: 'new', conversationId: id, messages: [{ role: 'user', data: 'Late message' }] }])
            const before = write === 'note' ? [id] : ['new-chat', id]
            expect(live().chats.map((chat) => chat.id)).toEqual(before)
            await save()
            const edit = async (change: (chats: Chat[]) => Chat[]) => {
                if (runtime.getSelectedConversationMode() === 'windowed') {
                    expect(runtime.editWindowedChatList(runtime.captureSelectedConversationTarget()!, (character) => {
                        character.chats = change(character.chats)
                        return null
                    })).toMatchObject({ kind: 'applied' })
                } else live().chats = change(live().chats)
                await save()
            }
            await edit((chats) => [...chats, { id: 'added', name: 'Added', note: '', localLore: [], message: [] }])
            expect(await storedChats()).toEqual([...before, 'added'])
            await edit((chats) => [...chats].reverse())
            expect(await storedChats()).toEqual([...before, 'added'].reverse())
            expect(saveFailures).toEqual([])
        },
    )

    it.each([[true, 'note'], [true, 'messages'], [true, 'patch'], [false, 'note']] as const)(
        'stores the first chat of a closed character with a plugin write to it (windowed=%s, write=%s)', async (windowed, write) => {
            const { runtime, store, live, save, storedChats, saveFailures } = await openHalfReceived(windowed, [])
            await save()
            const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
            const read = (await access.getCurrentCharacter(context))!, id = read.chats[0].id!
            expect(await runtime.activateCharacter('char-a')).toBe(true)
            const index = getDatabase().characters.findIndex((value) => value.chaId === 'new')
            const message = [{ role: 'user' as const, data: 'Written by a plugin' }]
            const change = write === 'note' ? { note: 'Written by a plugin' } : write === 'messages' ? { message } : { scriptstate: { mood: 'calm' } }
            if (write === 'patch') {
                expect(await patchAccess(runtime).patchConversation({ characterId: 'new', conversationId: id, mutationId: 'patch', messages: [], chatVariables: [{ key: 'mood', value: 'calm' }] }))
                    .toMatchObject({ status: 'applied' })
            } else await access.setChatToIndex(index, 0, { ...read.chats[0], ...change }, context)
            expect(await storedChats()).toEqual([id])
            expect((await store.readConversation('new', id))!.value).toEqual({ id, name: 'Chat 1', note: '', localLore: [], fmIndex: -1, message: [], ...change })
            await save()
            expect(await runtime.activateCharacter('new')).toBe(true)
            expect(live().chats).toMatchObject([{ id }])
            expect(saveFailures).toEqual([])
        },
    )

    it.each([[true, 'chat', false], [false, 'chat', false], [true, 'patch', false], [false, 'page', false], [true, 'patch', true], [false, 'chat', true]] as const)('stores a second plugin write to a first chat that is being stored (windowed=%s, first=%s, opened again=%s)', async (windowed, first, again) => {
        const { runtime, store, receive, field, open, live, save, storedChats, saveFailures } = await openHalfReceived(windowed, [])
        await save()
        const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const patch = (mutationId: string) => patchAccess(runtime).patchConversation({ characterId: 'new', conversationId: id, mutationId, messages: [], chatVariables: [{ key: 'mood', value: 'calm' }] })
        const index = getDatabase().characters.findIndex((value) => value.chaId === 'new')
        const chat = (await access.getCurrentCharacter(context))!.chats[0], id = chat.id!
        // The second write looks its chat up while the first one is on its way to the store.
        const signal = () => {
            let fire = () => {}
            const fired = new Promise<void>((resolve) => { fire = resolve })
            return { fire, fired }
        }
        const waiting = signal(), storing = signal(), reading = signal(), opened = signal()
        let late = false
        const lateStore: PersistentDataStore = Object.assign(Object.create(store), {
            acquireRevision: async (revision: number) => {
                if (!late) return store.acquireRevision(revision)
                waiting.fire()
                await storing.fired
                const lease = await store.acquireRevision(revision)
                reading.fire()
                return { ...lease, queryConversations: async (input: Parameters<typeof lease.queryConversations>[0]) => {
                    await opened.fired
                    return lease.queryConversations(input)
                } }
            },
        })
        const lateAccess = pluginAccess({ runtime, store: lateStore })
        // A plugin that has read the chat reads the store only to find its place.
        const lateChat = again ? (await lateAccess.getCurrentCharacter(context))!.chats[0] : chat
        late = true
        const second = lateAccess.setChatToIndex(index, 0, { ...lateChat, message: [{ role: 'user', data: 'Second' }] }, context)
        await waiting.fired
        const commit = store.commit.bind(store)
        store.commit = async (input) => {
            storing.fire()
            await reading.fired
            return commit(input)
        }
        if (first === 'chat') await access.setChatToIndex(index, 0, { ...chat, note: 'First' }, context)
        else if (first === 'page') {
            live().chats[0].note = 'First'
            await save()
        } else await patch('first')
        if (again) expect(await open()).toBe(true)
        opened.fire()
        await second
        expect(await storedChats()).toEqual([id])
        expect((await store.readConversation('new', id))!.value).toMatchObject({
            message: [{ role: 'user', data: 'Second' }], ...(first === 'patch' ? { scriptstate: { mood: 'calm' } } : { note: 'First' }),
        })
        await save()
        // Once it was stored, only the store tells whether the chat is still there.
        await receive([field('exists', 'conversation', 'new', id)])
        expect((await access.queryConversations({ characterId: 'new' })).items).toEqual([])
        expect(await patch('late')).not.toMatchObject({ status: 'applied' })
        expect(await storedChats()).toEqual([])
        expect(saveFailures).toEqual([])
    })

    it.each([['a person', true], ['a plugin', true], ['a person', false], ['a plugin', false]] as const)('keeps a first chat writable for %s after a plugin write to it found the storage full (opened again=%s)', async (writer, again) => {
        const { runtime, store, open, live, save, storedChats } = await openHalfReceived(true, [])
        await save()
        const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const index = getDatabase().characters.findIndex((value) => value.chaId === 'new')
        const chat = (await access.getChatFromIndex(index, 0, context))!, id = chat.id!
        const commit = vi.spyOn(store, 'commit').mockRejectedValueOnce(new DOMException('full', 'QuotaExceededError'))
        await expect(access.setChatToIndex(index, 0, { ...chat, name: 'Refused' }, context)).rejects.toThrow('full')
        commit.mockRestore()
        if (again) expect(await open()).toBe(true)
        await save()
        if (writer === 'a person') {
            const lease = await runtime.acquireCompleteConversation('bound-editor', runtime.captureSelectedConversationTarget())
            live().chats[0].note = 'Written later'
            lease.release()
        } else await access.setChatToIndex(index, 0, { ...(await access.getChatFromIndex(index, 0, context))!, note: 'Written later' }, context)
        await save()
        expect(await storedChats()).toEqual([id])
        expect((await store.readConversationMetadata('new', id))!.value.conversation.note).toBe('Written later')
    })

    it.each([false, true])('saves a rename after every receive around chats that lack fields (native=%s)', async (native) => {
        const { store, runtime, receive, field, live, save, stored, storedChats, saveFailures } = await openHalfReceived(true, ['new-chat'])
        const rename = async (id: string, name: string) => {
            // The chat list is edited against the saved one.
            await save()
            expect(runtime.editWindowedChatList(runtime.captureSelectedConversationTarget()!, (character) => {
                character.chats.find((chat) => chat.id === id)!.name = name
                return null
            }), name).toMatchObject({ kind: 'applied' })
            await save()
            expect(saveFailures, name).toEqual([])
            expect((await readChat(id)).name).toBe(name)
        }
        const readChat = async (id: string) => (await store.readConversationMetadata('new', id))!.value.conversation
        const set = (value: unknown, ...key: string[]): PersistentUnitMutation => ({ key: field(...key), type: 'set', value })
        const remove = (...key: string[]): PersistentUnitMutation => ({ key: field(...key), type: 'delete' })
        const receiveUnits = (units: PersistentUnitMutation[]) => native
            ? receiveNativeCommit(store, runtime, { unitMutations: units }, units.map(({ key }) => key))
            : receive(units.map((unit) => unit.type === 'delete' ? unit.key : unit))
        const order = (ids: string[], folders: unknown[] = []) => set({ ids, folders }, 'order', 'conversations', 'new')
        await save()
        expect(runtime.editWindowedChatList(runtime.captureSelectedConversationTarget()!, (character) => {
            character.chats.push({ id: 'bare', message: [] } as unknown as Chat)
            return null
        })).toMatchObject({ kind: 'applied' })
        await save()
        await runtime.replacePersistentConversation('new', 'bare', 'replace-chat', { ...await readChat('bare'), message: [{ role: 'user', data: 'Replaced' }] })
        await rename('bare', 'Replaced')
        const receives: PersistentUnitMutation[][] = [
            [order(['bare', 'new-chat'])],
            [set(true, 'exists', 'conversation', 'new', 'added'), order(['added', 'bare', 'new-chat'])],
            [set('Received elsewhere', 'character', 'char-a', 'desc')],
            [set('Received', 'character', 'new', 'desc')],
            [remove('character', 'new', 'desc')],
            [set(2, 'conversation', 'new', 'bare', 'fmIndex'), set('Received note', 'conversation', 'new', 'bare', 'note')],
            [remove('conversation', 'new', 'bare', 'fmIndex'), remove('conversation', 'new', 'bare', 'note')],
            [set(2, 'conversation', 'new', 'new-chat', 'fmIndex')],
            [remove('conversation', 'new', 'new-chat', 'fmIndex')],
            [set('Received name', 'conversation', 'new', 'added', 'name')],
            [remove('exists', 'conversation', 'new', 'added'), order(['new-chat', 'bare'])],
        ]
        for (const [step, units] of receives.entries()) {
            await receiveUnits(units)
            expect(live().chatFolders).toEqual([])
            await rename('bare', `Bare ${step}`)
            await rename('new-chat', `Open ${step}`)
            // A default the page showed gives way to a received value.
            for (const unit of units) {
                const [kind, , id, name] = JSON.parse(unit.key)
                if (kind === 'conversation' && name !== 'name') expect((await readChat(id))[name], unit.key).toEqual(unit.type === 'set' ? unit.value : undefined)
            }
        }
        // The second one arrives before anything is saved.
        await receiveUnits([order(['new-chat', 'bare']), remove('conversation', 'new', 'bare', 'fmIndex')])
        await receiveUnits([set(3, 'conversation', 'new', 'bare', 'fmIndex')])
        await rename('bare', 'Received greeting')
        expect((await readChat('bare')).fmIndex).toBe(3)
        await receiveUnits([remove('conversation', 'new', 'bare', 'fmIndex')])
        await save()
        expect(await storedChats()).toEqual(['new-chat', 'bare'])
        // Nothing that was only shown reached the store.
        for (const name of ['chatFolders', 'desc', 'personality']) expect(await stored()).not.toHaveProperty(name)
        for (const id of ['bare', 'new-chat']) for (const name of ['fmIndex', 'localLore', 'note']) expect(await readChat(id), id).not.toHaveProperty(name)
    })

    it.each([[true, ['new-chat']], [false, ['new-chat']], [false, []]])('moves the old character instructions into a note only once that note arrived (windowed=%s, chats=%j)', async (windowed, chats) => {
        const { store, runtime, receive, field, open, live, save, stored, saveFailures } = await openHalfReceived(windowed, chats, { postHistoryInstructions: 'Old instructions' })
        await save()
        await receive([
            ...(chats.length ? [] : [{ key: field('exists', 'conversation', 'new', 'new-chat'), type: 'set' as const, value: true }]),
            { key: field('conversation', 'new', 'new-chat', 'note'), type: 'set', value: 'Received note' },
        ])
        await save()
        const note = async () => (await store.readConversationMetadata('new', 'new-chat'))!.value.conversation.note
        expect(await note()).toBe('Received note')
        expect(await stored()).toMatchObject({ postHistoryInstructions: 'Old instructions' })
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        expect(await open()).toBe(true)
        await save()
        expect(live().chats).toMatchObject([{ id: 'new-chat', note: 'Received note\nOld instructions' }])
        expect(await note()).toBe('Received note\nOld instructions')
        expect(await stored()).toMatchObject({ postHistoryInstructions: null })
        expect(saveFailures).toEqual([])
    })

    it('gives a plugin no first chat that was stored and deleted while its character was closed', async () => {
        const { runtime, store, receive, field, save, storedChats, saveFailures } = await openHalfReceived(true, [])
        await save()
        const access = pluginAccess({ runtime, store }), context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const chat = (await access.getCurrentCharacter(context))!.chats[0]
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        await access.setChatToIndex(getDatabase().characters.findIndex((value) => value.chaId === 'new'), 0, { ...chat, note: 'Written by a plugin' }, context)
        expect(await storedChats()).toEqual([chat.id])
        await receive([field('exists', 'conversation', 'new', chat.id!)])
        expect((await access.queryConversations({ characterId: 'new' })).items).toEqual([])
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('opens a character again while a plugin write to its first chat is being stored (left=%s)', async (left) => {
        const { runtime, store, live, save, storedChats, saveFailures } = await openHalfReceived(true, [])
        await save()
        const id = live().chats[0].id!
        if (left) expect(await runtime.activateCharacter('char-a')).toBe(true)
        let entered = () => {}, release = () => {}, write: Promise<unknown> | undefined, reads = 0
        const storing = new Promise<void>((resolve) => { entered = resolve }), read = new Promise<void>((resolve) => { release = resolve })
        const commit = store.commit.bind(store), readCharacter = store.readCharacter.bind(store), queryConversations = store.queryConversations.bind(store)
        store.commit = async (input) => {
            entered()
            await read
            return commit(input)
        }
        store.readCharacter = async (characterId) => {
            const found = await readCharacter(characterId)
            // A character without stored chats is read once more, for the complete opening.
            if (characterId === 'new' && ++reads === 2) {
                write = runtime.commitPersistentUnitIntent('plugin-write', [{ key: JSON.stringify(['conversation', 'new', id, 'name']), type: 'set', value: 'Written by a plugin' }])
                await storing
            }
            return found
        }
        store.queryConversations = async (input) => {
            const page = await queryConversations(input)
            // The chat is stored after the opening found none.
            if (write) setTimeout(release, 0)
            return page
        }
        expect(await runtime.activateCharacter('new', { normalize: (value) => characterFormatUpdate(value, { updateInteraction: true }) })).toBe(true)
        await write
        expect(await storedChats()).toEqual([id])
        expect(live().chats).toMatchObject([{ id, name: 'Written by a plugin' }])
        live().chats[0].note = 'Written after reopening'
        await save()
        expect(saveFailures).toEqual([])
        expect((await store.readConversationMetadata('new', id))!.value.conversation).toMatchObject({ name: 'Written by a plugin', note: 'Written after reopening' })
        expect(await runtime.activateCharacter('char-a')).toBe(true)
    })

    it.each([[[]], [[{ id: 'only', name: 'Only', localLore: [], message: [] }]]])('moves the old instructions of a new character into its note at once (chats=%j)', (chats) => {
        const added = completeNewCharacter({ ...createBlankChar(), postHistoryInstructions: 'Old instructions', chats: chats as unknown as Chat[] })
        expect(added).toMatchObject({ postHistoryInstructions: null, chats: [{ note: 'Old instructions' }] })
    })

    it('gives a plugin no chat of a character that was deleted before its first chat was stored', async () => {
        const { runtime, store, save } = await openHalfReceived(false, [])
        await save()
        await runtime.deletePersistentCharacters(['new'], 'delete')
        expect((await pluginAccess({ runtime, store }).queryConversations({ characterId: 'new' })).items).toEqual([])
    })

    it('gives an export, a tool and a plugin the defaults of an open character', async () => {
        const { store, runtime, stored, saveFailures } = await openHalfReceived(true, ['new-chat'])
        const access = pluginAccess({ store, runtime })
        const context = { pluginName: 'synthetic', signal: new AbortController().signal }
        const detail = { desc: '', globalLore: [], creation_date: expect.any(Number) }, chat = { fmIndex: -1, localLore: [] }
        const read = (await access.getCurrentCharacter(context))!
        expect(read).toMatchObject({ ...detail, chats: [chat] })
        expect(await runtime.readPersistentCharacterDetail('new', 'tool')).toMatchObject(detail)
        expect(await runtime.readPersistentConversation('new', 'new-chat', 'export-chat')).toMatchObject(chat)
        expect(await runtime.readPersistentCompleteCharacter('new', 'export-all-chats')).toMatchObject({ ...detail, chats: [chat] })

        await access.setCurrentCharacter({ ...read, personality: 'Written by a plugin' }, context)
        expect(await stored()).toMatchObject({ personality: 'Written by a plugin' })
        expect(await stored()).not.toHaveProperty('desc')

        // A plugin that writes a character it did not read itself is compared with the stored one.
        expect(await runtime.activateCharacter('char-a')).toBe(true)
        const index = getDatabase().characters.findIndex((value) => value.chaId === 'new')
        await pluginAccess({ store, runtime }).setCharacterToIndex(index, { ...structuredClone(read), personality: 'Written later' }, context)
        expect(await stored()).toMatchObject({ personality: 'Written later' })
        expect(await stored()).not.toHaveProperty('desc')
        expect((await store.readConversationMetadata('new', 'new-chat'))!.value.conversation).not.toHaveProperty('fmIndex')
        expect(saveFailures).toEqual([])
    })

    it.each(['binding', 'replacement', 'export', 'export of all chats', 'edit', 'message list', 'order', 'plugin patch'] as const)('stores the first chat of a character for its %s', async (use) => {
        const { runtime, live, field, save, storedChats, saveFailures } = await openHalfReceived(false, [])
        await save()
        const id = live().chats[0].id!
        if (use === 'binding') await runtime.mutateConversationBinding('new', id, { bindedPersona: 'persona' }, () => undefined)
        else if (use === 'replacement') await runtime.replacePersistentConversation('new', id, 'replace', { ...safeStructuredClone(live().chats[0]), note: 'Used' })
        else if (use === 'export') expect(await runtime.readPersistentConversation('new', id, 'export-chat')).toMatchObject({ id, name: 'Chat 1' })
        else if (use === 'export of all chats') expect((await runtime.readPersistentCompleteCharacter('new', 'export-all-chats'))!.chats).toMatchObject([{ id, name: 'Chat 1' }])
        else if (use === 'edit') await runtime.commitPersistentUnitIntent('plugin-write', [{ key: field('conversation', 'new', id, 'note'), type: 'set', value: 'Used' }])
        else if (use === 'message list') await runtime.commitPersistentUnitIntent('plugin-write', [], [], [{ characterId: 'new', conversationId: id, messages: [{ role: 'user', data: 'Used' }] }])
        else if (use === 'order') await runtime.commitPersistentUnitIntent('plugin-write', [{ key: field('order', 'conversations', 'new'), type: 'set', value: { ids: [id], folders: [] } }])
        else {
            // A chat that is not selected is patched in the store.
            expect(await runtime.activateCharacter('char-a')).toBe(true)
            expect(await patchAccess(runtime).patchConversation({ characterId: 'new', conversationId: id, mutationId: 'patch', messages: [], chatVariables: [{ key: 'mood', value: 'calm' }] }))
                .toMatchObject({ status: 'applied' })
        }
        await save()
        expect(await storedChats()).toEqual([id])
        expect(live().chats).toMatchObject([{ id }])
        expect(saveFailures).toEqual([])
    })

    // What the native store answers once another device archived a character: its summary stays, its chats are gone,
    // and a commit that writes its detail, a row or a field of it or of a chat is refused as a whole.
    const archiveReceives = ({ store, runtime }: Pick<Awaited<ReturnType<typeof receiveRuntime>>, 'store' | 'runtime'>, id = 'char-b') => {
        let archivedFrom = Infinity
        const refused = () => Object.assign(new Error(`Character ${id} is archived`), { code: 'validation' })
        const mask = <T extends PersistentRevisionReader>(reader: T, archived: () => boolean): T => {
            for (const name of ['readCharacter', 'queryConversations', 'readConversation', 'readConversationMetadata', 'readConversationSelection', 'readConversationWindow'] as const) {
                const read = reader[name]?.bind(reader) as ((...input: unknown[]) => Promise<unknown>) | undefined
                if (read) Object.assign(reader, { [name]: async (target: string | { characterId: string }, ...rest: unknown[]) => {
                    const value = await read(target, ...rest)
                    if (!archived() || !value || (typeof target === 'string' ? target : target.characterId) !== id) return value
                    if (name === 'readCharacter') throw refused()
                    return name === 'queryConversations' ? { revision: reader.revision, items: [] } : null
                } })
            }
            const summary = reader.readCharacterSummary.bind(reader)
            reader.readCharacterSummary = async (target) => {
                const value = await summary(target)
                return value && archived() && target === id
                    ? { ...value, conversationCount: 0, archived: { archivedAt: 5, conversationCount: value.conversationCount, messageCount: 2 } } : value
            }
            return reader
        }
        const commit = store.commit.bind(store), acquire = store.acquireRevision.bind(store)
        mask(store as unknown as PersistentRevisionReader, () => archivedFrom < Infinity)
        store.acquireRevision = async (revision) => mask(await acquire(revision), () => revision >= archivedFrom)
        store.commit = async (input) => {
            if (input.expectedRevision < (await store.readRoot()).revision) return commit(input)
            const owners = [input.character, ...(input.characterDetails ?? []), input.replaceCharacter, input.addCharacter].map((value) => value?.chaId)
                .concat((input.conversations ?? []).map((value) => value.characterId))
            if (archivedFrom < Infinity && owners.includes(id)) throw refused()
            if (archivedFrom < Infinity && input.unitMutations?.some(({ key }) => {
                const [kind, owner, chatOwner] = JSON.parse(key)
                return ['character', 'conversation', 'messages'].includes(kind) ? owner === id
                    : (kind === 'exists' && owner === 'conversation' || kind === 'order' && owner === 'conversations') && chatOwner === id
            })) throw refused()
            return commit(input)
        }
        const write = async (archived: boolean, units: PersistentUnitMutation[] = []) => {
            const { revision } = await commit({ expectedRevision: (await store.readRoot()).revision,
                unitMutations: [{ key: JSON.stringify(['character', id, 'archiveMark']), type: 'set', value: archived }, ...units] })
            archivedFrom = archived ? revision : Infinity
            return revision
        }
        const receive = async (archived: boolean, { meanwhile, keys = [], units = [] }: { meanwhile?: () => void; keys?: string[]; units?: PersistentUnitMutation[] } = {}) => {
            store.lwwStageReceive = async () => undefined
            store.lwwFinishReceive = async () => undefined
            store.lwwApplyReceive = async () => {
                meanwhile?.()
                return { revision: await write(archived, units), affectedKeys: [JSON.stringify(['archive', id]), ...units.map(({ key }) => key), ...keys], heldKeys: [], deferredKeys: [] }
            }
            await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), changes: [], progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
        }
        return { write, archive: (options?: Parameters<typeof receive>[1]) => receive(true, options), restore: (options?: Parameters<typeof receive>[1]) => receive(false, options) }
    }

    it.each((['none', 'row', 'held row', 'chat field', 'character field'] as const).flatMap((edit) => [[true, edit], [false, edit]] as const))('closes the open character that another device archived and opens it after its restore (windowed=%s, edit=%s)', async (windowed, edit) => {
        const { store, runtime, saveFailures, atProjection } = await receiveRuntime(windowed, 1)
        const stored = (await store.readConversation('char-b', 'b-chat-1'))!.value
        const { archive, restore } = archiveReceives({ store, runtime })
        const open = () => getDatabase().characters[1]
        const heldRow = edit === 'held row' ? await rowForOpenChat(runtime) : undefined
        const rows = edit === 'row' && windowed ? (await runtime.captureWindowedMessageMutation(runtime.captureSelectedConversationTarget()!, 0, stored.message[0]))! : undefined
        const save = async (username: string) => {
            getDatabase().username = username
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-archive')
            expect((await store.readRoot()).value.username).toBe(username)
        }
        await archive({ meanwhile: () => {
            if (rows) { expect(rows.applyRange(0, 1, [{ ...stored.message[0], data: 'edited' }], 'edit')).toBe(true); rows.release() }
            else if (edit === 'row') runtime.getActiveConversationSession()!.edit(runtime.getActiveConversationSession()!.locate(0)!, { ...stored.message[0], data: 'edited' })
            else if (edit === 'chat field') open().chats[0].note = 'edited'
            else if (edit === 'character field') open().desc = 'edited'
            heldRow?.()
            getDatabase().mainPrompt = 'Typed meanwhile'
            runtime.markPersistentDataDirty(1)
        } })
        expect(atProjection[0]).toEqual({ selected: -1, character: undefined, conversation: undefined })
        expect(runtime.captureSelectedConversationTarget()).toBeNull()
        expect(runtime.getSelectedConversationMode()).toBeNull()
        expect(getDatabase().characters.map((value) => value.chaId)).toEqual(['char-a', 'char-b'])
        expect([isArchivedCharacter(open()), open().chats, getCatalogConversationCount(open())]).toEqual([true, [], 2])
        await save('First')
        await save('Second')
        expect((await store.readRoot()).value.mainPrompt).toBe('Typed meanwhile')
        expect(saveFailures).toEqual([])

        await restore()
        expect([isCatalogCharacterStub(open()), getCatalogConversationCount(open())]).toEqual([true, 2])
        expect(await runtime.activateCharacter('char-b')).toBe(true)
        expect(open().chats.map((value) => value.id)).toEqual(['b-chat-1', 'b-chat-2'])
        open().chats[0].note = 'After the restore'
        await save('Third')
        expect((await store.readConversation('char-b', 'b-chat-1'))!.value).toEqual({ ...stored, note: 'After the restore' })
        expect((await store.readCharacter('char-b'))!.value).not.toHaveProperty('desc', 'edited')
        await archive({ keys: ['["character","char-b","name"]', '["conversation","char-b","b-chat-1","note"]', '["messages","char-b","b-chat-1"]',
            '["exists","conversation","char-b","b-chat-2"]', '["order","conversations","char-b"]'] })
        expect([get(selectedCharID), isArchivedCharacter(open()), open().chats]).toEqual([-1, true, []])
        await save('Fourth')
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('takes a loaded character that is not open out with its unsaved edit when another device archives it (windowed=%s)', async (windowed) => {
        const { store, runtime, saveFailures } = await receiveRuntime(windowed, 1)
        getDatabase().characters[1].chats[0].isStreaming = true
        await runtime.activateCharacter('char-a')
        expect(getDatabase().characters[1].chats).toHaveLength(2)
        const { archive, restore } = archiveReceives({ store, runtime })
        await archive({ meanwhile: () => {
            Object.assign(getDatabase().characters[1], { desc: 'edited' })
            getDatabase().characters[1].chats[1].name = 'edited'
            getDatabase().characters[0].chats[0].note = 'Mine'
            runtime.markPersistentDataDirty(1)
        } })
        expect([get(selectedCharID), isArchivedCharacter(getDatabase().characters[1])]).toEqual([0, true])
        await runtime.flushPendingDataLocally('after-archive')
        expect((await store.readConversation('char-a', 'a-chat'))!.value.note).toBe('Mine')
        await restore()
        expect(await runtime.activateCharacter('char-b')).toBe(true)
        expect(getDatabase().characters[1].chats.map(({ name }) => name)).toEqual(['b-chat-1', 'b-chat-2'])
        await runtime.flushPendingDataLocally('after-restore')
        expect((await store.readCharacter('char-b'))!.value).not.toHaveProperty('desc')
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('ends the reply of a character whose archive a save meets first (windowed=%s)', async (windowed) => {
        const { store, runtime, saveFailures } = await receiveRuntime(windowed, 1)
        const { archive, write } = archiveReceives({ store, runtime })
        const onLost = vi.fn()
        const phase = openGenerationOutputPhase({ characterId: 'char-b', conversationId: 'b-chat-1' }, 'streaming', () => null, () => true, () => undefined as never, onLost)
        onTestFinished(() => phase.close())
        if (!windowed) runtime.getActiveConversationSession()!.append({ role: 'char', data: 'Streamed', chatId: 'reply' })
        await write(true)
        for (const username of ['First', 'Second']) {
            getDatabase().username = username
            runtime.markPersistentDataDirty(1)
            await runtime.flushPendingDataLocally('after-archive')
            expect((await store.readRoot()).value.username).toBe(username)
            expect([get(selectedCharID), isArchivedCharacter(getDatabase().characters[1])]).toEqual([-1, true])
        }
        // The window of a windowed chat is gone with it, which ends the reply without a call.
        if (!windowed) expect(onLost).toHaveBeenCalledOnce()
        await archive()
        expect(isArchivedCharacter(getDatabase().characters[1])).toBe(true)
        expect(saveFailures).toEqual([])
    })
})

describe('detail mutations of a catalog character', () => {
    const character = (chaId: string, extra: Record<string, unknown> = {}) => ({ type: 'character', chaId, name: chaId, chatPage: 0, chatFolders: [], chats: [{ id: `${chaId}-chat`, name: 'Chat', note: '', localLore: [], message: [] }], ...extra })

    async function catalogRuntime(eviction: boolean, resident: readonly string[] = ['live'], live: Record<string, unknown> = {}, pinnedSelection?: string) {
        workingSetResidency.setEvictionAllowed(eviction)
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        initial.characters = [
            character('live', { creatorNotes: 'Live notes', ...live }),
            character('trashed', { trashTime: 123, creatorNotes: 'Trashed notes', image: 'trashed-image' }),
            character('other', { creatorNotes: 'Other notes' }),
        ] as unknown as Database['characters']
        initial.characterOrder = ['live', 'other']
        const store = new IndexedDbPersistentDataStore(`catalog-detail-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        const { revision } = await store.replaceFromDatabase(initial)
        const activeCharacterIds = new Set(resident)
        setDatabaseLite(pinnedSelection
            ? await projectScalableWorkingSetAtRevision(store, revision, { selectedCharacterId: pinnedSelection, activeCharacterIds })
            : projectCompleteScalableWorkingSet(initial, 'live', revision, activeCharacterIds))
        // Bootstrap marks every stub it installs as released.
        for (const value of getDatabase().characters) if (isCatalogCharacterStub(value)) workingSetResidency.markCharacterReleased(value.chaId)
        selectedCharID.set(getDatabase().characters.findIndex(value => value.chaId === (pinnedSelection ?? 'live')))
        const saveFailures: unknown[] = []
        const runtime = createPersistentDataRuntime({
            store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) },
        })
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('catalog-detail-settle')
        for (const value of getDatabase().characters) expect(isCatalogCharacterStub(value)).toBe(!resident.includes(value.chaId))
        return { store, runtime, saveFailures }
    }

    async function receive(store: PersistentDataStore, runtime: Awaited<ReturnType<typeof catalogRuntime>>['runtime'], commit: Omit<WorkingSetCommit, 'expectedRevision'>, affectedKeys: string[]) {
        store.lwwStageReceive = async () => undefined
        store.lwwFinishReceive = async () => undefined
        store.lwwApplyReceive = async () => ({ ...await store.commit({ expectedRevision: runtime.revision, ...commit }), affectedKeys, heldKeys: [], deferredKeys: [] })
        await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), changes: [], progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
    }

    const editOther = (runtime: Awaited<ReturnType<typeof catalogRuntime>>['runtime']) =>
        runtime.mutatePersistentCharacterDetail('other', 'character-removal', ({ root, character }) => {
            removeCharacterIdFromOrder(root, 'other')
            character.trashTime = 456
            character.name = 'Renamed'
            character.image = 'other-image'
            character.creatorNotes = 'Edited notes'
            character.desc = 'Detail only'
        }, { characterOrder: true })

    async function expectEditedCatalogCharacter(store: PersistentDataStore, runtime: Awaited<ReturnType<typeof catalogRuntime>>['runtime'], saveFailures: unknown[]) {
        const edited = getDatabase().characters.find((value) => value.chaId === 'other')!
        expect(edited).toMatchObject({ trashTime: 456, name: 'Renamed', image: 'other-image', creatorNotes: 'Edited notes' })
        expect(edited).not.toHaveProperty('desc')
        expect(isCatalogCharacterStub(edited)).toBe(true)
        expect(getDatabase().characterOrder).toEqual(['live'])
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('after-catalog-edit')
        expect(commit).not.toHaveBeenCalled()
        expect(saveFailures).toEqual([])
    }

    it.each([true, false])('restores a trashed catalog character into the live list (eviction=%s)', async (eviction) => {
        const { store, runtime, saveFailures } = await catalogRuntime(eviction)
        await runtime.mutatePersistentCharacterDetail('trashed', 'character-restore', ({ root, character }) => {
            delete character.trashTime
            appendCharacterIdToOrder(root, 'trashed')
        }, { characterOrder: true })

        const restored = getDatabase().characters.find((value) => value.chaId === 'trashed')!
        expect(restored).not.toHaveProperty('trashTime')
        expect(isCatalogCharacterStub(restored)).toBe(true)
        expect(getDatabase().characterOrder).toEqual(['live', 'other', 'trashed'])
        expect((await store.readCharacter('trashed'))!.value).not.toHaveProperty('trashTime')
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('after-catalog-restore')
        expect(commit).not.toHaveBeenCalled()
        expect(saveFailures).toEqual([])
    })

    it.each([true, false])('publishes catalog fields of a detail edit to a catalog character (eviction=%s)', async (eviction) => {
        const { store, runtime, saveFailures } = await catalogRuntime(eviction)
        await editOther(runtime)

        await expectEditedCatalogCharacter(store, runtime, saveFailures)
    })

    it('renders the messages of the open conversation again for a stored edit of its character or itself, and not of another', async () => {
        const chats = ['live-chat', 'live-other'].map((id) => ({ id, name: 'Chat', note: '', localLore: [], message: [] }))
        const { runtime, saveFailures } = await catalogRuntime(false, ['live'], { chats })
        const row = registerDisplayRow(() => 0)
        const reloads = async () => { await Promise.resolve(); return get(ReloadChatPointer)[0] }
        try {
            const before = await reloads()
            await editOther(runtime)
            expect(await reloads()).toBe(before)
            await runtime.mutatePersistentCharacterDetail('live', 'import-character-regex', ({ character }) => { character.desc = 'Open character edit' })
            const edited = await reloads()
            expect(edited).not.toBe(before)
            // A content import over the open character replaces it whole.
            await runtime.upsertPersistentCompleteCharacter('live', 'native-content-import', (current) => ({ ...current!, desc: 'Imported over the open character' }))
            const imported = await reloads()
            expect(imported).not.toBe(edited)
            // The author's note input writes the conversation in memory, which the next save stores.
            const writeNote = async (index: number, note: string) => {
                const open = getDatabase().characters[get(selectedCharID)]
                writeAuthorNote(getDatabase().authorNotePresets, open.chats[index], note)
                runtime.markPersistentDataDirty(1)
                await runtime.flushPendingDataLocally('author-note')
            }
            await writeNote(1, 'Other conversation note')
            expect(await reloads()).toBe(imported)
            await writeNote(0, 'Open conversation note')
            expect(await reloads()).not.toBe(imported)
            expect((await runtime.store.readConversationMetadata('live', 'live-other'))?.value.conversation.note).toBe('Other conversation note')
            expect(saveFailures).toEqual([])
        } finally {
            row.dispose()
        }
    })

    it('publishes only catalog fields to a released character that kept its baseline', async () => {
        const { store, runtime, saveFailures } = await catalogRuntime(true, ['live', 'other'])
        expect(workingSetResidency.releaseCharacterToCatalog(getDatabase(), 'other')).toBe(true)
        await editOther(runtime)

        await expectEditedCatalogCharacter(store, runtime, saveFailures)
    })

    it.each([false, true])('patches a received trash restore into a catalog character (native=%s)', async native => {
        const { store, runtime, saveFailures } = await catalogRuntime(true)
        const key = '["character","trashed","trashTime"]'
        if (native) {
            const order = ['live', 'other', 'trashed']
            await receiveNativeCommit(store, runtime, {
                unitMutations: [{ key, type: 'delete' }], rootMutations: [{ key: 'characterOrder', type: 'set', value: order }],
            }, [key])
            expect(getDatabase().characterOrder).toEqual(order)
        } else {
            await receive(store, runtime, { unitMutations: [{ key, type: 'delete' }] }, [key])
        }

        expect(getDatabase().characters.find((value) => value.chaId === 'trashed')).not.toHaveProperty('trashTime')
        expect(saveFailures).toEqual([])
    })

    it.each([
        { residency: 'catalog', route: 'staged' }, { residency: 'detail', route: 'staged' },
        { residency: 'catalog', route: 'recovery' }, { residency: 'detail', route: 'recovery' },
        { residency: 'catalog', route: 'native' }, { residency: 'detail', route: 'native' },
    ])('updates the received count without loading the conversation list for a $residency character (route=$route)', async ({ residency, route }) => {
        const catalog = residency === 'catalog'
        const { store, runtime, saveFailures } = catalog
            ? await catalogRuntime(true, ['live'], { chatFolders: undefined })
            : await catalogRuntime(true, ['live', 'other'], {}, 'other')
        if (catalog) expect(await runtime.activateCharacter('other')).toBe(true)
        if (route === 'recovery') onTestFinished(registerGeneratingConversation({ characterId: 'live', conversationId: 'live-chat' }))
        const apply = async (commit: Omit<WorkingSetCommit, 'expectedRevision'>, keys: string[]) => {
            if (route === 'staged') return receive(store, runtime, commit, keys)
            if (route === 'native') return receiveNativeCommit(store, runtime, commit, keys)
            // The app core lost the list of what the receive changed.
            installNativeReceive(store, nativeReceiveIpc({
                revision: async () => (await store.readRoot()).revision, outcome: () => 'superseded',
                apply: async () => ({ ...await store.commit({ expectedRevision: runtime.revision, ...commit }), affectedKeys: [], heldKeys: [], deferredKeys: [] }),
            }))
            await runtime.drainLwwDeferred()
        }
        const unselected = () => getDatabase().characters.find((value) => value.chaId === 'live')!
        expect(isCatalogCharacterStub(unselected())).toBe(catalog)
        expect(unselected().chats).toEqual([])
        let displayedCount: number | undefined
        onTestFinished(toStore(() => getCatalogConversationCount(unselected())).subscribe(count => { displayedCount = count }))
        expect(displayedCount).toBe(1)
        const folders = [{ id: 'folder', name: 'Folder', folded: false }]
        await apply({
            conversations: [{ type: 'replace-range', characterId: 'live', conversationId: 'live-chat-2', start: 0, deleteCount: 0, messages: [],
                conversation: { id: 'live-chat-2', name: 'Second', note: '', localLore: [] } as unknown as Omit<Database['characters'][number]['chats'][number], 'message'>, configuredIndex: 1 }],
            unitMutations: [{ key: '["order","conversations","live"]', type: 'set', value: { ids: ['live-chat', 'live-chat-2'], folders } }],
        }, ['["exists","conversation","live","live-chat-2"]', '["order","conversations","live"]'])

        expect((await store.readCharacter('live'))!.value.chatFolders).toEqual(folders)
        expect(await store.readConversationMetadata('live', 'live-chat-2')).not.toBeNull()
        expect(isCatalogCharacterStub(unselected())).toBe(catalog)
        if (catalog) expect(unselected()).not.toHaveProperty('chatFolders')
        else expect(unselected().chatFolders).toEqual(folders)
        flushSync()
        expect(displayedCount).toBe(2)
        expect(unselected().chats).toEqual([])
        const key = '["exists","conversation","live","live-chat-2"]'
        await apply({ unitMutations: [{ key, type: 'delete' }] }, [key])
        flushSync()
        expect(displayedCount).toBe(1)
        expect(unselected().chats).toEqual([])
        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('after-unselected-receive')
        expect(commit).not.toHaveBeenCalled()
        expect(saveFailures).toEqual([])
    })

    it.each(['released', 'added'])('keeps no baseline for a character %s to the catalog', async (route) => {
        const { runtime } = await catalogRuntime(true)
        if (route === 'released') {
            expect(await runtime.activateCharacter('other')).toBe(true)
            expect(isCatalogCharacterStub(getDatabase().characters.find((value) => value.chaId === 'live')!)).toBe(true)
        } else {
            await runtime.upsertPersistentCompleteCharacter('added', 'add-catalog-character', () => character('added', { creatorNotes: 'Added notes' }) as unknown as Database['characters'][number])
            expect(isCatalogCharacterStub(getDatabase().characters.find((value) => value.chaId === 'added')!)).toBe(true)
        }
        const materialized = vi.spyOn(SaveCoordinator.prototype, 'captureMaterializedBaseline')
        try {
            await runtime.mutatePersistentCharacterDetail('trashed', 'character-restore', ({ root, character }) => {
                delete character.trashTime
                appendCharacterIdToOrder(root, 'trashed')
            }, { characterOrder: true })

            expect(materialized).toHaveBeenCalled()
            const resident = getDatabase().characters.filter((value) => !isCatalogCharacterStub(value)).map((value) => value.chaId)
            expect(materialized.mock.results.at(-1)!.value.map((value: Database['characters'][number]) => value.chaId)).toEqual(resident)
        } finally {
            materialized.mockRestore()
        }
    })
})

describe('preset list operations', () => {
    it.each([true, false])('stores whole presets added, copied, renamed and removed in place (catalog=%s)', async (catalog) => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'first-preset'
        initial.botPresets[0].name = 'First'
        initial.botPresets[0].currentPluginProvider = 'removed-plugin'
        initial.currentPluginProvider = 'removed-plugin'
        initial.personas[0].id = 'persona'
        const store = new IndexedDbPersistentDataStore(`preset-list-${catalog}-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(catalog ? projectCompleteScalableWorkingSet(initial, null, revision, new Set()) : structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        const stored = async () => (await store.queryPresets()).items.sort((a, b) => a.configuredIndex - b.configuredIndex).map((item) => item.name)
        const live = () => getDatabase().botPresets.map((value) => value.name)

        expect(await controller.addPreset({...structuredClone(initial.botPresets[0]), name: 'Added'})).toBe(1)
        expect(await stored()).toEqual(['First', 'Added'])
        expect(live()).toEqual(['First', 'Added'])
        expect(await controller.copyPreset(1)).toBe(2)
        expect(await stored()).toEqual(['First', 'Added', 'Added Copy'])
        expect(live()).toEqual(['First', 'Added', 'Added Copy'])
        await controller.renamePreset(2, 'Renamed')
        expect(await stored()).toEqual(['First', 'Added', 'Renamed'])
        expect(live()).toEqual(['First', 'Added', 'Renamed'])
        await controller.removePreset(1)
        expect(await stored()).toEqual(['First', 'Renamed'])
        expect(live()).toEqual(['First', 'Renamed'])
        expect(getDatabase().botPresetsId).toBe(0)
        const ids = (await store.queryPresets()).items.map((item) => item.id)
        expect(new Set(ids).size).toBe(2)
        expect(ids).toContain('first-preset')

        // A removed plugin provider leaves every stored body, also those behind catalog stubs.
        await controller.clearPluginProvider(['removed-plugin'])
        const providers = await Promise.all(ids.map(async (id) => (await store.readPreset(id))!.value.currentPluginProvider))
        expect(providers).toEqual(['', ''])
        expect(getDatabase().currentPluginProvider).toBe('')

        const commit = vi.spyOn(store, 'commit')
        await runtime.flushPendingDataLocally('after-preset-list-operations')
        expect(commit).not.toHaveBeenCalled()

        await controller.removePreset(1)
        await expect(controller.removePreset(0)).rejects.toBeInstanceOf(LastPresetRemovalError)
        expect((await store.queryPresets()).items.map(item => item.id)).toEqual(['first-preset'])
        expect((await store.readRoot()).value.botPresetsId).toBe('first-preset')
    })

    it.each([true, false])('changes only the selection in a bound conversation (catalog=%s)', async (catalog) => {
        const initial = normalizeDatabaseDefaults({} as Database)
        Object.assign(initial.botPresets[0], { id: 'preset-a', name: 'A', mainPrompt: 'Prompt A' })
        for (const id of ['b', 'c']) {
            initial.botPresets.push({ ...structuredClone(initial.botPresets[0]), id: `preset-${id}`, name: id.toUpperCase(), mainPrompt: `Prompt ${id.toUpperCase()}` })
        }
        initial.mainPrompt = 'Prompt A'
        initial.personas[0].id = 'persona'
        initial.characters = [{ type: 'character', chaId: 'character', name: 'Character', chatPage: 0, chatFolders: [],
            chats: [{ id: 'chat', name: 'Chat', note: '', localLore: [], message: [], promptPresetId: 'preset-b' }] }] as unknown as Database['characters']
        initial.doNotChangeFallbackModels = true
        initial.fallbackModels.model = ['protected']
        if (catalog) {
            const mainPrompt = 'x'.repeat(64 * 1024)
            for (let i = 0; i < 132; i++) initial.botPresets.push({ ...initial.botPresets[0], id: `other-${i}`, name: `Other ${i}`, mainPrompt })
        }
        const indexedDB = new IDBFactory()
        const connect = () => new IndexedDbPersistentDataStore('preset-bound-selection', indexedDB, IDBKeyRange)
        const store = connect()
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(catalog ? projectCompleteScalableWorkingSet(initial, 'character', revision, new Set(['character'])) : structuredClone(initial))
        selectedCharID.set(0)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        const presetReads = vi.spyOn(store, 'readPreset')
        // The chat lifecycle reads a bound catalog stub through the runtime this test does not install.
        await carryPresetBinding('preset-b', runtime)
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        const storedPrompts = async () => Promise.all(['a', 'b', 'c'].map(async (id) => (await store.readPreset(`preset-${id}`))!.value.mainPrompt))

        await controller.changeToPreset(1)
        expect(getDatabase().botPresetsId).toBe(1)
        await controller.changeToPreset(2)
        expect(getDatabase().botPresetsId).toBe(2)
        expect((await store.readRoot()).value.botPresetsId).toBe('preset-c')
        expect(getEffectivePresetId()).toBe('preset-b')
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        expect(await storedPrompts()).toEqual(['Prompt A', 'Prompt B', 'Prompt C'])

        // The settings window edits the selection, which saves like any other edit.
        const dispose = observePersistentSaveChanges({
            readDatabase: getDatabase, readSelectedCharacter: () => null,
            markDirty: (bytes) => runtime.markPersistentDataDirty(bytes),
        })
        settingsOpen.set(true)
        try {
            flushSync()
            // Installing the observer marks the data dirty once.
            await runtime.flushPendingDataLocally('observer-installed')
            expect(presetEditorDBState.db.mainPrompt).toBe('Prompt C')
            presetEditorDBState.db.mainPrompt = 'Edited C'
            flushSync()
            await vi.waitFor(async () => expect(await storedPrompts()).toEqual(['Prompt A', 'Prompt B', 'Edited C']), { timeout: 3000 })
        } finally {
            settingsOpen.set(false)
            dispose()
        }
        expect(getDatabase().mainPrompt).toBe('Prompt B')
        expect(getDatabase().fallbackModels.model).toEqual(['protected'])
        if (catalog) {
            const catalogPresets = getDatabase().botPresets
            expect(['preset-b', 'preset-c'].every(id => isCatalogPresetLoaded(catalogPresets, id))).toBe(true)
            expect(catalogPresets.slice(3).every(preset => !isCatalogPresetLoaded(catalogPresets, preset.id!) && preset.mainPrompt === undefined)).toBe(true)
            expect(presetReads.mock.calls.some(([id]) => id.startsWith('other-'))).toBe(false)
        }
        const reopened = connect()
        await reopened.open()
        expect((await reopened.readRoot()).value.botPresetsId).toBe('preset-c')
        expect((await reopened.readConversation('character', 'chat'))?.value.promptPresetId).toBe('preset-b')
        expect((await reopened.readPreset('preset-c'))?.value.mainPrompt).toBe('Edited C')
        if (catalog) expect((await reopened.readPreset('other-131'))?.value.mainPrompt).toHaveLength(64 * 1024)
    })

    it('applies selections called back to back in the order they were called', async () => {
        const initial = normalizeDatabaseDefaults({} as Database)
        Object.assign(initial.botPresets[0], { id: 'preset-a', name: 'A', mainPrompt: 'Prompt A' })
        initial.botPresets.push({ ...structuredClone(initial.botPresets[0]), id: 'preset-b', name: 'B', mainPrompt: 'Prompt B' })
        initial.mainPrompt = 'Prompt A'
        initial.personas[0].id = 'persona'
        const store = new IndexedDbPersistentDataStore(`preset-selection-order-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabaseLite(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })

        // Two number hotkeys pressed quickly: the second selection comes while the first is still saving.
        await Promise.all([controller.changeToPreset(1), controller.changeToPreset(0)])

        expect(getDatabase().botPresetsId).toBe(0)
        expect(getDatabase().mainPrompt).toBe('Prompt A')
        expect((await store.readRoot()).value.botPresetsId).toBe('preset-a')
    })

    async function presetLibrary() {
        const initial = normalizeDatabaseDefaults({} as Database)
        const preset = initial.botPresets[0]
        initial.botPresets = ['a', 'b', 'c', 'd'].map((id) => ({ ...structuredClone(preset), id: `preset-${id}`, name: id.toUpperCase(), mainPrompt: `Prompt ${id.toUpperCase()}` }))
        initial.botPresetsId = 1
        initial.mainPrompt = 'Prompt B'
        initial.personas[0].id = 'persona'
        const store = new IndexedDbPersistentDataStore(`preset-library-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(projectCompleteScalableWorkingSet(initial, null, revision, new Set()))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const stored = async () => Promise.all((await store.queryPresets()).items.sort((a, b) => a.configuredIndex - b.configuredIndex)
            .map(async (item) => { const body = (await store.readPreset(item.id))!.value; return `${body.name}: ${body.mainPrompt}` }))
        return {store, runtime, stored}
    }

    it('reads only the stored presets an operation uses', async () => {
        const {store, runtime, stored} = await presetLibrary()
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        const library = ['preset-a', 'preset-b', 'preset-c', 'preset-d']
        const readPreset = vi.spyOn(store, 'readPreset')
        const bodiesRead = async (operation: () => Promise<unknown>) => {
            readPreset.mockClear()
            await operation()
            return library.filter((id) => readPreset.mock.calls.some(([read]) => read === id))
        }

        // Each operation also saves the applied preset, B until the selection changes.
        expect(await bodiesRead(() => controller.renamePreset(3, 'Renamed'))).toEqual(['preset-b', 'preset-d'])
        expect(await bodiesRead(() => controller.movePreset(3, 0))).toEqual(['preset-b'])
        expect(await bodiesRead(() => controller.copyPreset(3))).toEqual(['preset-b', 'preset-c'])
        expect(await bodiesRead(() => controller.updatePresetById('preset-c', (preset) => { preset.temperature = 7 }))).toEqual(['preset-b', 'preset-c'])
        expect(await bodiesRead(() => controller.addPresetFrom('preset-a', (preset) => { preset.name = 'From A' }))).toEqual(['preset-a', 'preset-b'])
        expect(await bodiesRead(() => controller.changeToPreset(0))).toEqual(['preset-b', 'preset-d'])
        expect(getDatabase().mainPrompt).toBe('Prompt D')
        // Removing the selection applies the preset that becomes the first one.
        expect(await bodiesRead(() => controller.removePreset(0))).toEqual(['preset-a', 'preset-d'])
        expect(getDatabase().mainPrompt).toBe('Prompt A')
        const prepared = { ...getDatabase().botPresets[0], id: 'prepared', name: 'Prepared', mainPrompt: 'Native' }
        expect(await bodiesRead(() => controller.appendPreparedPreset(prepared))).toEqual(['preset-a'])
        await expect(controller.appendPreparedPreset({ ...prepared, id: 'preset-c' })).rejects.toThrow('already exists')
        readPreset.mockRestore()
        expect((await store.readPreset('prepared'))!.value.mainPrompt).toBe('Native')

        expect(await stored()).toEqual(['A: Prompt A', 'B: Prompt B', 'C: Prompt C', 'C Copy: Prompt C', 'From A: Prompt A', 'Prepared: Native'])
        expect((await store.readPreset('preset-c'))!.value.temperature).toBe(7)
        expect((await store.readRoot()).value.botPresetsId).toBe('preset-a')
        expect(getDatabase().botPresets.map((value) => value.name)).toEqual(['A', 'B', 'C', 'C Copy', 'From A', 'Prepared'])
    })

    it('runs a preset change again on every stored preset when it reaches one outside its scope', async () => {
        const {store, runtime, stored} = await presetLibrary()
        await runtime.mutatePersistentPresets('edit-outside-scope', (state) => {
            state.presets[0].mainPrompt = 'Edited A'
            state.presets[2].mainPrompt = 'Edited C'
        }, () => ['preset-a'])
        expect(await stored()).toEqual(['A: Edited A', 'B: Prompt B', 'C: Edited C', 'D: Prompt D'])
        expect((await store.queryPresets()).items).toHaveLength(4)
    })
})

async function receiveCommit(store: PersistentDataStore, runtime: ReturnType<typeof createPersistentDataRuntime>,
    commit: Omit<WorkingSetCommit, 'expectedRevision'>, affectedKeys: string[], whileApplying?: () => void) {
    store.lwwStageReceive = async () => undefined
    store.lwwFinishReceive = async () => undefined
    store.lwwApplyReceive = async () => {
        whileApplying?.()
        return { ...await store.commit({ expectedRevision: runtime.revision, ...commit }), affectedKeys, heldKeys: [], deferredKeys: [] }
    }
    await runtime.applyLwwReceive({ bindingAuthority: '1', requestId: crypto.randomUUID(), changes: [], progress: { kind: 'server', cursor: '1' }, admittedTimeUpperMs: '100' })
}

/** A receive the page stages, and one the native store keeps by page. */
const receiveRoutes = { staged: receiveCommit, stored: receiveNativeCommit }
const receiveRouteNames = ['staged', 'stored'] as const

describe('received record deletions', () => {
    async function recordRuntime() {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas = [{...initial.personas[0], id: 'persona-keep', name: 'Keep'}, {...initial.personas[0], id: 'persona-gone', name: 'Gone'}]
        initial.selectedPersona = 0
        initial.modules = [{id: 'module-keep', name: 'Keep', description: ''}, {id: 'module-gone', name: 'Gone', description: ''}]
        initial.loadouts = [{id: 'loadout-keep', name: 'Keep'}, {id: 'loadout-gone', name: 'Gone'}] as unknown as Database['loadouts']
        initial.customModels = [{id: 'model-keep', name: 'Keep'}, {id: 'model-gone', name: 'Gone'}] as unknown as Database['customModels']
        const store = new IndexedDbPersistentDataStore(`record-deletions-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const saveFailures: unknown[] = []
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) }})
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('record-deletions-settle')
        return {store, runtime, saveFailures}
    }

    it.each([
        ['modules', 'modules', 'module'], ['loadouts', 'loadouts', 'loadout'], ['customModels', 'customModels', 'model'], ['personas', 'persona', 'persona'],
    ].flatMap(([collection, kind, prefix]) => [false, true].map((edited) => ({collection, kind, prefix, edited}))) as {
        collection: 'modules' | 'loadouts' | 'customModels' | 'personas', kind: string, prefix: string, edited: boolean,
    }[])('removes a $collection record deleted on another device from the working set (edited during receive=$edited)', async ({collection, kind, prefix, edited}) => {
        const {store, runtime, saveFailures} = await recordRuntime()
        const records = () => getDatabase()[collection] as unknown as {id: string, name: string}[]
        const keys = [JSON.stringify(['exists', kind, `${prefix}-gone`]), JSON.stringify(['order', collection])]
        await receiveCommit(store, runtime, {unitMutations: [{key: keys[0], type: 'delete'}, {key: keys[1], type: 'set', value: [`${prefix}-keep`]}]}, keys,
            edited ? () => { records().find((value) => value.id === `${prefix}-gone`)!.name = 'Edited here' } : undefined)

        expect(records().map((value) => value.id)).toEqual([`${prefix}-keep`])
        const commit = vi.spyOn(store, 'commit')
        records()[0].name = 'Later edit'
        await runtime.flushPendingDataLocally('after-received-record-deletion')
        expect(commit).toHaveBeenCalledOnce()
        expect(JSON.stringify(commit.mock.calls[0][0])).not.toContain(`${prefix}-gone`)
        expect(saveFailures).toEqual([])
    })
})

describe('received persona replacement', () => {
    const persona = (id: string, name: string) => ({id, name, icon: '', personaPrompt: `${name} prompt`, note: '', largePortrait: false})
    async function personaRuntime(empty = false) {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas = empty ? [] : [persona('persona-b-old', 'Old B'), persona('persona-d-old', 'Old D')]
        initial.selectedPersona = 1
        const store = new IndexedDbPersistentDataStore(`received-persona-replacement-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const saveFailures: unknown[] = []
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) }})
        await runtime.initializeActiveWorkingSet(getDatabase())
        if (!empty) {
            getDatabase().classicMaxWidth = true
            await runtime.flushPendingDataLocally('received-persona-replacement-settle')
        }
        return {store, runtime, saveFailures}
    }
    const selected = () => getDatabase().personas[getDatabase().selectedPersona]
    async function savedMutations(store: PersistentDataStore, runtime: ReturnType<typeof createPersistentDataRuntime>) {
        const commit = vi.spyOn(store, 'commit')
        getDatabase().classicMaxWidth = !getDatabase().classicMaxWidth
        await runtime.flushPendingDataLocally('after-received-personas')
        const mutations = commit.mock.calls.flatMap(([input]) => [...input.rootMutations ?? [], ...input.unitMutations ?? []])
        commit.mockRestore()
        return mutations
    }

    it.each(['startup', 'replacement', 'activation'])('saves an editable new persona for an empty list on %s', async (path) => {
        const {store, runtime, saveFailures} = await personaRuntime(path === 'startup')
        if (path !== 'startup') {
            const empty = normalizeDatabaseDefaults({} as Database)
            empty.botPresets[0].id = 'preset'
            empty.personas = []
            if (path === 'replacement') {
                await runtime.replacePersistentDatabase(empty, 'restore')
            } else {
                await runtime.withPausedPersistentWrites('activate', async token => {
                    const guard = runtime.beginActivatedLibraryGuard(token)
                    await store.replaceFromDatabase(empty, token.revision)
                    await runtime.refreshActivatedLibraryUnderPause(token)
                    guard.complete()
                })
            }
        }
        expect(getDatabase().personas).toHaveLength(1)
        const id = selected().id
        expect(id).toBeTruthy()
        expect(getDatabase()).toMatchObject({selectedPersona: 0, username: 'New Persona', userIcon: '', userNote: '', personaPrompt: ''})
        await vi.waitFor(async () => expect((await store.readRoot()).value.selectedPersona).toBe(id), {timeout: 3000})
        getDatabase().username = 'Renamed'
        await runtime.flushPendingDataLocally('edit-default-persona')
        const saved = (await store.readRoot()).value
        expect(saved.selectedPersona).toBe(id)
        expect(saved.personas).toEqual([expect.objectContaining({id, name: 'Renamed'})])
        const refreshed = await runtime.refreshActiveWorkingSetFromStore(runtime.revision)
        expect(refreshed.projection).toBe('applied')
        expect(getDatabase().personas).toEqual(saved.personas)
        expect(selected()).toMatchObject({id, name: 'Renamed'})
        expect(saveFailures).toEqual([])
    })

    it('keeps a live persona selected and writes no selection while a replacement arrives in key-ordered receives', async () => {
        const {store, runtime, saveFailures} = await personaRuntime()
        const added = [persona('persona-c-new', 'New C'), persona('persona-a-new', 'New A')]
        const noSelectionWrite = async () => expect((await savedMutations(store, runtime)).map((value) => value.key)).toEqual(['classicMaxWidth'])
        // Units page in key order, so a replacement's membership units arrive in
        // an earlier receive than the fields and the selection.
        const membership = ['persona-a-new', 'persona-b-old', 'persona-c-new', 'persona-d-old'].map((id) => JSON.stringify(['exists', 'persona', id]))
        await receiveCommit(store, runtime, {unitMutations: membership.map((key) => key.includes('-old')
            ? {key, type: 'delete' as const} : {key, type: 'set' as const, value: true})}, membership)
        expect(getDatabase().personas.map((value) => value.id).sort()).toEqual(['persona-a-new', 'persona-c-new'])
        expect(selected()).toBeDefined()
        await noSelectionWrite()

        const fields = added.flatMap((value) => Object.entries(value).filter(([field]) => field !== 'id')
            .map(([field, fieldValue]) => ({key: JSON.stringify(['persona', value.id, field]), type: 'set' as const, value: fieldValue})))
        const order = {key: JSON.stringify(['order', 'personas']), type: 'set' as const, value: added.map((value) => value.id)}
        await receiveCommit(store, runtime, {unitMutations: [...fields, order]}, [order.key, ...fields.map((value) => value.key)].sort())
        expect(getDatabase().personas).toEqual(added)
        expect(added).toContainEqual(selected())
        await noSelectionWrite()

        const selection = {key: JSON.stringify(['root', 'selectedPersona']), type: 'set' as const, value: 'persona-a-new'}
        await receiveCommit(store, runtime, {unitMutations: [selection]}, [selection.key])
        expect(selected()).toEqual(added[1])
        expect(getDatabase().username).toBe('New A')
        await noSelectionWrite()
        expect((await store.readRoot()).value.selectedPersona).toBe('persona-a-new')
        expect(saveFailures).toEqual([])
    })

    it.each(receiveRouteNames)('does not write back a fallback for a received selection naming a persona this device does not hold (%s receive)', async (route) => {
        const {store, runtime, saveFailures} = await personaRuntime()
        const selection = {key: JSON.stringify(['root', 'selectedPersona']), type: 'set' as const, value: 'persona-elsewhere'}
        await receiveRoutes[route](store, runtime, {unitMutations: [selection]}, [selection.key])
        expect(selected()).toBeDefined()
        const mutations = await savedMutations(store, runtime)
        expect(mutations.map((value) => value.key)).toEqual(['classicMaxWidth'])
        expect((await store.readRoot()).value.selectedPersona).toBe('persona-elsewhere')
        expect(saveFailures).toEqual([])
    })

    it('does not write back an index for a received selection after every persona was removed', async () => {
        const {store, runtime, saveFailures} = await personaRuntime()
        const membership = ['persona-b-old', 'persona-d-old'].map((id) => JSON.stringify(['exists', 'persona', id]))
        await receiveCommit(store, runtime, {unitMutations: membership.map((key) => ({key, type: 'delete' as const}))}, membership)
        expect(getDatabase().personas).toHaveLength(1)
        const replacement = selected()
        expect(replacement.id).toBeTruthy()
        expect(['persona-b-old', 'persona-d-old']).not.toContain(replacement.id)
        expect(replacement).toMatchObject({name: 'New Persona', personaPrompt: '', icon: '', note: '', largePortrait: false})
        const selection = {key: JSON.stringify(['root', 'selectedPersona']), type: 'set' as const, value: 'persona-elsewhere'}
        await receiveCommit(store, runtime, {unitMutations: [selection]}, [selection.key])
        expect(selected()).toEqual(replacement)
        expect((await store.readRoot()).value.personas).toEqual([replacement])
        const mutations = await savedMutations(store, runtime)
        expect(mutations.map((value) => value.key)).toEqual(['classicMaxWidth'])
        expect((await store.readRoot()).value.selectedPersona).toBe('persona-elsewhere')

        const incoming = persona('persona-elsewhere', 'Arrived later')
        const units = [
            {key: JSON.stringify(['exists', 'persona', incoming.id]), type: 'set' as const, value: true},
            ...Object.entries(incoming).filter(([key]) => key !== 'id').map(([key, value]) => ({
                key: JSON.stringify(['persona', incoming.id, key]), type: 'set' as const, value,
            })),
        ]
        await receiveCommit(store, runtime, {unitMutations: units}, units.map(unit => unit.key))
        expect(getDatabase().personas).toContainEqual(incoming)
        expect((await store.readRoot()).value.personas).toContainEqual(incoming)
        expect(saveFailures).toEqual([])
    })
})

describe('received preset selection', () => {
    // A preset left bound would stay loaded in the next test's working set.
    afterEach(() => applyConversationPresetBinding(getDatabase(), undefined))
    async function presetRuntime(catalog: boolean) {
        const initial = normalizeDatabaseDefaults({} as Database)
        const preset = initial.botPresets[0]
        initial.botPresets = ['A', 'B', 'C'].map((name) => ({...structuredClone(preset), id: `preset-${name.toLowerCase()}`, name, mainPrompt: `Prompt ${name}`}))
        initial.botPresetsId = 1
        initial.personas[0].id = 'persona'
        const store = new IndexedDbPersistentDataStore(`received-preset-selection-${catalog}-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabaseLite(catalog ? projectCompleteScalableWorkingSet(initial, null, revision) : structuredClone(initial))
        selectedCharID.set(-1)
        const saveFailures: unknown[] = []
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            prepareRoot: (root) => preparePersistentRootForWorkingSet(root), onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) }})
        await runtime.initializeActiveWorkingSet(getDatabase())
        getDatabase().classicMaxWidth = true
        await runtime.flushPendingDataLocally('received-preset-selection-settle')
        return {store, runtime, saveFailures}
    }
    async function savedMutations(store: PersistentDataStore, runtime: ReturnType<typeof createPersistentDataRuntime>) {
        const commit = vi.spyOn(store, 'commit')
        getDatabase().classicMaxWidth = !getDatabase().classicMaxWidth
        await runtime.flushPendingDataLocally('after-received-preset-selection')
        const mutations = commit.mock.calls.flatMap(([input]) => [...input.rootMutations ?? [], ...input.unitMutations ?? []])
        commit.mockRestore()
        return mutations
    }

    it('refreshes an inactive preset catalog after a lost receive response without loading its body', async () => {
        const { store, runtime, saveFailures } = await presetRuntime(true)
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async revision => {
            const lease = await acquire(revision)
            const read = lease.readPreset.bind(lease)
            lease.readPreset = async id => {
                if (id === 'preset-a') throw new Error('Inactive preset body must stay unloaded')
                return read(id)
            }
            return lease
        })
        const answer = installSilentAfterAdvance(store, async () => {
            const committed = await store.commit({ expectedRevision: runtime.revision, rootMutations: [{ type: 'set', key: 'username', value: 'Received username' }] })
            return { ...committed, affectedKeys: ['["root","username"]'], heldKeys: [], deferredKeys: [] }
        })
        await expect(runtime.applyStoredLwwReceive({ bindingAuthority: '1', requestId: 'preset-catalog-recovery', incomingKeys: ['["root","username"]'] })).rejects.toThrow('No answer from the app core')
        answer()
        await store.commit({ expectedRevision: (await store.readRoot()).revision, unitMutations: [
            { type: 'set', key: '["preset","preset-a","name"]', value: 'Later native name' },
            { type: 'set', key: '["preset","preset-a","image"]', value: 'assets/synthetic-preset.png' },
        ] })
        await expect(runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        expect(getDatabase().botPresets.find(value => value.id === 'preset-a')).toMatchObject({ name: 'Later native name', image: 'assets/synthetic-preset.png' })
        expect(getDatabase().botPresets[getDatabase().botPresetsId].id).toBe('preset-b')
        expect(isCatalogPresetWorkingSet(getDatabase().botPresets)).toBe(true)
        await runtime.flushPendingDataLocally('after-preset-catalog-recovery')
        expect(saveFailures).toEqual([])
    })

    it.each([
        [false, 'staged receive', 'preset-elsewhere', false], [true, 'staged receive', 'preset-elsewhere', false], [true, 'refresh', 'preset-elsewhere', false],
        [false, 'stored receive', 'preset-elsewhere', false], [true, 'stored receive', 'preset-elsewhere', false],
        [true, 'staged receive', 'preset-elsewhere', true], [true, 'staged receive', undefined, false], [true, 'staged receive', 2, false], [true, 'staged receive', 0, true],
    ] as const)('selects the stored body of a received selection without saving it back (catalog=%s, %s, selection=%s, reorder=%s)', async (catalog, route, received, reorder) => {
        const {store, runtime, saveFailures} = await presetRuntime(catalog)
        const selectionKey = JSON.stringify(['root', 'botPresetsId'])
        const unitMutations: PersistentUnitMutation[] = [received === undefined ? {key: selectionKey, type: 'delete'} : {key: selectionKey, type: 'set', value: received}]
        // The first preset after the receive is a summary on this device.
        if (reorder) unitMutations.push({key: JSON.stringify(['order', 'presets']), type: 'set', value: ['preset-c', 'preset-a', 'preset-b']})
        // An index names the preset at that position after the receive; any other selection this device cannot resolve falls back to the first.
        const fallback = (reorder ? ['C', 'A', 'B'] : ['A', 'B', 'C'])[typeof received === 'number' ? received : 0]
        if (route === 'refresh') {
            const {revision} = await store.commit({expectedRevision: runtime.revision, unitMutations})
            const fence = await runtime.acquireCommittedWorkingSetRefreshFence()
            try {
                await expect(fence.refreshCommittedWorkingSet(revision)).resolves.toMatchObject({projection: 'applied'})
            } finally {
                fence.release()
            }
        } else await (route === 'stored receive' ? receiveNativeCommit : receiveCommit)(store, runtime, {unitMutations}, unitMutations.map((value) => value.key))
        expect(getDatabase().botPresets[getDatabase().botPresetsId]).toMatchObject({name: fallback, mainPrompt: `Prompt ${fallback}`})
        expect(getDatabase().mainPrompt).toBe(`Prompt ${fallback}`)
        const mutations = await savedMutations(store, runtime)
        expect(mutations.map((value) => value.key)).toEqual(['classicMaxWidth'])
        expect((await store.readRoot()).value.botPresetsId).toBe(received)
        expect(saveFailures).toEqual([])
    })

    it.each([false, true])('stores a local selection made after an unresolved received selection (catalog=%s)', async (catalog) => {
        const {store, runtime, saveFailures} = await presetRuntime(catalog)
        const selection = {key: JSON.stringify(['root', 'botPresetsId']), type: 'set' as const, value: 'preset-elsewhere'}
        await receiveCommit(store, runtime, {unitMutations: [selection]}, [selection.key])
        getDatabase().botPresetsId = getDatabase().botPresets.findIndex((value) => value.id === 'preset-b')
        runtime.markPersistentDataDirty(1)
        await runtime.flushPendingDataLocally('after-local-preset-selection')
        expect((await store.readRoot()).value.botPresetsId).toBe('preset-b')
        expect(saveFailures).toEqual([])
    })

    it.each([false, true])('stores no default for a field a preset lacks when it is selected and left (catalog=%s)', async (catalog) => {
        const {store, runtime, saveFailures} = await presetRuntime(catalog)
        const exists = {key: JSON.stringify(['exists', 'preset', 'preset-new']), type: 'set' as const, value: true}
        const name = {key: JSON.stringify(['preset', 'preset-new', 'name']), type: 'set' as const, value: 'Received'}
        await receiveCommit(store, runtime, {unitMutations: [exists, name]}, [exists.key, name.key])
        const received = (await store.readPreset('preset-new'))!.value
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        await controller.changeToPreset(3)
        expect(getEffectivePresetId()).toBe('preset-new')
        expect(getDatabase().mainPrompt).toBe(normalizeDatabaseDefaults({} as Database).mainPrompt)
        await savedMutations(store, runtime)
        await controller.changeToPreset(0)
        await savedMutations(store, runtime)
        expect(getEffectivePresetId()).toBe('preset-a')
        expect((await store.readPreset('preset-new'))!.value).toEqual(received)
        expect(saveFailures).toEqual([])
    })

    it('binds the stored body of a catalog stub that received a field and saves it whole', async () => {
        const {store, runtime, saveFailures} = await presetRuntime(true)
        const temperature = {key: JSON.stringify(['preset', 'preset-a', 'temperature']), type: 'set' as const, value: 3}
        await receiveCommit(store, runtime, {unitMutations: [temperature]}, [temperature.key])
        await carryPresetBinding('preset-a', runtime)
        expect(getEffectivePresetId()).toBe('preset-a')
        expect(getDatabase().mainPrompt).toBe('Prompt A')
        expect(getDatabase().temperature).toBe(3)
        // Reading the body is no edit of the preset.
        expect((await savedMutations(store, runtime)).filter((value) => value.key.startsWith('["preset",'))).toEqual([])
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        await controller.saveCurrentPreset()
        expect((await store.readPreset('preset-a'))!.value).toMatchObject({mainPrompt: 'Prompt A', temperature: 3})
        expect(saveFailures).toEqual([])
    })

    it.each([[false, 'preset-c'], [true, 'preset-b']] as const)('keeps a preset a request applied while a refresh released its revision unless it removed it (removed=%s)', async (removed, applied) => {
        const {store, runtime, saveFailures} = await presetRuntime(true)
        // C holds what the selection B holds, so applying it leaves the captured root as it was.
        const copy = {key: JSON.stringify(['preset', 'preset-c', 'mainPrompt']), type: 'set' as const, value: 'Prompt B'}
        await receiveCommit(store, runtime, {unitMutations: [copy]}, [copy.key])
        // C is loaded on this device but applied nowhere when the refresh reads the presets.
        await carryPresetOverride('preset-c', runtime)
        setEffectivePresetOverride(null)
        const temperature = {key: JSON.stringify(['preset', 'preset-a', 'temperature']), type: 'set' as const, value: 3}
        const removal: PersistentUnitMutation[] = removed ? [{key: JSON.stringify(['exists', 'preset', 'preset-c']), type: 'delete'},
            {key: JSON.stringify(['order', 'presets']), type: 'set', value: ['preset-a', 'preset-b']}] : []
        const {revision} = await store.commit({expectedRevision: runtime.revision, unitMutations: [temperature, ...removal]})
        let releasing!: () => void
        const released = new Promise<void>((resolve) => { releasing = resolve })
        let resume!: () => void
        const resumed = new Promise<void>((resolve) => { resume = resolve })
        const acquire = store.acquireRevision.bind(store)
        vi.spyOn(store, 'acquireRevision').mockImplementation(async (value) => new Proxy(await acquire(value), { get: (target, key, receiver) => {
            const member = Reflect.get(target, key, receiver)
            return key === 'release' ? async () => { releasing(); await resumed; return member.call(target) } : member
        } }))
        const fence = await runtime.acquireCommittedWorkingSetRefreshFence()
        try {
            const refresh = fence.refreshCommittedWorkingSet(revision)
            await released
            doingChat.set(true)
            await carryPresetBinding('preset-c', runtime)
            expect(getEffectivePresetId()).toBe('preset-c')
            resume()
            await expect(refresh).resolves.toMatchObject({projection: 'applied'})
        } finally {
            resume()
            fence.release()
        }
        expect(getEffectivePresetId()).toBe(applied)
        expect(saveFailures).toEqual([])
    })

    it('keeps a field received while the body of a catalog stub was read', async () => {
        const {store, runtime, saveFailures} = await presetRuntime(true)
        const temperature = {key: JSON.stringify(['preset', 'preset-a', 'temperature']), type: 'set' as const, value: 3}
        let carried!: Promise<void>
        await receiveCommit(store, runtime, {unitMutations: [temperature]}, [temperature.key], () => {
            carried = carryPresetBinding('preset-a', {withPausedPersistentWrites: runtime.withPausedPersistentWrites, store: {readPreset: async (id) => {
                const value = await store.readPreset(id)
                // The read finishes once the receive has applied the field.
                await vi.waitFor(() => expect(getDatabase().botPresets[0].temperature).toBe(3))
                return value
            }}})
        })
        await carried
        expect(getDatabase().botPresets[0]).toMatchObject({mainPrompt: 'Prompt A', temperature: 3})
        // The receive applied no binding for the selected conversation; the preset is bound again.
        await carryPresetBinding('preset-a')
        expect(getDatabase().temperature).toBe(3)
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        await controller.saveCurrentPreset()
        expect((await store.readPreset('preset-a'))!.value).toMatchObject({mainPrompt: 'Prompt A', temperature: 3})
        expect(saveFailures).toEqual([])
    })

    it('does not save the mirrors a restore derives for root fields its backup did not hold', async () => {
        const {store, runtime, saveFailures} = await presetRuntime(true)
        const backup = normalizeDatabaseDefaults({} as Database)
        backup.botPresets = [{...structuredClone(backup.botPresets[0]), id: 'preset-c', name: 'C', extractJson: 'json-c'}]
        backup.botPresetsId = 0
        delete (backup as Partial<Database>).extractJson
        backup.personas[0].id = 'persona'
        await runtime.replacePersistentDatabase(prepareUpstreamImport(backup), 'restore')
        expect(getDatabase().extractJson).toBe('json-c')
        expect((await savedMutations(store, runtime)).map((value) => value.key)).toEqual(['classicMaxWidth'])
        expect(saveFailures).toEqual([])
    })

    it('selects the stored body of a catalog stub that received a field when a received deletion removes the selection', async () => {
        const {store, runtime, saveFailures} = await presetRuntime(true)
        const temperature = {key: JSON.stringify(['preset', 'preset-a', 'temperature']), type: 'set' as const, value: 3}
        await receiveCommit(store, runtime, {unitMutations: [temperature]}, [temperature.key])
        const keys = [JSON.stringify(['exists', 'preset', 'preset-b']), JSON.stringify(['order', 'presets'])]
        await receiveCommit(store, runtime, {unitMutations: [{key: keys[0], type: 'delete'}, {key: keys[1], type: 'set', value: ['preset-a']}]}, keys)
        expect(getDatabase().botPresets[getDatabase().botPresetsId]).toMatchObject({id: 'preset-a', mainPrompt: 'Prompt A', temperature: 3})
        expect(getDatabase().mainPrompt).toBe('Prompt A')
        const controller = createPresetWorkingSetController({
            getDatabase, captureCurrentPreset, getEffectivePresetId,
            applyPreset: (root, preset) => setPreset(root as Database, preset),
            mutatePersistentPresets: (reason, mutate, bodies) => runtime.mutatePersistentPresets(reason, mutate, bodies),
        })
        await controller.saveCurrentPreset()
        expect((await store.readPreset('preset-a'))!.value).toMatchObject({mainPrompt: 'Prompt A', temperature: 3})
        expect(saveFailures).toEqual([])
    })
})

describe('received unit projection', () => {
    it('reports no background error when the content change cursor cannot be committed', async () => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        const store = new IndexedDbPersistentDataStore(`cursor-commit-failure-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const backgroundErrors: unknown[] = []
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            onBackgroundError: (error) => { backgroundErrors.push(error) }})
        await runtime.initializeActiveWorkingSet(getDatabase())
        const cursor = vi.fn(async () => { throw new Error('database is locked') })
        store.commitWorkingSetChangeCursor = cursor
        const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
        try {
            const key = JSON.stringify(['root', 'language'])
            await receiveCommit(store, runtime, {unitMutations: [{key, type: 'set', value: 'ko'}]}, [key])
            expect(getDatabase().language).toBe('ko')
            expect(cursor).toHaveBeenCalled()
            expect(backgroundErrors).toEqual([])
            expect(warn).toHaveBeenCalled()
        } finally {
            warn.mockRestore()
        }
    })
})

describe('received root fields without a value', () => {
    async function rootRuntime(catalog: boolean) {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        initial.askRemoval = false
        initial.sendWithEnter = false
        initial.animationSpeed = 0.8
        const store = new IndexedDbPersistentDataStore(`received-root-defaults-${catalog}-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        const {revision} = await store.replaceFromDatabase(initial)
        setDatabase(catalog ? projectCompleteScalableWorkingSet(structuredClone(initial), null, revision) : structuredClone(initial))
        selectedCharID.set(-1)
        const saveFailures: unknown[] = []
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) }})
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('received-root-defaults-settle')
        return {store, runtime, saveFailures}
    }
    async function savedKeys(store: PersistentDataStore, runtime: ReturnType<typeof createPersistentDataRuntime>) {
        const commit = vi.spyOn(store, 'commit')
        getDatabase().classicMaxWidth = !getDatabase().classicMaxWidth
        await runtime.flushPendingDataLocally('after-received-root-defaults')
        const keys = commit.mock.calls.flatMap(([input]) => [...input.rootMutations ?? [], ...input.unitMutations ?? []]).map((value) => value.key)
        commit.mockRestore()
        return keys
    }

    it.each(receiveRouteNames.flatMap((route) => [[false, route], [true, route]] as const))('normalizes present received values like a load without writing corrections back (catalog=%s, %s receive)', async (catalog, route) => {
        const {store, runtime, saveFailures} = await rootRuntime(catalog)
        const values = { promptInfoInsideChat: true, chatLoadInitialPages: -10, chatLoadAdditionalPages: 100000,
            risunestInlayFormat: 'invalid', risunestInlayWebpQuality: -1, risunestInlayMaxDimension: -100,
            risunestInlayAnimationMaxFps: -10, loreBookPage: 9999 }
        const expected = normalizeDatabaseDefaults({...JSON.parse(JSON.stringify(getDatabase())), ...values} as unknown as Database)
        const mutations = Object.entries(values).map(([field, value]) => ({key: JSON.stringify(['root', field]), type: 'set' as const, value}))
        await receiveRoutes[route](store, runtime, {unitMutations: mutations}, mutations.map(({key}) => key))
        for (const field of Object.keys(values)) expect(getDatabase()[field]).toEqual(expected[field])
        expect(await savedKeys(store, runtime)).toEqual(['classicMaxWidth'])
        const stored = (await store.readRoot()).value
        for (const [field, value] of Object.entries(values)) expect(stored[field]).toEqual(value)
        expect(saveFailures).toEqual([])
    })

    it.each(receiveRouteNames.flatMap((route) => [[false, route], [true, route]] as const))('keeps the stored selection of a preset that a later receive brings (catalog=%s, %s receive)', async (catalog, route) => {
        const {store, runtime, saveFailures} = await rootRuntime(catalog)
        const receive = async (values: Partial<Database>) => {
            const mutations = Object.entries(values).map(([field, value]) => ({key: JSON.stringify(['root', field]), type: 'set' as const, value}))
            await receiveRoutes[route](store, runtime, {unitMutations: mutations}, mutations.map(({key}) => key))
            expect(await savedKeys(store, runtime)).toEqual(['classicMaxWidth'])
        }
        const {translatorPresets: [translator], hypaV3Presets: [memory]} = structuredClone(normalizeDatabaseDefaults({} as Database))
        await receive({translatorPresetId: 1, hypaV3PresetId: 1})
        await receive({translatorPresets: [translator, {...translator, name: 'Received'}], hypaV3Presets: [memory, {...memory, name: 'Received'}]})
        expect((await store.readRoot()).value).toMatchObject({translatorPresetId: 1, hypaV3PresetId: 1})
        expect(getDatabase().translatorPresets.map(({name}) => name)).toEqual([translator.name, 'Received'])
        expect(getDatabase().hypaV3Presets.map(({name}) => name)).toEqual([memory.name, 'Received'])
        expect(saveFailures).toEqual([])
    })

    it.each([false, true])('leaves changed stored values alone that the selected preset and persona decide (catalog=%s)', async (catalog) => {
        const {store, runtime, saveFailures} = await rootRuntime(catalog)
        const {maxResponse, username} = getDatabase()
        const values = {maxResponse: maxResponse + 200, username: 'Stored elsewhere'}
        const mutations = Object.entries(values).map(([field, value]) => ({key: JSON.stringify(['root', field]), type: 'set' as const, value}))
        await receiveNativeCommit(store, runtime, {unitMutations: mutations}, mutations.map(({key}) => key))
        expect(getDatabase()).toMatchObject({maxResponse, username})
        expect(await savedKeys(store, runtime)).toEqual(['classicMaxWidth'])
        expect((await store.readRoot()).value).toMatchObject(values)
        expect(saveFailures).toEqual([])
    })

    it.each([
        ['theme', () => normalizeDatabaseDefaults({} as Database).theme],
        ['username', () => normalizeDatabaseDefaults({} as Database).username],
        ['enableRisuaiProTools', () => true],
    ] as const)('gives a removed %s its default without reading a member body', (field, expected) => {
        const database = normalizeDatabaseDefaults({} as Database)
        const unread = (value: object) => Object.defineProperty(value, 'body', { enumerable: true, get() { throw new Error('A member body was read') } })
        Object.assign(database, { modules: [unread({ id: 'module-one' })], personas: [unread({ id: 'persona-one' })], plugins: [unread({ name: 'plugin-one' })] })
        delete (database as unknown as Record<string, unknown>)[field]
        fillRootFieldDefaults(database, [field])
        expect(database[field]).toEqual(expected())
    })

    it('normalizes an older string-shaped root provider while leaving unrelated fields unchanged', () => {
        const database = normalizeDatabaseDefaults({} as Database)
        Object.assign(database, {openrouterProvider: 'synthetic-provider', chatLoadInitialPages: -10, pluginCustomStorage: {synthetic: 'kept'}})
        fillRootFieldDefaults(database, ['openrouterProvider', 'pluginCustomStorage'])
        expect(database.openrouterProvider).toEqual({order: ['synthetic-provider'], only: [], ignore: []})
        expect(database.chatLoadInitialPages).toBe(-10)
        expect(database.pluginCustomStorage).toEqual({synthetic: 'kept'})
    })

    it.each([false, true].flatMap((catalog) => (['askRemoval', 'sendWithEnter'] as const).map((field) => ({catalog, field}))))(
        'gives a removed $field the value a load gives it without saving it (catalog=$catalog)', async ({catalog, field}) => {
            const {store, runtime, saveFailures} = await rootRuntime(catalog)
            const key = JSON.stringify(['root', field])
            await receiveCommit(store, runtime, {unitMutations: [{key, type: 'delete'}]}, [key])
            expect(getDatabase()[field]).toBe(normalizeDatabaseDefaults({} as Database)[field])
            expect(await savedKeys(store, runtime)).toEqual(['classicMaxWidth'])
            expect((await store.readRoot()).value[field]).toBeUndefined()
            expect(saveFailures).toEqual([])
        })

    it.each([
        ['protected models', '["preset-protected","seperateModels"]', null, 'doNotChangeSeperateModels'],
        ['protected parameters', '["preset-protected","seperateParameters"]', null, 'disableSeperateParameterChangeOnPresetChange'],
        ['protected fallback models', '["preset-protected","fallbackModels"]', null, 'doNotChangeFallbackModels'],
        ['parameters of the applied preset', '["preset","preset","seperateParameters"]', { memory: {} }, null],
        ['fallback models of the applied preset', '["preset","preset","fallbackModels"]', { model: [] }, null],
    ] as const)('completes %s received without a value or a part of it, without saving the change', async (_name, key, value, protection) => {
        const {store, runtime, saveFailures} = await rootRuntime(true)
        const field = JSON.parse(key).at(-1) as 'seperateModels' | 'seperateParameters' | 'fallbackModels'
        const keys = [key as string]
        if (protection) {
            getDatabase()[protection] = true
            await runtime.flushPendingDataLocally('protect')
        }
        await receiveCommit(store, runtime, {unitMutations: [{key, type: 'set', value}]}, keys)
        expect(getDatabase()[field]).toEqual(normalizeDatabaseDefaults({} as Database)[field])
        expect(await savedKeys(store, runtime)).toEqual(['classicMaxWidth'])
        const stored = protection ? (await store.readRoot()).value.protectedPresetValues : (await store.readPreset('preset'))!.value
        expect(stored![field]).toEqual(value)
        expect(saveFailures).toEqual([])
    })

    it.each([false, true])('keeps a local edit made while a removal is received (catalog=%s)', async (catalog) => {
        const {store, runtime, saveFailures} = await rootRuntime(catalog)
        const key = JSON.stringify(['root', 'animationSpeed'])
        await receiveCommit(store, runtime, {unitMutations: [{key, type: 'delete'}]}, [key], () => { getDatabase().animationSpeed = 1.2 })
        expect(getDatabase().animationSpeed).toBe(1.2)
        expect(await savedKeys(store, runtime)).toEqual(['animationSpeed', 'classicMaxWidth'])
        expect((await store.readRoot()).value.animationSpeed).toBe(1.2)
        expect(saveFailures).toEqual([])
    })
})

describe('received fields the working set did not have', () => {
    async function fieldRuntime() {
        const initial = normalizeDatabaseDefaults({} as Database)
        const preset = initial.botPresets[0]
        initial.botPresets = [{...structuredClone(preset), id: 'preset-selected', name: 'Selected'}, {...structuredClone(preset), id: 'preset-other', name: 'Other'}]
        delete initial.botPresets[1].globalNote
        initial.botPresetsId = 0
        const persona = {id: 'persona-selected', name: 'Selected', icon: '', personaPrompt: '', note: ''}
        initial.personas = [persona, {...persona, id: 'persona-other', name: 'Other'}]
        initial.selectedPersona = 0
        const store = new IndexedDbPersistentDataStore(`received-new-fields-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const saveFailures: unknown[] = []
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value,
            onLocalSaveFailure: (error) => { if (error !== null) saveFailures.push(error) }})
        await runtime.initializeActiveWorkingSet(getDatabase())
        // A save reads every capture once, as the app does before any receive.
        getDatabase().classicMaxWidth = true
        await runtime.flushPendingDataLocally('received-new-fields-settle')
        return {store, runtime, saveFailures}
    }

    it.each([
        ['persona-selected', '["persona","persona-selected","largePortrait"]', true],
        ['persona-other', '["persona","persona-other","largePortrait"]', true],
        ['preset-other', '["preset","preset-other","globalNote"]', 'Received note'],
    ] as const)('keeps a field %s received for the first time', async (id, key, value) => {
        const {store, runtime, saveFailures} = await fieldRuntime()
        const field = JSON.parse(key)[2] as string
        const live = () => (id.startsWith('persona') ? getDatabase().personas : getDatabase().botPresets).find((item) => item.id === id) as unknown as Record<string, unknown>
        expect(live()).not.toHaveProperty(field)
        await receiveCommit(store, runtime, {unitMutations: [{key, type: 'set', value}]}, [key])

        expect(live()[field]).toEqual(value)
        const commit = vi.spyOn(store, 'commit')
        getDatabase().classicMaxWidth = false
        await runtime.flushPendingDataLocally('after-received-new-field')
        expect(commit).toHaveBeenCalledOnce()
        expect(commit.mock.calls[0][0].unitMutations ?? []).toEqual([])
        expect(commit.mock.calls[0][0].rootMutations).toEqual([{type: 'set', key: 'classicMaxWidth', value: false}])
        const stored = id.startsWith('persona')
            ? (await store.readRoot()).value.personas!.find((item) => item.id === id) as unknown as Record<string, unknown>
            : (await store.readPreset(id))!.value as unknown as Record<string, unknown>
        expect(stored[field]).toEqual(value)
        expect(saveFailures).toEqual([])
    })
})

describe('local global toggle edits', () => {
    it.each(['toggle_new', 'toggle_existing'])('stores %s', async (name) => {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        initial.globalChatVariables = {toggle_existing: '1'}
        initial.explicitGlobalChatVariables = {toggle_existing: '1'}
        const store = new IndexedDbPersistentDataStore(`local-toggle-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange)
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        // A save reads every capture once, as the app does before the toggle changes.
        getDatabase().classicMaxWidth = true
        await runtime.flushPendingDataLocally('local-toggle-settle')

        getDatabase().globalChatVariables[name] = '2'
        await runtime.flushPendingDataLocally('local-toggle')

        expect((await store.readRoot()).value.explicitGlobalChatVariables?.[name]).toBe('2')
    })
})

describe('received plugin records', () => {
    const plugin = (name: string, extra: Record<string, unknown> = {}) => ({name, displayName: name, script: `// ${name}`,
        arguments: {limit: 'int'}, realArg: {limit: 1}, version: '3.0', customLink: [], argMeta: {}, enabled: true, ...extra})
    const record = (name: string, value?: ReturnType<typeof plugin>): PersistentUnitMutation =>
        value ? {key: JSON.stringify(['record', 'plugins', name]), type: 'set', value} : {key: JSON.stringify(['record', 'plugins', name]), type: 'delete'}

    async function pluginHarness() {
        const initial = normalizeDatabaseDefaults({} as Database)
        initial.botPresets[0].id = 'preset'
        initial.personas[0].id = 'persona'
        initial.plugins = [plugin('plugin-a'), plugin('plugin-b')] as unknown as Database['plugins']
        const store = new IndexedDbPersistentDataStore(`received-plugins-${crypto.randomUUID()}`, new IDBFactory(), IDBKeyRange) as PersistentDataStore
        await store.open()
        await store.replaceFromDatabase(initial)
        setDatabase(structuredClone(initial))
        selectedCharID.set(-1)
        const runtime = createPersistentDataRuntime({store, state: createProductionStateAdapter(), prepareDatabase: async (value) => value})
        await runtime.initializeActiveWorkingSet(getDatabase())
        await runtime.flushPendingDataLocally('received-plugins-settle')
        pluginRuntime.load.mockClear()
        return {store, runtime}
    }

    it.each([
        ['an added plugin', [record('plugin-c', plugin('plugin-c'))], ['plugin-a', 'plugin-b', 'plugin-c']],
        ['a removed plugin', [record('plugin-b')], ['plugin-a']],
        ['a disabled plugin', [record('plugin-a', plugin('plugin-a', {enabled: false}))], ['plugin-a', 'plugin-b']],
        ['a changed script', [record('plugin-a', plugin('plugin-a', {script: '// changed'}))], ['plugin-a', 'plugin-b']],
        ['a changed API version', [record('plugin-a', plugin('plugin-a', {version: '2.1'}))], ['plugin-a', 'plugin-b']],
        ['changed argument values', [record('plugin-a', plugin('plugin-a', {realArg: {limit: 2}}))], ['plugin-a', 'plugin-b']],
        ['changed arguments', [record('plugin-a', plugin('plugin-a', {arguments: {limit: 'string'}}))], ['plugin-a', 'plugin-b']],
    ] as const)('requests an idle plugin reload once after receiving %s', async (_, mutations, names) => {
        const {store, runtime} = await pluginHarness()
        await receiveCommit(store, runtime, {unitMutations: [...mutations]}, mutations.map((value) => value.key))
        await vi.dynamicImportSettled()

        expect(getDatabase().plugins.map((value) => value.name)).toEqual(names)
        for (const mutation of mutations) if (mutation.type === 'set') expect(getDatabase().plugins.find((value) => value.name === (mutation.value as {name: string}).name)).toEqual(mutation.value)
        expect(pluginRuntime.load).toHaveBeenCalledOnce()
    })

    it('does not reload plugins for receives that leave what plugins run unchanged', async () => {
        const {store, runtime} = await pluginHarness()
        const unchanged = async (commit: Omit<WorkingSetCommit, 'expectedRevision'>, keys: string[]) => {
            await receiveCommit(store, runtime, commit, keys)
            await vi.dynamicImportSettled()
            expect(pluginRuntime.load).not.toHaveBeenCalled()
        }

        const renamed = record('plugin-a', plugin('plugin-a', {displayName: 'Renamed'}))
        await unchanged({unitMutations: [renamed]}, [renamed.key])
        expect(getDatabase().plugins[0].displayName).toBe('Renamed')
        await unchanged({unitMutations: [{key: '["order","plugins"]', type: 'set', value: ['plugin-b', 'plugin-a']}]}, ['["order","plugins"]'])
        expect(getDatabase().plugins.map((value) => value.name)).toEqual(['plugin-b', 'plugin-a'])
        await unchanged({pluginStorage: [{type: 'set', owner: 'plugin-a', key: 'counter', value: 1}]}, ['["plugin","plugin-a","counter"]'])
        await unchanged({unitMutations: [{key: '["root","classicMaxWidth"]', type: 'set', value: true}]}, ['["root","classicMaxWidth"]'])
        expect(getDatabase().classicMaxWidth).toBe(true)
    })

    it('leaves a local plugin change to the toggle that made it', async () => {
        const {runtime} = await pluginHarness()
        getDatabase().plugins[0].enabled = false
        await runtime.flushPendingDataLocally('local-plugin-toggle')
        await vi.dynamicImportSettled()

        expect(pluginRuntime.load).not.toHaveBeenCalled()
    })
})

describe('a targeted root refresh through the root preparation', () => {
    // Inputs of the rules where one field's prepared value reads another, each away from its default.
    function ruleInputs(): Record<string, unknown> {
        return {
            username: 'Stored user', userIcon: 'stored-icon', userNote: 'Stored note',
            colorScheme: { ...normalizeDatabaseDefaults({} as Database).colorScheme, bgcolor: '#102030' }, colorSchemeName: 'custom',
            aiModel: 'ollama-cloud', ollamaModel: 'stored-model', ollamaModelName: 'Stored model',
            loreBook: [0, 1, 2].map((index) => ({ name: `Book ${index}`, data: [] })), loreBookPage: 2,
            plugins: ['stored-plugin', 'second-plugin'].map((name) => ({ name, script: '', arguments: {}, realArg: {}, version: '3.0', customLink: [] })),
            enableScrollToActiveChar: false, supaMemoryPrompt: 'Stored summary prompt', hypaV3Settings: { memoryTokensRatio: 0.3 },
            antiClaudeOverload: true, translatorPrompt: 'Stored translator prompt', translatorMaxResponse: 900, translatorPresetId: 1,
            translatorPresets: [{ name: 'First', prompt: 'First prompt', maxResponse: 500 }, { name: 'Second', prompt: 'Second prompt', maxResponse: 700 }],
            // Members whose preparation reads only the member itself.
            modules: [{ id: 'module-one', name: 'Module', description: '', lorebook: [{ key: 'key', comment: 'Lore', content: 'Lore content', mode: 'normal',
                insertorder: 100, alwaysActive: false, secondkey: '', selective: false, activationPercent: 50 }] }, { id: 'module-two', name: 'Second', description: '' }],
            explicitGlobalChatVariables: { alpha: 'one', beta: 'two' },
            protectedPresetValues: { seperateModels: { memory: 'model' }, fallbackWhenBlankResponse: false },
        }
    }

    function auxiliaryModelInputs(): Record<string, unknown> {
        const { aiModel: _aiModel, ...inputs } = ruleInputs()
        return { ...inputs, subModel: 'ollama-cloud' }
    }

    // A stored root of the current format, with values that only an older format or another field would change.
    function preparedRoot(): Record<string, unknown> {
        const { characters: _characters, botPresets: _botPresets, pluginCustomStorage: _storage, ...root } =
            normalizeDatabaseDefaults(ruleInputs() as unknown as Database)
        return {
            ...structuredClone(root), formatversion: 5,
            customBackground: 'legacy/assets/background.png', userIcon: 'legacy/assets/icon.png', loreBookToken: 4000,
            antiClaudeOverload: true, antiServerOverloads: false, ollamaCloudModel: '', ollamaCloudModelName: 'Stale name',
            // The selection names its persona by ID, as a saved root does.
            personas: ['persona-one', 'persona-two'].map((id) => ({ id, name: id, personaPrompt: '', icon: '', note: '', largePortrait: false })),
            selectedPersona: 'persona-two',
            loadouts: [{ id: 'loadout-one', name: 'First' }, { id: 'loadout-two', name: 'Second' }],
            customModels: [{ id: 'model-one', name: 'First' }, { id: 'model-two', name: 'Second' }],
        }
    }

    function reader(root: Record<string, unknown>, revision: number) {
        return createLeaseStub({
            revision,
            readRoot: async () => ({ revision, value: structuredClone(root) as PersistentRoot }),
            readRootSelection: async (selection) => projectRootSelection(structuredClone(root) as PersistentRoot, revision, selection),
            queryPresets: async () => ({ revision, items: [{ id: 'preset-a', configuredIndex: 0, name: 'A' }] }),
            readPreset: async () => ({ revision, value: { id: 'preset-a', name: 'A' } as unknown as Database['botPresets'][number] }),
            queryCharacters: async () => ({ revision, items: [] }),
        })
    }

    const fixtures = [
        ['a root holding only the rule inputs', ruleInputs],
        ['a root naming the cloud model as its auxiliary model', auxiliaryModelInputs],
        ['a prepared root', preparedRoot],
    ] as const
    // A default persona gets a new random ID each time a root is prepared.
    const comparable = (value: unknown) => canonicalJson(value ?? null).replace(/[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}/g, 'uuid')

    it.each(fixtures)('gives each field or member changed in %s the value the whole root prepares', async (_name, storedRoot) => {
        const options = {
            selectedCharacterId: null, selectedConversationId: null, activeCharacterIds: new Set<string>(),
            prepareRoot: (root: PersistentRoot) => preparePersistentRootForWorkingSet(root, { now: 1_700_000_000_000 }),
        }
        const stored = storedRoot()
        const differences: string[] = []
        const compare = async (name: string, before: Record<string, unknown>, after: Record<string, unknown>, ...changes: RootChangeSelector[]) => {
            const previous = await projectPinnedScalableWorkingSet(reader(before, 1), options)
            const targeted = await applyTargetedWorkingSetInvalidation(previous, [{ kind: 'root', key1: '', key2: '' }], reader(after, 2),
                { ...options, rootChanges: changes })
            const full = await projectPinnedScalableWorkingSet(reader(after, 2), options)
            if (comparable(targeted?.database) !== comparable(full)) differences.push(name)
            for (const field of ['explicitGlobalChatVariables', 'protectedPresetValues'] as const) {
                if (JSON.stringify(Object.keys(targeted?.database[field] ?? {})) !== JSON.stringify(Object.keys(full[field] ?? {}))) {
                    differences.push(`${name} ${field} order`)
                }
            }
        }
        for (const field of Object.keys(stored)) {
            const { [field]: _removed, ...removed } = stored
            await compare(`${field} kept`, stored, stored, ['field', field])
            await compare(`${field} removed`, stored, removed, ['field', field])
            await compare(`${field} added`, removed, stored, ['field', field])
        }
        for (const [field, identity] of Object.entries(ROOT_MEMBER_IDENTITIES)) {
            const value = stored[field]
            if (!value || typeof value !== 'object') continue
            const members = identity === null ? Object.keys(value) : (value as Record<string, unknown>[]).map((member) => member[identity] as string)
            for (const member of members) {
                const changed = structuredClone(stored)
                if (identity === null) (changed[field] as Record<string, unknown>)[member] = 'Changed'
                else (changed[field] as Record<string, unknown>[]).find((entry) => entry[identity] === member)!.note = 'Changed'
                await compare(`${field} ${member} kept`, stored, stored, ['member', field, member])
                await compare(`${field} ${member} changed`, stored, changed, ['member', field, member])
            }
        }
        // A list change names the collection, and the member it adds or removes.
        for (const [field, identity] of Object.entries(ROOT_MEMBER_IDENTITIES)) {
            const list = stored[field]
            if (identity === null && list && typeof list === 'object') {
                const entries = Object.entries(list)
                const mapped = (pairs: [string, unknown][]) => ({ ...stored, [field]: Object.fromEntries(pairs) })
                const key = field === 'protectedPresetValues' ? 'fallbackModels' : 'added'
                const added = mapped([...entries, [key, 'added']])
                await compare(`${field} moved`, stored, mapped([...entries].reverse()), ['field', field])
                await compare(`${field} added with its name`, stored, added, ['field', field], ['member', field, key])
                await compare(`${field} added without its name`, stored, added, ['field', field])
                await compare(`${field} removed with its name`, stored, mapped(entries.slice(1)), ['field', field], ['member', field, entries[0][0]])
                continue
            }
            if (identity === null || !Array.isArray(list) || list.length === 0) continue
            const first = list[0][identity] as string
            const listed = (value: unknown[]) => ({ ...structuredClone(stored), [field]: value })
            const added = [...list, { ...structuredClone(list[0]), [identity]: 'added' }]
            await compare(`${field} moved`, stored, listed([...list].reverse()), ['field', field])
            await compare(`${field} added with its name`, stored, listed(added), ['field', field], ['member', field, 'added'])
            await compare(`${field} added without its name`, stored, listed(added), ['field', field])
            await compare(`${field} removed with its name`, stored, listed(list.slice(1)), ['field', field], ['member', field, first])
        }
        expect(differences).toEqual([])
    })

    it.each(fixtures)('fills each field received in %s as a fill over the whole root does', (_name, storedRoot) => {
        const stored = storedRoot()
        // Every field takes the value a load of the whole root gives it.
        const wholeFill = (data: Record<string, unknown>, fields: string[]) => {
            const loaded = normalizeDatabaseDefaults({ ...structuredClone(data), characters: [], botPresets: [] } as unknown as Database) as unknown as Record<string, unknown>
            for (const field of fields) if (loaded[field] !== undefined && loaded[field] !== null) data[field] = loaded[field]
        }
        const differences: string[] = []
        const cases: [string, string[], Record<string, unknown>][] = [['every field', Object.keys(stored), stored]]
        for (const field of Object.keys(stored)) {
            const { [field]: _removed, ...removed } = stored
            cases.push([`${field} kept`, [field], stored], [`${field} removed`, [field], removed])
        }
        for (const [name, fields, data] of cases) {
            const expected = structuredClone(data)
            wholeFill(expected, fields)
            const actual = structuredClone(data)
            fillRootFieldDefaults(actual as unknown as Database, fields)
            if (comparable(actual) !== comparable(expected)) differences.push(name)
        }
        expect(differences).toEqual([])
    })
})
