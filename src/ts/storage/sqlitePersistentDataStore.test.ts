import { beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    invoke: vi.fn(),
}))

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }))

import { createMutationGatedPersistentDataStore } from './mutationGatedPersistentDataStore'
import { createStorageMutationGate, createInRealmStorageLockManager } from './storageMutationGate'
import { SqlitePersistentDataStore } from './sqlitePersistentDataStore'
import { rendererDocument } from './rendererDocument'
import { nativePersistentRevisionLease } from './nativePersistentExport'
import { RevisionConflictError, SnapshotReleasedError } from './persistentDataStore'
import { applyLwwWorkingSetUnits, captureLwwWorkingSetBaseline } from './lwwWorkingSetApply'
import takeoverReads from './tests/fixtures/takeoverReads.json'
import { nativeReceiveEvidence } from './nativeReceive.testSupport'
import { fixtureDatabase, nativeRootPageFrame } from './tests/persistentDataFixtures'
import { PayloadTooLargeError } from './nativePersistenceValue'
import { encodeNativeCommit, NativeCommitTransport, STAGED_REQUEST_BYTES } from './nativeCommitTransport'
import type { botPreset, character, Database, Message } from './database.svelte'
import type { HeldRevisionQuery, PluginStorageValue } from './persistentDataStore'

describe('SqlitePersistentDataStore', () => {
    it('maps retained history through the native command and forwards the bounded capability through admission', async () => {
        const packet = { kind: 'mapped', originalCount: 1, currentCount: 2, spans: [{ originalStart: 0, currentStart: 1, count: 1 }] }
        mocks.invoke.mockImplementation(async (command: string, input: Record<string, unknown>) => {
            if (command === 'pds_acquire_revision') return { lease: `snapshot-${input.revision}` }
            if (command === 'pds_rebase_conversation_history') return packet
            throw new Error(`Unexpected history payload command ${command}`)
        })
        const store = createMutationGatedPersistentDataStore(new SqlitePersistentDataStore(), createStorageMutationGate({ locks: createInRealmStorageLockManager() }))
        const baseline = await store.acquireRevision(3)
        const current = await store.acquireRevision(4)
        await expect(store.rebaseConversationHistory!({ baseline, current, characterId: 'character', conversationId: 'conversation' })).resolves.toEqual(packet)
        expect(mocks.invoke).toHaveBeenLastCalledWith('pds_rebase_conversation_history', { request: {
            baselineLease: 'snapshot-3', currentLease: 'snapshot-4', baselineRevision: 3, currentRevision: 4,
            characterId: 'character', conversationId: 'conversation',
        } })
    })

    it('reads receive evidence from the retained native lease without rounding the device fence', async () => {
        const evidence = { identity: { storeId: 'store', libraryEpoch: 'library', generation: 'generation', selectionEpoch: 'selection', revision: 7 },
            bindingAuthority: '9007199254740993', devicePlugins: { instanceId: 'device', revision: '9007199254740995' } }
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pds_acquire_revision') return { lease: 'retained-source' }
            if (command === 'pds_read_native_receive_evidence') return evidence
            throw new Error(`Unexpected evidence command ${command}`)
        })
        const store = createMutationGatedPersistentDataStore(new SqlitePersistentDataStore(), createStorageMutationGate({ locks: createInRealmStorageLockManager() }))
        const lease = await store.acquireRevision(7)
        await expect(store.readNativeReceiveEvidence!(lease)).resolves.toEqual(evidence)
        expect(mocks.invoke).toHaveBeenLastCalledWith('pds_read_native_receive_evidence', { lease: 'retained-source' })
    })

    it('hydrates archive reconciliation before write admission and retains the captured request and replay result', async () => {
        let entered!: () => void, release!: () => void
        const enteredGate = new Promise<void>(resolve => { entered = resolve })
        const holdGate = new Promise<void>(resolve => { release = resolve })
        const gate = createStorageMutationGate({ locks: createInRealmStorageLockManager() })
        let transitionReleased = false
        const holding = gate.runTransition(async () => { entered(); await holdGate; transitionReleased = true })
        await enteredGate
        const request: import('./persistentDataStore').ArchiveReconcileRequest = {
            header: { bindingAuthority: '1', requestId: 'archive-reconcile' }, expectedRevision: 3, selectionEpoch: 'selection',
            characterId: 'character', histories: [], conversations: [], assetOwnerHeads: [],
            unitMutations: [{ type: 'set', key: '["character","character","name"]', value: 'Captured name' }],
        }
        mocks.invoke.mockImplementation(async (command: string, input: Record<string, unknown>) => {
            if (command === 'pds_hydrate_archive_reconcile') return undefined
            if (command === 'pds_reconcile_archived_character') {
                expect(transitionReleased).toBe(true)
                expect(input.request).toMatchObject({ unitMutations: [{ value: 'Captured name' }] })
                return { status: 'replayed', committedRevision: 4 }
            }
            throw new Error(`Unexpected archive command ${command}`)
        })
        const store = createMutationGatedPersistentDataStore(new SqlitePersistentDataStore(), gate)
        try {
            await expect(store.hydrateArchiveReconcile!('character')).resolves.toBeUndefined()
            const reconciled = store.reconcileArchivedCharacter!(request)
            request.unitMutations[0] = { type: 'set', key: '["character","character","name"]', value: 'Later edit' }
            release()
            await holding
            await expect(reconciled).resolves.toEqual({ status: 'replayed', committedRevision: 4 })
        } finally { release(); await holding }
    })
    it('activates a bound upstream staging generation through an immutable LWW replacement request', async () => {
        const header={bindingAuthority:'9007199254740993',requestId:'synthetic-import'}
        mocks.invoke.mockImplementation(async (command: string) => {
            if(command==='pds_replace_begin') return {stagingId:'upstream-stage'}
            if(command==='pds_replace_preserve_repositories') return {revision:7}
            if(command==='pds_lww_commit_replacement') return {revision:8}
            return undefined
        })
        await expect(new SqlitePersistentDataStore().replaceFromDatabase(structuredClone(fixtureDatabase),7,[],undefined,header)).resolves.toEqual({revision:8})
        expect(mocks.invoke).toHaveBeenLastCalledWith('pds_lww_commit_replacement',{request:{...header,stagingId:'upstream-stage'}})
        expect(mocks.invoke.mock.calls.some(([command])=>command==='pds_replace_commit')).toBe(false)
        expect(mocks.invoke).toHaveBeenCalledWith('pds_replace_preserve_repositories',{stagingId:'upstream-stage',expectedRevision:7})
    })

    it('preserves the canonical native trash stamp beyond the safe integer range', async () => {
        const summary={id:'synthetic',name:'Synthetic',trashed:true,trashTime:1,trashStampMs:'9007199254740993'}
        mocks.invoke.mockResolvedValueOnce({revision:7,items:[summary]})
        await expect(new SqlitePersistentDataStore().queryCharacters({trash:true,order:'configured',limit:200})).resolves.toEqual({revision:7,items:[summary]})
    })

    it('stages outside admission and gates only final native activation, with an immutable bound header',async()=>{
        const latch=()=>{let resolve!:()=>void;const promise=new Promise<void>(done=>{resolve=done});return {promise,resolve}}
        const stagingStarted=latch(),continueStaging=latch(),writeStarted=latch(),continueWrite=latch(),activationStarted=latch(),continueActivation=latch()
        let commits=0
        mocks.invoke.mockImplementation(async(command:string)=>{
            if(command==='pds_replace_begin')return {stagingId:'isolated-native-stage'}
            if(command==='pds_replace_put_root'){stagingStarted.resolve();await continueStaging.promise;return}
            if(command==='pds_replace_preserve_repositories')return {revision:3}
            if(command==='pds_commit'){
                commits++
                if(commits===2){writeStarted.resolve();await continueWrite.promise}
                return {revision:commits===1?2:commits===2?3:5}
            }
            if(command==='pds_lww_commit_replacement'){activationStarted.resolve();await continueActivation.promise;return {revision:4}}
        })
        const gated=createMutationGatedPersistentDataStore(new SqlitePersistentDataStore(),createStorageMutationGate({locks:createInRealmStorageLockManager()}))
        const header={bindingAuthority:'synthetic-authority',requestId:'immutable-native-request'}
        const replacement=gated.replaceFromDatabase(structuredClone(fixtureDatabase),undefined,[],undefined,header)
        await stagingStarted.promise
        header.requestId='mutated-caller-request'
        await expect(gated.commit({expectedRevision:1})).resolves.toEqual({revision:2})
        const earlierWrite=gated.commit({expectedRevision:2})
        await writeStarted.promise
        continueStaging.resolve()
        await vi.waitFor(()=>expect(mocks.invoke).toHaveBeenCalledWith('pds_replace_preserve_repositories',{stagingId:'isolated-native-stage'}))
        expect(mocks.invoke.mock.calls.some(([command])=>command==='pds_lww_commit_replacement')).toBe(false)
        continueWrite.resolve();await earlierWrite;await activationStarted.promise
        const laterWrite=gated.commit({expectedRevision:4})
        await Promise.resolve();expect(commits).toBe(2)
        continueActivation.resolve()
        await expect(replacement).resolves.toEqual({revision:4})
        await expect(laterWrite).resolves.toEqual({revision:5})
        expect(mocks.invoke).toHaveBeenCalledWith('pds_lww_commit_replacement',{request:{bindingAuthority:'synthetic-authority',requestId:'immutable-native-request',stagingId:'isolated-native-stage'}})
        expect(mocks.invoke.mock.calls.some(([command])=>command==='pds_replace_abort')).toBe(false)
    })

    it('does not abort or submit activation twice after an uncertain native activation response',async()=>{
        mocks.invoke.mockImplementation(async(command:string)=>{
            if(command==='pds_replace_begin')return {stagingId:'uncertain-stage'}
            if(command==='pds_replace_preserve_repositories')return {revision:7}
            if(command==='pds_lww_commit_replacement')throw new Error('response unavailable')
        })
        const store=new SqlitePersistentDataStore()
        const stage=await store.stageDatabaseReplacement(structuredClone(fixtureDatabase),7,[],undefined,{bindingAuthority:'authority',requestId:'request'})
        await expect(stage.activate()).rejects.toThrow('response unavailable')
        await stage.abort()
        await expect(stage.activate()).rejects.toThrow('already submitted')
        expect(mocks.invoke.mock.calls.filter(([command])=>command==='pds_lww_commit_replacement')).toHaveLength(1)
        expect(mocks.invoke.mock.calls.some(([command])=>command==='pds_replace_abort')).toBe(false)
    })

    beforeEach(() => {
        mocks.invoke.mockReset()
    })

    it('reads current binding authority through the existing native state command', async () => {
        mocks.invoke.mockResolvedValue({targetAuthority:'9007199254740993'})
        expect(await new SqlitePersistentDataStore().lwwBindingState()).toEqual({targetAuthority:'9007199254740993'})
        expect(mocks.invoke).toHaveBeenCalledWith('pds_lww_binding_state', {})
    })

    it('forwards LWW commands with decimal controls and the exact shared request envelope', async () => {
        const store = new SqlitePersistentDataStore()
        const header = { bindingAuthority: '9007199254740993', requestId: 'request' }
        const outbox = { ...header, limit: '64' }
        const staged = { ...header, changes: [], progress: { kind: 'external' as const, cursor: '9007199254740993', writerId: 'writer' }, admittedTimeUpperMs: '9007199254740993' }
        const replacement = { ...header, stagingId: 'staged' }
        const native = store.nativeReceive
        const capability = { incarnation: 'store', sequence: '9007199254740995', nonce: 'nonce', mode: 'staged' as const, sourceDigest: 'source', identityDigest: 'identity' }
        const source = { mode: capability.mode, header }
        const advance = { capability, expectedProgressToken: 'step', generating: [{ characterId: 'a', conversationId: 'same' }, { characterId: 'b', conversationId: 'same' }] }
        const page = { capability, partition: 'device' as const, kind: 'effects' as const, ordinal: '9007199254740997', previousDigest: 'prior' }
        mocks.invoke.mockResolvedValue(undefined)
        await store.lwwReadOutbox(outbox)
        await store.lwwStageReceive(staged)
        await native.prepare(source)
        await native.begin({ candidate: capability, source })
        await native.advance(advance)
        await native.readPage(page)
        await native.finish(header, capability)
        await native.prepare({ mode: 'drain', bindingAuthority: header.bindingAuthority }, nativeReceiveEvidence(4))
        await store.lwwCommitReplacement(replacement)
        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_lww_read_outbox', { request: outbox }],
            ['pds_lww_stage_receive', { request: staged }],
            ['pds_native_receive_prepare', { request: source }],
            ['pds_native_receive_begin', { request: { candidate: capability, source } }],
            ['pds_native_receive_advance', { request: advance }],
            ['pds_native_receive_read_page', { request: page }],
            ['pds_lww_finish_receive', { request: header, capability }],
            ['pds_native_receive_prepare', { request: { mode: 'drain', bindingAuthority: header.bindingAuthority }, nativeBaseline: nativeReceiveEvidence(4) }],
            ['pds_lww_commit_replacement', { request: replacement }],
        ])
        const busy = { code: 'commit-busy' }
        const storedBusy = { code: 'library-operation-busy', status: 409, retryable: true }
        const revoked = { code: 'invalid-device-token', status: 401, retryable: false }
        mocks.invoke.mockRejectedValueOnce(JSON.stringify(busy)).mockRejectedValueOnce(JSON.stringify(storedBusy)).mockRejectedValueOnce(JSON.stringify(revoked))
        await expect(native.begin({ candidate: capability, source })).rejects.toEqual(busy)
        await expect(native.begin({ candidate: { ...capability, mode: 'stored' }, source: { mode: 'stored', header } })).rejects.toEqual(storedBusy)
        await expect(native.stageStored(header)).rejects.toEqual(revoked)
    })

    it('captures the receive candidate and delivery proof before queued writes', async () => {
        const gate = createStorageMutationGate({ locks: createInRealmStorageLockManager() })
        const native = createMutationGatedPersistentDataStore(new SqlitePersistentDataStore(), gate).nativeReceive!
        const header = { bindingAuthority: '9007199254740993', requestId: 'original' }
        const candidate = { incarnation: 'store', sequence: '9007199254740995', nonce: 'nonce', mode: 'stored' as const, sourceDigest: 'source', identityDigest: 'identity' }
        const source = { mode: candidate.mode, header }
        const nativeBaseline = { identity: { storeId: 'store', libraryEpoch: 'library', generation: 'generation', selectionEpoch: 'selection', revision: 7 },
            bindingAuthority: header.bindingAuthority, devicePlugins: { instanceId: 'device', revision: '9007199254740997' }, deviceRevision: '9007199254740999' }
        const root = { pages: '1', root: 'library', dispositionPages: '0', dispositionRoot: 'empty' }
        const roots = { library: root, device: { ...root, root: 'device' } }
        const begin = { candidate, source, nativeBaseline }
        const delivery = { capability: candidate, roots, projection: nativeBaseline }
        const expected = structuredClone({ begin, delivery })
        mocks.invoke.mockResolvedValueOnce([]).mockResolvedValue(undefined)
        let pending!: Promise<unknown>
        await gate.runTransition(async () => {
            await expect(native.recover()).resolves.toEqual([])
            pending = Promise.all([
                native.stageStored(header, true), native.begin(begin), native.acknowledgeDelivery(delivery),
                native.finish(header, candidate), native.retire({ capability: candidate, roots }), native.cleanup(candidate),
            ])
            header.requestId = 'later'
            candidate.nonce = 'changed'
            nativeBaseline.identity.revision++
            roots.device.root = 'changed'
            expect(mocks.invoke.mock.calls).toEqual([['pds_native_receive_recover']])
        })
        await pending
        expect(mocks.invoke).toHaveBeenCalledWith('server_sync_lww_stage_receive', { request: expected.begin.source.header, offline: true })
        expect(mocks.invoke).toHaveBeenCalledWith('pds_native_receive_begin', { request: expected.begin })
        expect(mocks.invoke).toHaveBeenCalledWith('pds_native_receive_acknowledge_delivery', { request: expected.delivery })
        expect(mocks.invoke).toHaveBeenCalledWith('pds_lww_finish_receive', { request: expected.begin.source.header, capability: expected.begin.candidate })
        expect(mocks.invoke).toHaveBeenCalledWith('pds_native_receive_retire', { request: { capability: expected.begin.candidate, roots: expected.delivery.roots } })
        expect(mocks.invoke).toHaveBeenCalledWith('pds_native_receive_cleanup', { request: expected.begin.candidate })
    })

    it('reads owner pages with one native call per page and a pinned lease', async () => {
        mocks.invoke.mockResolvedValueOnce({ lease: 'plugin-page-lease' })
        const store = new SqlitePersistentDataStore()
        const lease = await store.acquireRevision(9)
        const query = { owner: 'owner-a', afterKey: { owner: 'owner-a', key: 'zeta', ordinal: 7 }, limit: 128 }
        const page = { revision: 9, items: [{ owner: 'owner-a', key: 'alpha', value: false }], nextCursor: null }
        mocks.invoke.mockResolvedValue(page)
        await expect(store.readPluginStorageValues(query)).resolves.toEqual(page)
        await expect(lease.readPluginStorageValues(query)).resolves.toEqual(page)
        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_acquire_revision', { revision: 9, document: rendererDocument() }],
            ['pds_read_plugin_storage_page', { query }],
            ['pds_read_plugin_storage_page', { query, lease: 'plugin-page-lease' }],
        ])
        await lease.release()
        mocks.invoke.mockClear()
        await expect(lease.readPluginStorageValues(query)).rejects.toBeInstanceOf(SnapshotReleasedError)
        expect(mocks.invoke).not.toHaveBeenCalled()
    })

    it('maps ordinary store operations to their native commands with camelCase payloads', async () => {
        mocks.invoke.mockResolvedValue({ revision: 9 })
        const store = new SqlitePersistentDataStore()
        const characterQuery = {
            search: 'alpha',
            order: 'recent' as const,
            trash: false,
            limit: 3,
            cursor: 'character-cursor',
        }
        const conversationQuery = {
            characterId: 'char-a',
            order: 'configured' as const,
            limit: 2,
            cursor: 'conversation-cursor',
        }
        const windowQuery = {
            characterId: 'char-a',
            conversationId: 'conv-long',
            anchorMessageId: 'msg-050',
            anchorOccurrence: 'last' as const,
            before: 4,
            after: 5,
        }
        const { chats: _chats, ...characterDetail } = fixtureDatabase.characters[0]
        const alias = {
            key: 'assets/native.bin',
            objectHash: '44'.repeat(32),
            kind: 'asset' as const,
            size: 4,
            mime: 'application/octet-stream',
            name: 'Native',
            ext: 'bin',
        }
        const commit = {
            expectedRevision: 8,
            deleteCharacterIds: ['char-c'],
            characterDetails: [characterDetail],
            assetAliases: [alias],
        }
        const owner = { kind: 'root-module-assets' as const, moduleId: 'module-0' }

        await store.open()
        await store.readRootSelection({ fields: ['username'], orders: ['modules'], members: { personas: ['persona'] } })
        await store.readRevision()
        await store.queryPresets()
        await store.readPreset('1')
        await store.queryCharacters(characterQuery)
        await store.readCharacter('char-a')
        await store.queryConversations(conversationQuery)
        await store.readConversation('char-a', 'conv-long')
        await store.readConversationMetadata('char-a', 'conv-long')
        await store.readConversationWindow(windowQuery)
        await store.queryAuthorNotePresetUsage('preset')
        await store.queryPluginStorage()
        await store.queryPluginStorage('test-plugin')
        await store.readPluginStorage('test-plugin', 'memory')
        await store.readAssetAlias({ kind: alias.kind, key: alias.key })
        await store.listAssetAliases({ kind: 'asset', limit: 2, cursor: 'alias-cursor' })
        await store.readAssetOwnerHead(owner)
        await store.commitAssetAlias(alias, 8)
        await store.deleteAssetAlias({ kind: alias.kind, key: alias.key }, 9)
        await store.commit(commit)
        await store.materializeDatabase(9)

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_open', { document: rendererDocument() }],
            ['pds_read_root_selection', { selection: { fields: ['username'], orders: ['modules'], members: { personas: ['persona'] } } }],
            ['pds_read_revision', {}],
            ['pds_query_presets', {}],
            ['pds_read_preset', { id: '1' }],
            ['pds_query_characters', { query: characterQuery }],
            ['pds_read_character', { id: 'char-a' }],
            ['pds_query_conversations', { query: conversationQuery }],
            [
                'pds_read_conversation',
                { characterId: 'char-a', conversationId: 'conv-long' },
            ],
            [
                'pds_read_conversation_metadata',
                { characterId: 'char-a', conversationId: 'conv-long' },
            ],
            ['pds_read_conversation_window', { query: windowQuery }],
            ['pds_query_author_note_preset_usage', { presetId: 'preset' }],
            ['pds_query_plugin_storage', {}],
            ['pds_query_plugin_storage', { owner: 'test-plugin' }],
            ['pds_read_plugin_storage', { owner: 'test-plugin', key: 'memory' }],
            ['pds_read_asset_alias', { kind: 'asset', key: alias.key }],
            [
                'pds_list_asset_aliases',
                { query: { kind: 'asset', limit: 2, cursor: 'alias-cursor' } },
            ],
            ['pds_read_asset_owner_head', { owner }],
            ['pds_commit_asset_alias', { alias, expectedRevision: 8 }],
            [
                'pds_delete_asset_alias',
                { kind: 'asset', key: alias.key, expectedRevision: 9 },
            ],
            [
                'pds_commit',
                {
                    commit: {
                        expectedRevision: 8,
                        deleteCharacterIds: ['char-c'],
                        characterDetails: [characterDetail],
                    },
                    assetAliases: [alias],
                },
            ],
            ['pds_materialize', { revision: 9 }],
        ])
    })

    it('sends every asset tuple of a commit with an extension and leaves the caller\'s lists as they are', async () => {
        mocks.invoke.mockResolvedValue({ revision: 2 })
        const store = new SqlitePersistentDataStore()
        const assets = () => [['short', 'assets/a.png'], ['null', 'assets/b.png', null], ['kept', 'assets/c.png', 'png']]
        const filled = [['short', 'assets/a.png', ''], ['null', 'assets/b.png', ''], ['kept', 'assets/c.png', 'png']]
        const module = () => ({ id: 'module', assets: [['trailing', 'assets/d.png', null, 'extra']] })
        const filledModule = { id: 'module', assets: [['trailing', 'assets/d.png', '', 'extra']] }
        const persona = () => ({ id: 'persona', embeddedModule: module() })
        const filledPersona = { id: 'persona', embeddedModule: filledModule }
        const character = (chaId: string) => ({ chaId, name: chaId, additionalAssets: assets() })
        const filledCharacter = (chaId: string) => ({ chaId, name: chaId, additionalAssets: filled })
        const set = (key: unknown, value: unknown) => ({ type: 'set' as const, key: typeof key === 'string' ? key : JSON.stringify(key), value })
        const whole = {
            expectedRevision: 1,
            root: { modules: [module(), { id: 'plain' }], personas: [persona(), { id: 'plain' }] },
            character: character('a'),
            characterDetails: [character('b'), { chaId: 'c', name: 'c' }],
            replaceCharacter: character('d'),
            addCharacter: character('e'),
        } as unknown as Parameters<SqlitePersistentDataStore['commit']>[0]
        const units = (value: { list: unknown; module: unknown; persona: unknown }) => [
            set(['character', 'a', 'additionalAssets'], value.list),
            set(['root', 'modules'], [value.module]),
            set(['root', 'personas'], [value.persona]),
            set(['record', 'modules', 'module'], value.module),
            set(['record', 'personas', 'persona'], value.persona),
            set(['persona', 'persona', 'embeddedModule'], value.module),
            // The same shapes under keys that hold no asset list stay as sent.
            set(['character', 'a', 'modules'], assets()),
            set(['record', 'loadouts', 'modules'], module()),
            { type: 'delete' as const, key: JSON.stringify(['record', 'modules', 'gone']) },
        ]
        const partial = {
            expectedRevision: 2,
            rootMutations: [set('modules', [module()]), set('personas', [persona()]), set('username', assets())],
            unitMutations: units({ list: assets(), module: module(), persona: persona() }),
        }

        await store.commit(whole)
        await store.commit(partial)

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_commit', {
                commit: {
                    expectedRevision: 1,
                    root: { modules: [filledModule, { id: 'plain' }], personas: [filledPersona, { id: 'plain' }] },
                    character: filledCharacter('a'),
                    characterDetails: [filledCharacter('b'), { chaId: 'c', name: 'c' }],
                    replaceCharacter: filledCharacter('d'),
                    addCharacter: filledCharacter('e'),
                },
                assetAliases: [],
            }],
            ['pds_commit', {
                commit: {
                    expectedRevision: 2,
                    rootMutations: [set('modules', [filledModule]), set('personas', [filledPersona]), set('username', assets())],
                    unitMutations: units({ list: filled, module: filledModule, persona: filledPersona }),
                },
                assetAliases: [],
            }],
        ])
        expect(whole.character).toEqual(character('a'))
        expect(partial.unitMutations).toEqual(units({ list: assets(), module: module(), persona: persona() }))
    })

    it('forwards asset alias kind for current and leased reads', async () => {
        mocks.invoke.mockResolvedValueOnce({ lease: 'lease-alias-kind' }).mockResolvedValue(null)
        const store = new SqlitePersistentDataStore()
        const lease = await store.acquireRevision(9)
        const key = 'shared/same-key.bin'

        await store.readAssetAlias({ kind: 'asset', key })
        await store.readAssetAlias({ kind: 'inlay', key })
        await lease.readAssetAlias({ kind: 'asset', key })
        await lease.readAssetAlias({ kind: 'inlay', key })

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_acquire_revision', { revision: 9, document: rendererDocument() }],
            ['pds_read_asset_alias', { kind: 'asset', key }],
            ['pds_read_asset_alias', { kind: 'inlay', key }],
            ['pds_read_asset_alias', { kind: 'asset', key, lease: 'lease-alias-kind' }],
            ['pds_read_asset_alias', { kind: 'inlay', key, lease: 'lease-alias-kind' }],
        ])
    })

    it('forwards each current and leased asset alias batch with one native call', async () => {
        mocks.invoke.mockResolvedValueOnce({ lease: 'lease-alias-batch' }).mockResolvedValue({
            revision: 9,
            value: [],
        })
        const store = new SqlitePersistentDataStore()
        const lease = await store.acquireRevision(9)
        const keys = ['assets/first.bin', 'assets/second.bin']

        await store.readAssetAliasesByKeys('asset', keys)
        await lease.readAssetAliasesByKeys('inlay', keys)

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_acquire_revision', { revision: 9, document: rendererDocument() }],
            ['pds_read_asset_aliases_by_keys', { kind: 'asset', keys }],
            [
                'pds_read_asset_aliases_by_keys',
                { kind: 'inlay', keys, lease: 'lease-alias-batch' },
            ],
        ])
    })

    it('restores native revision-conflict errors', async () => {
        mocks.invoke.mockRejectedValue({ code: 'revision-conflict', expected: 12, actual: 13 })
        const store = new SqlitePersistentDataStore()

        await expect(store.commit({ expectedRevision: 12 })).rejects.toEqual(
            new RevisionConflictError(12, 13),
        )
    })

    it('restores native snapshot-released errors', async () => {
        mocks.invoke.mockRejectedValue(JSON.stringify({ code: 'snapshot-released' }))
        const store = new SqlitePersistentDataStore()

        await expect(store.readRoot()).rejects.toBeInstanceOf(SnapshotReleasedError)
    })

    it.each([
        { code: 'validation', message: 'request-id-integrity' },
        { code: 'store-error', message: 'disk I/O error' },
        { code: 'commit-decode', message: 'invalid commit body' },
        { code: 'schema-mismatch', message: 'invalid-lww-schema' },
    ])('restores a native $code error as an Error that keeps its code', async (native) => {
        mocks.invoke.mockRejectedValue(native)
        const store = new SqlitePersistentDataStore()

        const error = await store.readRoot().catch((value: unknown) => value)
        expect(error).toBeInstanceOf(Error)
        expect(error).toMatchObject(native)
    })

    it('cancels an in-flight native character archive operation with the same operation id', async () => {
        let rejectArchive!: (error: unknown) => void
        mocks.invoke.mockImplementation((command: string, args?: Record<string, unknown>) => {
            if (command === 'pds_archive_character') {
                return new Promise((_resolve, reject) => { rejectArchive = reject })
            }
            if (command === 'pds_cancel_character_archive_operation') {
                rejectArchive({
                    code: 'validation',
                    message: 'character archive operation cancelled',
                })
                return Promise.resolve(true)
            }
            throw new Error(`unexpected command ${command}`)
        })
        const store = new SqlitePersistentDataStore()
        const controller = new AbortController()

        const archive = store.archiveCharacter('char-a', 12, controller.signal)
        controller.abort()

        await expect(archive).rejects.toMatchObject({ name: 'AbortError' })
        const archiveArgs = mocks.invoke.mock.calls[0][1] as Record<string, unknown>
        expect(mocks.invoke.mock.calls).toEqual([
            [
                'pds_archive_character',
                {
                    characterId: 'char-a',
                    expectedRevision: 12,
                    operationId: archiveArgs.operationId,
                },
            ],
            [
                'pds_cancel_character_archive_operation',
                { operationId: archiveArgs.operationId },
            ],
        ])
    })

    it('does not start a character restore whose signal is already cancelled', async () => {
        const store = new SqlitePersistentDataStore()
        const controller = new AbortController()
        controller.abort()

        await expect(store.restoreCharacter('char-a', 12, controller.signal))
            .rejects.toMatchObject({ name: 'AbortError' })
        expect(mocks.invoke).not.toHaveBeenCalled()
    })

    it('forwards valid absolute ranges and rejects invalid ranges before native IPC', async () => {
        mocks.invoke.mockResolvedValue({ revision: 9, value: null })
        const store = new SqlitePersistentDataStore()
        const validRange = {
            characterId: 'char-a',
            conversationId: 'conv-long',
            startIndex: 127,
            limit: 2,
        }

        await store.readConversationWindow(validRange)
        expect(mocks.invoke).toHaveBeenCalledWith('pds_read_conversation_window', {
            query: validRange,
        })

        mocks.invoke.mockClear()
        await expect(store.readConversationWindow({
            ...validRange,
            startIndex: -1,
        })).rejects.toBeInstanceOf(RangeError)
        await expect(store.readConversationWindow({
            ...validRange,
            limit: 4_097,
        })).rejects.toBeInstanceOf(RangeError)
        await expect(store.readConversationWindow({
            ...validRange,
            anchorMessageId: 'msg-127',
        })).rejects.toBeInstanceOf(RangeError)
        expect(mocks.invoke).not.toHaveBeenCalled()
    })

    it('replaces a database in staged 16-character batches before committing', async () => {
        mocks.invoke
            .mockResolvedValueOnce({ stagingId: 'staging-1' })
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce({ revision: 3 })
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce({ revision: 4 })
        const database = structuredClone(fixtureDatabase)
        database.characters = Array.from({ length: 17 }, (_, index) => ({
            ...structuredClone(fixtureDatabase.characters[0]),
            chaId: `character-${index}`,
            name: `Character ${index}`,
        }))
        const { characters, botPresets, ...root } = database
        const aliases = [{
            key: 'assets/staged.bin',
            objectHash: '55'.repeat(32),
            kind: 'asset' as const,
            size: 5,
            mime: 'application/octet-stream',
            name: 'Staged',
            ext: 'bin',
        }]
        const store = new SqlitePersistentDataStore()

        await expect(store.replaceFromDatabase(database, 3, aliases)).resolves.toEqual({ revision: 4 })

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_replace_begin'],
            ['pds_replace_put_root', { stagingId: 'staging-1', root }],
            ['pds_replace_put_presets', { stagingId: 'staging-1', presets: botPresets }],
            [
                'pds_replace_add_characters',
                { stagingId: 'staging-1', characters: characters.slice(0, 16) },
            ],
            [
                'pds_replace_add_characters',
                { stagingId: 'staging-1', characters: characters.slice(16) },
            ],
            ['pds_replace_preserve_repositories', {
                stagingId: 'staging-1',
                expectedRevision: 3,
            }],
            ['pds_replace_put_asset_aliases', { stagingId: 'staging-1', aliases }],
            ['pds_replace_commit', { stagingId: 'staging-1', expectedRevision: 3 }],
        ])
    })

    it('passes owner-scoped plugin values through a staged replacement', async () => {
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pds_replace_begin') return { stagingId: 'staging-plugin-values' }
            if (command === 'pds_replace_preserve_repositories') return { revision: 4 }
            if (command === 'pds_replace_commit') return { revision: 5 }
            return undefined
        })
        const pluginStorageValues = [
            { owner: 'plugin-a', key: 'shared', value: 'a' },
            { owner: 'plugin-b', key: 'shared', value: 'b' },
        ]
        const store = new SqlitePersistentDataStore()

        await store.replaceFromDatabase(fixtureDatabase, 4, [], pluginStorageValues)

        expect(mocks.invoke).toHaveBeenCalledWith('pds_replace_put_root', expect.objectContaining({
            stagingId: 'staging-plugin-values',
            pluginStorageValues,
        }))
    })

    it('preserves active repositories after staging a database replacement', async () => {
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pds_replace_begin') return { stagingId: 'staging-cold-preserved' }
            if (command === 'pds_replace_preserve_repositories') return { revision: 7 }
            if (command === 'pds_replace_commit') return { revision: 8 }
            return undefined
        })
        const { characters, botPresets, ...root } = fixtureDatabase
        const store = new SqlitePersistentDataStore()

        await expect(store.replaceFromDatabase(fixtureDatabase, 7)).resolves.toEqual({ revision: 8 })

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_replace_begin'],
            ['pds_replace_put_root', { stagingId: 'staging-cold-preserved', root }],
            ['pds_replace_put_presets', {
                stagingId: 'staging-cold-preserved',
                presets: botPresets,
            }],
            ['pds_replace_add_characters', {
                stagingId: 'staging-cold-preserved',
                characters,
            }],
            ['pds_replace_preserve_repositories', {
                stagingId: 'staging-cold-preserved',
                expectedRevision: 7,
            }],
            ['pds_replace_commit', {
                stagingId: 'staging-cold-preserved',
                expectedRevision: 7,
            }],
        ])
    })

    it('aborts a failed staged replacement without replacing its primary error', async () => {
        const primaryError = new Error('character batch failed')
        mocks.invoke
            .mockResolvedValueOnce({ stagingId: 'staging-2' })
            .mockResolvedValueOnce(undefined)
            .mockResolvedValueOnce(undefined)
            .mockRejectedValueOnce(primaryError)
            .mockRejectedValueOnce(new Error('abort failed'))
        const store = new SqlitePersistentDataStore()
        const { characters, botPresets, ...root } = fixtureDatabase

        await expect(store.replaceFromDatabase(fixtureDatabase)).rejects.toBe(primaryError)
        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_replace_begin'],
            ['pds_replace_put_root', { stagingId: 'staging-2', root }],
            ['pds_replace_put_presets', { stagingId: 'staging-2', presets: botPresets }],
            [
                'pds_replace_add_characters',
                { stagingId: 'staging-2', characters },
            ],
            ['pds_replace_abort', { stagingId: 'staging-2' }],
        ])
    })

    it('splits staged character batches at approximately four MiB', async () => {
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pds_replace_begin') return { stagingId: 'staging-large' }
            if (command === 'pds_replace_preserve_repositories') return { revision: 4 }
            if (command === 'pds_replace_commit') return { revision: 5 }
            return undefined
        })
        const database = structuredClone(fixtureDatabase)
        database.characters = ['a', 'b'].map((suffix) => ({
            ...structuredClone(fixtureDatabase.characters[0]),
            chaId: `large-${suffix}`,
            name: suffix.repeat(2 * 1024 * 1024),
        }))
        const store = new SqlitePersistentDataStore()

        await store.replaceFromDatabase(database)

        const characterCalls = mocks.invoke.mock.calls.filter(
            ([command]) => command === 'pds_replace_add_characters',
        )
        expect(characterCalls).toHaveLength(2)
        expect(characterCalls.map(([, args]) => args.characters)).toEqual([
            database.characters.slice(0, 1),
            database.characters.slice(1),
        ])
    })

    it('forwards a lease to reads, releases it once, and rejects later reads locally', async () => {
        mocks.invoke.mockResolvedValueOnce({ lease: 'lease-7' }).mockResolvedValue(undefined)
        const store = new SqlitePersistentDataStore()
        const lease = await store.acquireRevision(7)

        expect(lease[nativePersistentRevisionLease]).toBe('lease-7')

        await lease.readRootSelection({ fields: ['username'] })
        await lease.queryPresets()
        await lease.readPreset('0')
        await lease.queryCharacters({ order: 'configured', trash: false, limit: 10 })
        await lease.readCharacter('char-a')
        await lease.queryConversations({ characterId: 'char-a', order: 'recent', limit: 10 })
        await lease.readConversation('char-a', 'conv-long')
        await lease.readConversationMetadata('char-a', 'conv-long')
        await lease.readConversationSelection('char-a', 'conv-long', ['note'], ['$counter'])
        await lease.readConversationWindow({
            characterId: 'char-a',
            conversationId: 'conv-long',
            limit: 10,
        })
        await lease.queryPluginStorage()
        await lease.queryPluginStorage('test-plugin')
        await lease.readPluginStorage('test-plugin', 'memory')
        await lease.readAssetAlias({ kind: 'asset', key: 'assets/pinned.bin' })
        await lease.listAssetAliases({ kind: 'asset', limit: 2 })
        await lease.readAssetOwnerHead({ kind: 'root-module-assets', moduleId: 'module-0' })
        await lease.readWorkingSetRootChanges!(3, 256)
        await lease.release()
        await lease.release()

        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_acquire_revision', { revision: 7, document: rendererDocument() }],
            ['pds_read_root_selection', { selection: { fields: ['username'] }, lease: 'lease-7' }],
            ['pds_query_presets', { lease: 'lease-7' }],
            ['pds_read_preset', { id: '0', lease: 'lease-7' }],
            [
                'pds_query_characters',
                { query: { order: 'configured', trash: false, limit: 10 }, lease: 'lease-7' },
            ],
            ['pds_read_character', { id: 'char-a', lease: 'lease-7' }],
            [
                'pds_query_conversations',
                {
                    query: { characterId: 'char-a', order: 'recent', limit: 10 },
                    lease: 'lease-7',
                },
            ],
            [
                'pds_read_conversation',
                { characterId: 'char-a', conversationId: 'conv-long', lease: 'lease-7' },
            ],
            [
                'pds_read_conversation_metadata',
                { characterId: 'char-a', conversationId: 'conv-long', lease: 'lease-7' },
            ],
            [
                'pds_read_conversation_selection',
                { characterId: 'char-a', conversationId: 'conv-long', fields: ['note'], scriptstateKeys: ['$counter'], lease: 'lease-7' },
            ],
            [
                'pds_read_conversation_window',
                {
                    query: { characterId: 'char-a', conversationId: 'conv-long', limit: 10 },
                    lease: 'lease-7',
                },
            ],
            ['pds_query_plugin_storage', { lease: 'lease-7' }],
            ['pds_query_plugin_storage', { lease: 'lease-7', owner: 'test-plugin' }],
            ['pds_read_plugin_storage', { owner: 'test-plugin', key: 'memory', lease: 'lease-7' }],
            [
                'pds_read_asset_alias',
                { kind: 'asset', key: 'assets/pinned.bin', lease: 'lease-7' },
            ],
            [
                'pds_list_asset_aliases',
                { query: { kind: 'asset', limit: 2 }, lease: 'lease-7' },
            ],
            [
                'pds_read_asset_owner_head',
                { owner: { kind: 'root-module-assets', moduleId: 'module-0' }, lease: 'lease-7' },
            ],
            ['pds_working_set_root_changes', { lease: 'lease-7', afterRevision: 3, limit: 256 }],
            ['pds_release_revision', { lease: 'lease-7' }],
        ])
        mocks.invoke.mockClear()
        await expect(lease.readRoot()).rejects.toBeInstanceOf(SnapshotReleasedError)
        await expect(lease.readRootSelection({ fields: ['username'] })).rejects.toBeInstanceOf(SnapshotReleasedError)
        await expect(lease.readConversationMetadata('char-a', 'conv-long')).rejects.toBeInstanceOf(
            SnapshotReleasedError,
        )
        expect(mocks.invoke).not.toHaveBeenCalled()
    })


    it('reads the root in pages under a lease of its own and builds it as the stored text parses', async () => {
        const [field, map, collection, member, value] = [0, 1, 2, 3, 4]
        const pages: Record<string, ArrayBuffer> = {
            first: nativeRootPageFrame(7, 'c1', [
                [field, '', '""', true],
                [field, '__proto__', '{"a":1}', true],
                [field, 'n', 'null', true],
                [field, '이름', '"한국어 ', false],
            ]),
            c1: nativeRootPageFrame(7, 'c2', [
                [field, '이름', '\uFEFF😀', false],
                [field, '이름', '"', true],
                [collection, 'modules', '', true],
                [member, '', '{"id":"모듈-1","v":"', false],
            ]),
            c2: nativeRootPageFrame(7, null, [
                [member, '', 'x"}', true],
                [member, '', '{"id":"m2"}', true],
                [map, 'explicitGlobalChatVariables', '', true],
                [member, '__proto__', '"v"', true],
                [member, '2', '"two"', true],
                [member, '1', 'null', true],
                [collection, 'personas', '', true],
                [map, 'protectedPresetValues', '', true],
                [field, 'b', '[]', true],
                [field, 'e', '{}', true],
            ]),
        }
        mocks.invoke.mockImplementation(async (command: string, args: { cursor?: string }) => {
            if (command === 'pds_acquire_revision') return { lease: 'lease-7', revision: 7 }
            if (command === 'pds_read_root_page') return pages[args.cursor ?? 'first']
            if (command === 'pds_release_revision') return undefined
            throw new Error(`Unexpected command ${command}`)
        })

        const read = await new SqlitePersistentDataStore().readRoot()

        const text = '{"":"","__proto__":{"a":1},"n":null,"이름":"한국어 \uFEFF😀","modules":[{"id":"모듈-1","v":"x"},{"id":"m2"}],'
            + '"explicitGlobalChatVariables":{"__proto__":"v","2":"two","1":null},"personas":[],"protectedPresetValues":{},"b":[],"e":{}}'
        expect(read.revision).toBe(7)
        expect(JSON.stringify(read.value)).toBe(JSON.stringify(JSON.parse(text)))
        expect(Object.getPrototypeOf(read.value)).toBe(Object.prototype)
        expect(mocks.invoke.mock.calls).toEqual([
            ['pds_acquire_revision', { document: rendererDocument() }],
            ['pds_read_root_page', { lease: 'lease-7' }],
            ['pds_read_root_page', { lease: 'lease-7', cursor: 'c1' }],
            ['pds_read_root_page', { lease: 'lease-7', cursor: 'c2' }],
            ['pds_release_revision', { lease: 'lease-7' }],
        ])

        pages.first = nativeRootPageFrame(7, 'v1', [[value, '', '[1,"한', false]])
        pages.v1 = nativeRootPageFrame(7, null, [[value, '', '😀"]', true]])
        await expect(new SqlitePersistentDataStore().readRoot()).resolves.toEqual({ revision: 7, value: [1, '한😀'] })
    })

    it('pins what is current in one step while a send stores between any two calls', async () => {
        let head = 7
        mocks.invoke.mockImplementation(async (command: string, args: { revision?: number, lease: string }) => {
            const revision = head++
            if (command === 'pds_read_revision') return revision
            if (command === 'pds_acquire_revision') {
                if (args.revision !== undefined && args.revision !== revision) throw { code: 'revision-conflict', expected: args.revision, actual: revision }
                return { lease: `lease-${revision}`, revision }
            }
            if (command === 'pds_read_root_page') {
                return nativeRootPageFrame(Number(args.lease.slice('lease-'.length)), null, [[0, 'username', `"Stored at ${args.lease}"`, true]])
            }
            if (command === 'pds_release_revision') return undefined
            throw new Error(`Unexpected command ${command}`)
        })
        const store = new SqlitePersistentDataStore()

        const lease = await store.acquireCurrentRevision()
        expect(lease.revision).toBe(7)
        await expect(lease.readRoot()).resolves.toEqual({ revision: 7, value: { username: 'Stored at lease-7' } })
        await expect(store.readRoot()).resolves.toEqual({ revision: 9, value: { username: 'Stored at lease-9' } })

        // A caller that needs one revision still hears that it is gone.
        const revision = await store.readRevision()
        await expect(store.acquireRevision(revision)).rejects.toMatchObject({ name: 'RevisionConflictError', expectedRevision: revision, actualRevision: revision + 1 })
    })

    it('drops a root read when its page is of another revision or its lease is released', async () => {
        let revision = 8
        let releaseDuringPage: (() => void) | undefined
        mocks.invoke.mockImplementation(async (command: string, args: { lease?: string }) => {
            if (command === 'pds_acquire_revision') return { lease: `lease-${revision}`, revision }
            if (command === 'pds_read_root_page') {
                releaseDuringPage?.()
                return nativeRootPageFrame(args.lease === 'lease-8' ? 9 : 7, null, [[0, 'username', '"synthetic"', true]])
            }
            if (command === 'pds_release_revision') return undefined
            throw new Error(`Unexpected command ${command}`)
        })
        const store = new SqlitePersistentDataStore()

        await expect(store.readRoot()).rejects.toMatchObject({ expectedRevision: 8, actualRevision: 9 })
        expect(mocks.invoke.mock.calls.map(([command]) => command)).toEqual([
            'pds_acquire_revision', 'pds_read_root_page', 'pds_release_revision',
        ])

        // A release while the last page is in flight drops the root it completes.
        revision = 7
        mocks.invoke.mockClear()
        const lease = await store.acquireRevision(7)
        releaseDuringPage = () => void lease.release()
        await expect(lease.readRoot()).rejects.toBeInstanceOf(SnapshotReleasedError)
        expect(mocks.invoke.mock.calls.filter(([command]) => command === 'pds_read_root_page')).toHaveLength(1)
    })

    it('keeps each native revision report without warning', async () => {
        const openResult = { revision: 3 }
        mocks.invoke.mockResolvedValue(openResult)
        const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
        const store = new SqlitePersistentDataStore()

        await store.open()

        expect(mocks.invoke).toHaveBeenCalledWith('pds_open', { document: rendererDocument() })
        expect(store.lastOpenResult).toEqual(openResult)
        mocks.invoke.mockResolvedValueOnce({ revision: 4 })
        await store.open()
        expect(store.lastOpenResult).toEqual({ revision: 4 })
        expect(mocks.invoke).toHaveBeenCalledTimes(2)
        expect(warn).not.toHaveBeenCalled()
        warn.mockRestore()
    })

    it('keeps a lease active and retries native cleanup after release fails', async () => {
        const releaseError = new Error('native release failed')
        let releaseCalls = 0
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pds_acquire_revision') return { lease: 'lease-retry' }
            if (command === 'pds_release_revision') {
                releaseCalls += 1
                if (releaseCalls === 1) throw releaseError
                return undefined
            }
            if (command === 'pds_read_root_page') return nativeRootPageFrame(7, null, [])
            throw new Error(`Unexpected command ${command}`)
        })
        const store = new SqlitePersistentDataStore()
        const lease = await store.acquireRevision(7)

        await expect(lease.release()).rejects.toBe(releaseError)
        await expect(lease.readRoot()).resolves.toMatchObject({ revision: 7 })
        await expect(lease.release()).resolves.toBeUndefined()
        await expect(lease.readRoot()).rejects.toBeInstanceOf(SnapshotReleasedError)
        expect(releaseCalls).toBe(2)
    })

    it('answers a read from what a command read on its lease only when every argument is the same', async () => {
        mocks.invoke.mockReset().mockImplementation(async (command: string) => ({ from: command }))
        const { heldRevisions } = new SqlitePersistentDataStore()
        const windowOf = (anchorMessageId: string, before = 0) =>
            ({ characterId: 'char-a', conversationId: 'chat', anchorMessageId, anchorOccurrence: 'first' as const, before, after: 0 })
        const request = heldRevisions.request([{ read: 'conversationMetadata', characterId: 'char-a', conversationId: 'chat' }])
        expect(request).toEqual({ lease: expect.stringMatching(/^snapshot-[0-9a-f-]{36}$/), document: rendererDocument(),
            reads: [{ read: 'conversationMetadata', characterId: 'char-a', conversationId: 'chat' }] })
        expect(heldRevisions.request([]).lease).not.toBe(request.lease)

        const lease = heldRevisions.open({ lease: request.lease, revision: 9, libraryIdentity: 'library', reads: [
            { read: 'conversationMetadata', characterId: 'char-a', conversationId: 'chat', value: { revision: 9, value: { totalMessages: 3 } } },
            { read: 'conversationMetadata', characterId: 'char-a', conversationId: 'deleted', value: null },
            { read: 'workingSetChanges', afterRevision: 7, afterKey: null, limit: 512, value: [{ kind: 'root', key1: 'username', key2: '' }] },
            { read: 'conversationWindow', query: windowOf('found'), value: { revision: 9, value: { messages: ['found'] } } },
            { read: 'conversationWindow', query: windowOf('large'), leftOut: true },
            { read: 'rootSelection', selection: { fields: ['username', 'statics'], orders: [], sizes: [], members: {} }, value: { revision: 9, fields: { username: 'held' }, orders: {}, members: {} } },
            { read: 'characterFields', id: 'char-a', fields: ['lastInteraction', 'desc'], value: { revision: 9, value: { desc: 'held' } } },
        ] })
        expect(lease.revision).toBe(9)
        expect(lease[nativePersistentRevisionLease]).toBe(request.lease)
        const held = [
            await lease.readConversationMetadata('char-a', 'chat'), await lease.readConversationMetadata('char-a', 'deleted'),
            await lease.readWorkingSetChangePage!(7, null, 512), await lease.readConversationWindow(windowOf('found')),
            await lease.readRootSelection({ fields: ['statics', 'username'] }), await lease.readCharacterFields!('char-a', ['desc', 'lastInteraction']),
        ]
        expect(held).toEqual([{ revision: 9, value: { totalMessages: 3 } }, null, [{ kind: 'root', key1: 'username', key2: '' }],
            { revision: 9, value: { messages: ['found'] } }, { revision: 9, fields: { username: 'held' }, orders: {}, members: {} },
            { revision: 9, value: { desc: 'held' } }])
        expect(mocks.invoke).not.toHaveBeenCalled()

        // A caller may change what it read, and the next read still answers what the revision holds.
        ;(held[0] as { value: { totalMessages: number } }).value.totalMessages = 4
        await expect(lease.readConversationMetadata('char-a', 'chat')).resolves.toEqual({ revision: 9, value: { totalMessages: 3 } })

        const { lease: name } = request
        const asked = async (read: () => Promise<unknown>, command: string, input: Record<string, unknown>) => {
            mocks.invoke.mockClear()
            await expect(read()).resolves.toEqual({ from: command })
            expect(mocks.invoke.mock.calls).toEqual([[command, { ...input, lease: name }]])
        }
        await asked(() => lease.readConversationWindow(windowOf('large')), 'pds_read_conversation_window', { query: windowOf('large') })
        await asked(() => lease.readConversationWindow(windowOf('found', 1)), 'pds_read_conversation_window', { query: windowOf('found', 1) })
        await asked(() => lease.readConversationMetadata('char-b', 'chat'), 'pds_read_conversation_metadata', { characterId: 'char-b', conversationId: 'chat' })
        await asked(() => lease.readWorkingSetChangePage!(6, null, 512), 'pds_working_set_change_page', { afterRevision: 6, afterKey: null, limit: 512 })
        await asked(() => lease.readRootSelection({ fields: ['username'] }), 'pds_read_root_selection', { selection: { fields: ['username'] } })
        await asked(() => lease.readRootSelection({ fields: ['username', 'statics'], orders: ['personas'] }), 'pds_read_root_selection',
            { selection: { fields: ['username', 'statics'], orders: ['personas'] } })
        await asked(() => lease.readCharacterFields!('char-a', ['desc']), 'pds_read_character', { id: 'char-a' })
        await asked(() => lease.readCharacter('char-a'), 'pds_read_character', { id: 'char-a' })

        lease.dropHeldReads!()
        await asked(() => lease.readConversationMetadata('char-a', 'chat'), 'pds_read_conversation_metadata', { characterId: 'char-a', conversationId: 'chat' })
        await lease.release()
        await expect(lease.readConversationMetadata('char-a', 'chat')).rejects.toBeInstanceOf(SnapshotReleasedError)
        expect(mocks.invoke.mock.calls.at(-1)).toEqual(['pds_release_revision', { lease: name }])
    })
})

describe('SqlitePersistentDataStore takeover of changed units', () => {
    it('applies the units of a commit without a command from the reads that the app core answers for them', async () => {
        mocks.invoke.mockReset().mockImplementation(async (command: string) => { throw new Error(`Unexpected command ${command}`) })
        const { units, reads } = takeoverReads as { units: string[]; reads: HeldRevisionQuery[] }
        const lease = new SqlitePersistentDataStore().heldRevisions.open({ lease: 'snapshot-held', revision: 9, libraryIdentity: 'library',
            reads: reads.map(query => ({ ...query, value: query.read === 'rootSelection'
                ? { revision: 9, fields: { username: 'Held name' }, orders: {}, members: {} }
                : { revision: 9, value: { lastInteraction: 900 } } })) })
        const database = { username: 'Shown name', botPresets: [], characters: [{ type: 'character', chaId: 'char-a', name: 'Synthetic', desc: 'Kept',
            lastInteraction: 1, chats: [] }] } as unknown as Database
        const baseline = captureLwwWorkingSetBaseline(database, new Map(Object.entries({ username: 'Shown name' })), null)
        await applyLwwWorkingSetUnits(database, baseline, lease, units, undefined, true)
        expect(database).toMatchObject({ username: 'Held name', characters: [{ desc: 'Kept', lastInteraction: 900 }] })
        expect(mocks.invoke.mock.calls).toEqual([])
    })
})

describe('SqlitePersistentDataStore staged replacement pieces', () => {
    const MiB = 1024 * 1024
    const stagingId = 'staging-pieces'
    const store = new SqlitePersistentDataStore()
    // Above the staging budget, so an oversized value is split into its own request as under the native limit.
    const requestLimit = 2 * STAGED_REQUEST_BYTES
    const limited = new SqlitePersistentDataStore(new NativeCommitTransport({
        windows: () => false, invoke: mocks.invoke, encode: encodeNativeCommit, shared: () => undefined, maxRequestBytes: requestLimit,
    }))
    const huge = () => 'x'.repeat(requestLimit)

    beforeEach(() => {
        mocks.invoke.mockReset()
        mocks.invoke.mockImplementation(async (command: string) => {
            if (command === 'pds_replace_begin') return { stagingId }
            if (command === 'pds_replace_preserve_repositories') return { revision: 4 }
            if (command === 'pds_replace_commit') return { revision: 5 }
            return undefined
        })
    })
    const calls = (match: (command: string) => boolean) =>
        mocks.invoke.mock.calls.filter(([command]) => match(command))

    it('stages a character above the request budget as its detail, each chat and message pages', async () => {
        const database = structuredClone(fixtureDatabase)
        const [beta, alpha, gamma] = database.characters as character[]
        const messages = ['a', 'b', 'c'].map((mark, index) => ({
            role: 'user', data: mark.repeat(1.5 * MiB), time: 1_700_000_000_000 + index,
        })) as Message[]
        alpha.chats[0].message = messages
        alpha.chats[1].message = [{ role: 'char', data: 'reply' }] as Message[]

        await store.replaceFromDatabase(database, 4)

        const { chats, ...detail } = alpha
        const [long, short] = chats.map(({ message: _message, ...conversation }) => conversation)
        const conversation = { stagingId, characterId: 'char-a' }
        expect(calls((command) => /character|conversation/.test(command))).toEqual([
            ['pds_replace_add_characters', { stagingId, characters: [beta] }],
            ['pds_replace_put_character_detail', { stagingId, detail, conversationCount: 2 }],
            ['pds_replace_put_conversation', {
                ...conversation, configuredIndex: 0, conversation: long, messageCount: 3, lastMessageTime: 1_700_000_000_002,
            }],
            ['pds_replace_add_conversation_messages', {
                ...conversation, conversationId: 'conv-long', start: 0, messages: messages.slice(0, 2),
            }],
            ['pds_replace_add_conversation_messages', {
                ...conversation, conversationId: 'conv-long', start: 2, messages: messages.slice(2),
            }],
            ['pds_replace_put_conversation', { ...conversation, configuredIndex: 1, conversation: short, messageCount: 1 }],
            ['pds_replace_add_conversation_messages', {
                ...conversation, conversationId: 'conv-short', start: 0, messages: alpha.chats[1].message,
            }],
            ['pds_replace_add_characters', { stagingId, characters: [gamma] }],
        ])
        expect(calls((command) => command === 'pds_replace_put_conversation')[1][1]).not.toHaveProperty('lastMessageTime')
    })

    it('stages presets above the request budget in append batches', async () => {
        const database = structuredClone(fixtureDatabase)
        database.botPresets = ['a', 'b', 'c'].map((mark) => ({
            id: `preset-${mark}`, name: mark, mainPrompt: mark.repeat(1.5 * MiB),
        })) as unknown as botPreset[]

        await store.replaceFromDatabase(database, 4)

        expect(calls((command) => command.includes('presets'))).toEqual([
            ['pds_replace_put_presets', { stagingId, presets: database.botPresets.slice(0, 2) }],
            ['pds_replace_add_presets', { stagingId, presets: database.botPresets.slice(2) }],
        ])
    })

    it('stages plugin values that do not fit beside the root in append batches', async () => {
        const values = ['a', 'b', 'c'].map((mark) => ({
            owner: 'synthetic-plugin', key: mark, value: mark.repeat(1.5 * MiB),
        }))

        await store.replaceFromDatabase(fixtureDatabase, 4, [], values)

        const { characters: _characters, botPresets: _presets, ...root } = fixtureDatabase
        expect(calls((command) => /root|plugin/.test(command))).toEqual([
            ['pds_replace_put_root', { stagingId, root, pluginStorageValues: [] }],
            ['pds_replace_add_plugin_storage_values', { stagingId, values: values.slice(0, 2) }],
            ['pds_replace_add_plugin_storage_values', { stagingId, values: values.slice(2) }],
        ])
    })

    it('moves the plugin storage of a root above the request budget into append batches', async () => {
        const database = structuredClone(fixtureDatabase)
        const [a, b, c] = ['a', 'b', 'c'].map((mark) => mark.repeat(1.5 * MiB))
        database.pluginCustomStorage = { a, b, c }
        database.pluginStorageMeta = { a: { plugin: 'synthetic-plugin', updatedAt: 1 }, c: { plugin: 'other-plugin', updatedAt: 2 } }

        await store.replaceFromDatabase(database, 4)

        const {
            characters: _characters, botPresets: _presets, pluginCustomStorage: _storage, pluginStorageMeta: meta, ...root
        } = database
        expect(calls((command) => /root|plugin/.test(command))).toEqual([
            ['pds_replace_put_root', { stagingId, root }],
            ['pds_replace_add_plugin_storage', { stagingId, storage: { a, b }, meta: { a: meta.a } }],
            ['pds_replace_add_plugin_storage', { stagingId, storage: { c }, meta: { c: meta.c } }],
        ])
    })

    it.each([
        ['root', 'pds_replace_put_root', (database: any) => { database.username = huge() }],
        ['preset', 'pds_replace_put_presets', (database: any) => { database.botPresets[0].mainPrompt = huge() }],
        ['character', 'pds_replace_put_character_detail', (database: any) => { database.characters[1].desc = huge() }],
        ['conversation', 'pds_replace_put_conversation', (database: any) => { database.characters[1].chats[0].note = huge() }],
        ['message', 'pds_replace_add_conversation_messages', (database: any) => {
            database.characters[1].chats[0].message[0].data = huge()
        }],
        ['plugin-value', 'pds_replace_add_plugin_storage', (database: any) => { database.pluginCustomStorage = { big: huge() } }],
        ['plugin-value', 'pds_replace_add_plugin_storage_values', () => [{ owner: 'synthetic-plugin', key: 'big', value: huge() }]],
    ] as const)('refuses a %s above the request limit with %s unsent and aborts the staging', async (kind, command, grow) => {
        const database = structuredClone(fixtureDatabase)
        const values = grow(database) as PluginStorageValue[] | undefined

        const error = await limited.replaceFromDatabase(database, 4, [], values).catch((caught) => caught)

        expect(error).toBeInstanceOf(PayloadTooLargeError)
        expect(error.kind).toBe(kind)
        expect(error.byteLength).toBeGreaterThan(requestLimit)
        const commands = mocks.invoke.mock.calls.map(([sent]) => sent)
        expect(commands).not.toContain(command)
        expect(commands).not.toContain('pds_replace_commit')
        expect(commands.at(-1)).toBe('pds_replace_abort')
    })
})
