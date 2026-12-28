import type {
    AssetAlias,
    AssetAliasIdentity,
    AssetAliasKind,
    AssetAliasListQuery,
    AssetOwnerLocator,
    CharacterPage,
    CharacterQuery,
    ConversationPage,
    ConversationQuery,
    ConversationWindow,
    ConversationWindowQuery,
    DataRevision,
    PersistentDataStore,
    PersistentRevisionLease,
    Versioned,
    WorkingSetCommit,
    CharacterDetail,
} from './persistentDataStore'
import type { StorageMutationGate } from './storageMutationGate'
import { prepareNativePersistenceValue } from './nativePersistenceValue'

export function createMutationGatedPersistentDataStore(
    store: PersistentDataStore,
    gate: StorageMutationGate,
): PersistentDataStore {
    const native = store.nativeReceive
    function queueReceiveWrite<T, R>(request: T, operation: (captured: T) => Promise<R>): Promise<R> {
        const captured = prepareNativePersistenceValue(request, 'commit')
        return gate.runWrite(() => operation(captured))
    }
    const nativeReceive: PersistentDataStore['nativeReceive'] = native ? {
        stageStored: (request, offline) => queueReceiveWrite(request, captured => native.stageStored(captured, offline)),
        recover: () => native.recover(),
        prepare: (source, nativeBaseline) => native.prepare(prepareNativePersistenceValue(source, 'commit'), nativeBaseline && prepareNativePersistenceValue(nativeBaseline, 'commit')),
        begin: (request) => queueReceiveWrite(request, captured => native.begin(captured)),
        advance: (request) => queueReceiveWrite(request, captured => native.advance(captured)),
        readPage: (request) => native.readPage(prepareNativePersistenceValue(request, 'commit')),
        acknowledgeDelivery: (request) => queueReceiveWrite(request, captured => native.acknowledgeDelivery(captured)),
        finish: (header, capability) => queueReceiveWrite({ header, capability }, captured => native.finish(captured.header, captured.capability)),
        release: (request) => queueReceiveWrite(request, captured => native.release(captured)),
        retire: (request) => queueReceiveWrite(request, captured => native.retire(captured)),
        cleanup: (capability) => queueReceiveWrite(capability, captured => native.cleanup(captured)),
    } : undefined
    const gated = {
        nativeReceive,
        messageMetadataReadMode: store.messageMetadataReadMode,
        open: () => store.open(),
        lwwBindingState: store.lwwBindingState ? () => store.lwwBindingState!() : undefined,
        lwwReadOutbox: store.lwwReadOutbox ? (request) => store.lwwReadOutbox!(request) : undefined,
        lwwCommitReplacement: store.lwwCommitReplacement ? (request) => gate.runTransition(() => store.lwwCommitReplacement!(request)) : undefined,
        lwwStageReceive: store.lwwStageReceive ? (request) => queueReceiveWrite(request, captured => store.lwwStageReceive!(captured)) : undefined,
        lwwApplyReceive: store.lwwApplyReceive ? (request) => gate.runWrite(() => store.lwwApplyReceive!(request)) : undefined,
        lwwFinishReceive: store.lwwFinishReceive ? (request) => gate.runWrite(() => store.lwwFinishReceive!(request)) : undefined,
        lwwDrainDeferred: store.lwwDrainDeferred ? (request) => gate.runWrite(() => store.lwwDrainDeferred!(request)) : undefined,

        readRoot: () => store.readRoot(),
        readRootSelection: (selection) => store.readRootSelection(selection),
        readRevision: () => store.readRevision(),
        readLibraryIdentity: store.readLibraryIdentity ? () => store.readLibraryIdentity!() : undefined,
        rebaseConversationHistory: store.rebaseConversationHistory ? (request) => store.rebaseConversationHistory!(request) : undefined,
        queryPresets: () => store.queryPresets(),
        readPreset: (id: string) => store.readPreset(id),
        queryCharacters: (input: CharacterQuery): Promise<CharacterPage> =>
            store.queryCharacters(input),
        readCharacterSummary: (id: string) => store.readCharacterSummary(id),
        readCharacter: (id: string): Promise<Versioned<CharacterDetail> | null> =>
            store.readCharacter(id),
        queryConversations: (input: ConversationQuery): Promise<ConversationPage> =>
            store.queryConversations(input),
        queryAuthorNotePresetUsage: store.queryAuthorNotePresetUsage
            ? (presetId: string) => store.queryAuthorNotePresetUsage!(presetId) : undefined,
        readConversation: (characterId, conversationId) =>
            store.readConversation(characterId, conversationId),
        readConversationMetadata: (characterId, conversationId) =>
            store.readConversationMetadata(characterId, conversationId),
        readConversationWindow: (
            input: ConversationWindowQuery,
        ): Promise<Versioned<ConversationWindow> | null> => store.readConversationWindow(input),
        queryPluginStorage: (owner) => store.queryPluginStorage(owner),
        readPluginStorage: (owner: string, key: string) => store.readPluginStorage(owner, key),
        listPluginStorage: () => store.listPluginStorage(),
        readPluginStorageValues: (query) => store.readPluginStorageValues(query),
        readConversationMessageMetadataWindow: store.readConversationMessageMetadataWindow
            ? (input) => store.readConversationMessageMetadataWindow!(input)
            : undefined,
        commitWorkingSetChangeCursor: store.commitWorkingSetChangeCursor
            ? (revision: DataRevision) => store.commitWorkingSetChangeCursor!(revision)
            : undefined,
        readAssetAlias: (identity: AssetAliasIdentity) => store.readAssetAlias(identity),
        readAssetAliasesByKeys: (kind: AssetAliasKind, keys: string[]) =>
            store.readAssetAliasesByKeys(kind, keys),
        listAssetAliases: (input: AssetAliasListQuery) => store.listAssetAliases(input),
        readAssetOwnerHead: (owner: AssetOwnerLocator) => store.readAssetOwnerHead(owner),
        commitAssetAlias: (...args: Parameters<PersistentDataStore['commitAssetAlias']>) =>
            gate.runWrite(() => store.commitAssetAlias(...args)),
        deleteAssetAlias: (identity: AssetAliasIdentity, expectedRevision: DataRevision) =>
            gate.runWrite(() => store.deleteAssetAlias(identity, expectedRevision)),
        commit: (input: WorkingSetCommit) => gate.runWrite(() => store.commit(input)),
        readNativeReceiveEvidence: store.readNativeReceiveEvidence ? (lease) => store.readNativeReceiveEvidence!(lease) : undefined,
        readConflictCopySource: store.readConflictCopySource ? (...args) => store.readConflictCopySource!(...args) : undefined,
        verifyConflictCopyTarget: store.verifyConflictCopyTarget ? (...args) => store.verifyConflictCopyTarget!(...args) : undefined,
        hydrateConflictCopy: store.hydrateConflictCopy ? (...args) => store.hydrateConflictCopy!(...args) : undefined,
        copyConflictedConversation: store.copyConflictedConversation ? (request, signal) => {
            const captured = prepareNativePersistenceValue(request, 'commit')
            return gate.runWrite(() => store.copyConflictedConversation!(captured, signal))
        } : undefined,
        archiveReconcileHistories: store.archiveReconcileHistories ? (...args) => store.archiveReconcileHistories!(...args) : undefined,
        hydrateArchiveReconcile: store.hydrateArchiveReconcile ? (...args) => store.hydrateArchiveReconcile!(...args) : undefined,
        reconcileArchivedCharacter: store.reconcileArchivedCharacter ? (request, signal) => {
            const captured = prepareNativePersistenceValue(request, 'commit')
            return gate.runWrite(() => store.reconcileArchivedCharacter!(captured, signal))
        } : undefined,
        archivePreview: (characterId: string) => store.archivePreview(characterId),
        archiveCharacter: (
            characterId: string,
            expectedRevision: DataRevision,
            signal?: AbortSignal,
        ) => gate.runWrite(() => store.archiveCharacter(characterId, expectedRevision, signal)),
        restoreCharacter: (
            characterId: string,
            expectedRevision: DataRevision,
            signal?: AbortSignal,
        ) => gate.runWrite(() => store.restoreCharacter(characterId, expectedRevision, signal)),
        stageDatabaseReplacement: store.stageDatabaseReplacement ? async (...args: Parameters<PersistentDataStore['replaceFromDatabase']>) => {
            const stage = await store.stageDatabaseReplacement!(...args)
            return {activate: () => gate.runTransition(() => stage.activate()), abort: () => stage.abort()}
        } : undefined,
        replaceFromDatabase: async (...args: Parameters<PersistentDataStore['replaceFromDatabase']>) => {
            if (!store.stageDatabaseReplacement) return gate.runTransition(() => store.replaceFromDatabase(...args))
            const stage = await store.stageDatabaseReplacement(...args)
            try { return await gate.runTransition(() => stage.activate()) }
            catch (error) { try { await stage.abort() } catch {} ; throw error }
        },
        materializeDatabase: (revision?: DataRevision) => store.materializeDatabase(revision),
        acquireRevision: (revision: DataRevision): Promise<PersistentRevisionLease> =>
            store.acquireRevision(revision),
        acquireCurrentRevision: (): Promise<PersistentRevisionLease> => store.acquireCurrentRevision(),
    } satisfies { [K in keyof PersistentDataStore]-?: PersistentDataStore[K] | undefined }
    return gated
}
