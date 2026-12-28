import { ConversationJournalConflictError } from './conversationJournalRebase'
import { getGenerationOutputPhase, recheckGenerationOutputOwners } from '../process/generationOutputPhase'
import { advancePluginStorageRemoteChanges, fenceUnknownPluginStorageDrain } from '../plugins/pluginStorageProtection'
import type { PluginStorageWriteCheck } from '../plugins/pluginStorageProtection'
import { canonicalClone, canonicalJson, canonicalValuesEqual } from './saveCoordinatorHelpers'
import { mergeUnsavedMessages } from './unsavedMessageMerge'
import {claimCommittedWorkingSetRecovery, continueCommittedWorkingSetRefresh, hasCommittedWorkingSetContinuation, hasRetryableCommittedWorkingSetContinuation, rebaseCommittedWorkingSetContinuation, registerCommittedWorkingSetContinuation} from './committedWorkingSetContinuation'
import { captureEntryValue, captureRootEntries, changedRootKeys, derivedBaselineValue, rootDraftMutations, sameEntryValue, type RootEntries } from './entryBaselines'
import { generatingConversations } from './generatingConversationRegistry'
import {
    NativeGenerationGuard,
    type NativeGenerationCloseResult,
    type NativeGenerationFenceReason,
    type NativeGenerationGuardEntry,
    type NativeGenerationGuardStatus,
    type NativeGenerationGuardTarget,
    type NativeGenerationGuardTicket,
    type NativeGenerationHoldOutcome,
    type NativeGenerationSettlement,
} from './nativeGenerationGuard'
import type { RestoredGeneration } from '../process/restoredGeneration'
import type { NativeGenerationFinishRerollRequest, NativeGenerationFinishRerollResult, NativeStreamEmotionHandler } from './nativeGeneration'
import { NATIVE_GENERATION_STATUS_WAIT_MS, nativeGenerationPreparationGuardKeys, nativeGenerationRecordGuardKeys, NativeGenerationUnknownTicketError, watchNativeGenerationBans, type NativeGenerationLiveReplyStatus, type NativeGenerationPort, type NativeGenerationProof, type NativeGenerationRouteStatus, type StalledNativeSend } from './nativeGenerationPort'
import { captureLwwWorkingSetBaseline, applyLwwWorkingSetUnits, readLwwReceiveRebaseKeys, prepareLwwReceiveDiscardBaseline, LwwWorkingSetConflictError, type LwwWorkingSetBaseline } from './lwwWorkingSetApply'
import { createNativeReceiveDriver, invalidateReceiveGaps, isLastingConflict, prepareStoredReceive, receiveFailure, sameReceiveCapability, storeBusy, type ReceiveHistory } from './nativeReceiveDriver'
import type { ReceiveProjectionScope } from './lwwWorkingSetApply'
import { canCopyReceiveEdits, prepareReceiveCopy, receiveCopyRevision } from './receiveConflictCopy'
import { PayloadTooLargeError, UnsaveableValueError } from './nativePersistenceValue'
import { captureMaterializedCharacter } from './persistentUnitCapture'
import type { NativeConflictCopyRequest, NativeReceiveCapability, NativeReceiveCompletion, NativeReceiveState } from './persistentDataStore'
import { protectedPresetGroups } from './effectiveIdentityState'
import { translatePersistentRootUnitIntents, type SelectionElsewhere } from './persistentIdentityHooks'
import type { LwwReceiveHeader, LwwStageReceive, LwwStoredReceive, LwwApplyResult, PersistentUnitMutation, ConversationMutation, WholeMessageIntent, GeneratingConversation } from './persistentDataStore'
import { isTauri } from '../platform'
import type { PersistenceCanonicalCapture } from './reactivePersistenceCapture.svelte'
import type { Chat, Database, Message, botPreset, character } from './database.svelte'
import {
    ActiveWorkingSet,
    isSameSelectedConversationTarget,
    type ActiveConversationViewportSourceListener,
    type CharacterActivationOptions,
    type NavigationOptions,
    type ConversationPublicationOptions,
    type CompleteConversationLease,
    type SelectedConversationTarget,
    type WindowedChatListEditResult,
    type WindowedConversationMutationController,
} from './activeWorkingSet.svelte'
import type { ActiveConversationMutationEvent, ActiveConversationSession } from './activeConversationSession'
import type { ConversationViewportSource } from '../conversationViewportSource'
import type {
    CharacterDetail,
    DataRevision,
    PersistentDataStore,
    PersistentRevisionLease,
    PersistentRevisionReader,
    PersistentRoot,
    PersistentConversationMetadata,
    PluginStorageMutation,
} from './persistentDataStore'
import { readCurrentRevision, RevisionConflictError } from './persistentDataStore'
import { readRootSelection, type ScopedRevisionReader } from './storeSelectors'
import type { PresetBodyScope } from './presetMutationScope'
import {
    SaveCoordinator,
    PersistentMutationFencedError,
    type CharacterAdditionRequest,
    type CapturedReceiveConversationEdits,
    type OfficialRevisionPublisher,
    type PersistentPresetMutation,
    type PersistentPresetMutationResult,
    type PersistentCharacterDetailMutation,
    type PersistentCharacterDetailOptions,
    type PersistentCharacterMutationResult,
    type PersistentDatabaseMaterializationOptions,
    type PersistentDatabaseSnapshot,
    type PersistentMutationToken,
    type PersistentSelectedConversation,
    type PersistentCompleteCharacterMutation,
    type PersistentCompleteCharacterUpsert,
    type PersistentCompleteCharacterUpsertOptions,
    type PersistentConversationReplacementResult,
    type PersistentReplacementOptions,
    type PersistentScopedReplacementOptions,
    type PreparedUnitIntent,
    type PreparedUnitPublicationLifecycle,
    type SaveCoordinatorClock,
    type SaveCoordinatorDependencies,
    type WindowedConversationPersistenceAuthority,
    readChangesSince,
} from './saveCoordinator'
import {
    type WorkingSetResidencyRegistry,
    workingSetResidency,
} from './workingSetResidency'
import {
    createCatalogCharacterStub,
    carryCatalogCharacterMetadata,
    getCatalogCharacterMetadata,
    hasIncompletePersistentWorkingSet,
    isArchivedCharacter,
    isCatalogCharacterStub,
    isWorkingSetCharacterStub,
    isCatalogPresetWorkingSet,
    lacksResidentPresetBody,
    patchWorkingSetCharacterDetail,
    projectPinnedScalableWorkingSet,
    projectScalableWorkingSetAtRevision,
} from './workingSetCatalog'
import {
    applyTargetedWorkingSetInvalidation,
    isProjectedWorkingSet,
    readWorkingSetChangeWindow,
} from './targetedWorkingSetInvalidation'
import {
    assertPinnedRevision,
    releasePersistentRevisionLease,
} from './persistentRecordIterator'
import {
    createConversationSummaryFromMetadata,
    createConversationSummaryStubFromChat,
    getConversationSummaryStub,
    isConversationSummaryStub,
    withConversationSummary,
    reconcileConversationSummaries,
} from './conversationResidency'
import { createMetadataOnlySelectedConversation, isMetadataOnlySelectedConversation } from './selectedConversationLifecycle'
import { conversationPatchKeys, unitKeysChangeDisplayedData } from './displayedDataChanges'

type CompleteCharacter = character
type RootDatabase = PersistentRoot
type UnitProjectionBaseline = Omit<LwwWorkingSetBaseline, 'characters'>

export type CommittedApplyOutcome = Readonly<{
    kind: 'committed'
    revision: DataRevision
    projection: 'applied' | 'refresh-required'
}>

export type ReplacementChangeSet = Readonly<{
    root: boolean
    presets: boolean
    pluginStorage: boolean
    characterIds: readonly string[]
    conversations: readonly Readonly<{ characterId: string; conversationId: string }>[]
    wholeLibrary: boolean
}>

export function capturePersistentRoot(database: Database): RootDatabase {
    const {
        characters: _characters,
        botPresets: _botPresets,
        pluginCustomStorage: _pluginCustomStorage,
        pluginStorageMeta: _pluginStorageMeta,
        ...root
    } = database
    if (isTauri) delete root.account
    const presetId = database.botPresets?.[database.botPresetsId]?.['id']
    const personaId = database.personas?.[database.selectedPersona]?.id
    const appearancePresetId = database.appearancePresets?.[database.appearancePresetId]?.id
    return {
        ...root,
        botPresetsId: typeof presetId === 'string' ? presetId : root.botPresetsId,
        selectedPersona: typeof personaId === 'string' ? personaId : root.selectedPersona,
        appearancePresetId: typeof appearancePresetId === 'string' ? appearancePresetId : root.appearancePresetId,
    }
}

export function capturePersistentPluginStorage(
    database: Database,
): Database['pluginCustomStorage'] | null {
    if (isCatalogPresetWorkingSet(database.botPresets)) return null
    return Object.prototype.hasOwnProperty.call(database, 'pluginCustomStorage')
        ? database.pluginCustomStorage ?? {}
        : null
}

export function capturePersistentPresets(database: Database): botPreset[] | null {
    const presets = database.botPresets ?? []
    if (isCatalogPresetWorkingSet(presets)) return null
    return presets
}

export function publishPersistentConversationReplacementToWorkingSet(
    database: Database,
    result: PersistentConversationReplacementResult,
): void {
    const character = database.characters.find(
        (candidate) => candidate.chaId === result.characterId,
    )
    if (!character || isWorkingSetCharacterStub(character)) return
    const index = character.chats.findIndex(
        (candidate) => candidate.id === result.conversationId,
    )
    if (index < 0) return
    // A metadata-only selected-conversation shell is owned by the windowed
    // authority; swapping it for a full clone would defeat eviction and
    // desynchronize the windowed baseline. Rehydration picks up the durable
    // replacement instead.
    if (isMetadataOnlySelectedConversation(character.chats[index])) return
    character.chats[index] = isConversationSummaryStub(character.chats[index])
        ? createConversationSummaryStubFromChat(
            result.characterId,
            result.conversation,
            index,
        )
        : structuredClone(result.conversation)
}

export function captureSelectedPersistentCharacter(
    database: Database,
    selectedIndex: number,
): CompleteCharacter | null {
    return database.characters[selectedIndex] ?? null
}

export function restoreStableWorkingSetSelection(
    database: Database,
    characterId: string | null,
    conversationId: string | null,
    selectCharacterIndex: (index: number) => void,
    keepArchived = false,
): void {
    if (!characterId) {
        selectCharacterIndex(-1)
        return
    }
    const characterIndex = database.characters.findIndex(
        (candidate) => candidate.chaId === characterId && (keepArchived || !isArchivedCharacter(candidate)),
    )
    if (characterIndex < 0) {
        selectCharacterIndex(-1)
        return
    }
    const character = database.characters[characterIndex]
    if (conversationId) {
        const conversationIndex = character.chats.findIndex(
            (candidate) => candidate.id === conversationId,
        )
        if (conversationIndex >= 0) character.chatPage = conversationIndex
    }
    selectCharacterIndex(characterIndex)
}

export function captureResidentPersistentCharacter(
    database: Database,
    id: string,
    residency: WorkingSetResidencyRegistry = workingSetResidency,
): CompleteCharacter | null {
    if (residency.isCharacterReleased(id)) return null
    const character = database.characters.find((candidate) => candidate.chaId === id) ?? null
    if (character && isWorkingSetCharacterStub(character)) return null
    return character
}

export function publishPersistentCharacterMutationToWorkingSet(
    database: Database,
    state: PersistentCharacterMutationResult,
    residency: WorkingSetResidencyRegistry,
    selectedIndex: number,
    selectCharacterIndex: (index: number) => void,
): void {
    const fields = database as unknown as Record<string, unknown>
    for (const mutation of state.rootMutations) {
        if (mutation.type === 'delete') delete fields[mutation.key]
        else if (!canonicalValuesEqual(fields[mutation.key], mutation.value)) fields[mutation.key] = canonicalClone(mutation.value)
    }
    const index = database.characters.findIndex(
        (candidate) => candidate.chaId === state.characterId,
    )
    if (state.kind === 'delete') {

        if (index >= 0) database.characters.splice(index, 1)
        residency.forgetCharacter(state.characterId)
        if (selectedIndex === index) selectCharacterIndex(-1)
        else if (index >= 0 && selectedIndex > index) selectCharacterIndex(selectedIndex - 1)
        return
    }
    if (!state.character) return
    if (state.kind === 'detail') {
        if (index >= 0) patchWorkingSetCharacterDetail(database.characters[index], state.character)
        return
    }

    const complete = state.character as CompleteCharacter
    const keepBounded = residency.allowsEviction && (
        state.kind === 'add' ||
        index < 0 ||
        isCatalogCharacterStub(database.characters[index]) ||
        residency.isCharacterReleased(state.characterId)
    )
    if (keepBounded) {
        const configuredIndex = index >= 0
            ? getCatalogCharacterMetadata(database.characters[index])?.configuredIndex ?? index
            : database.characters.length
        const stub = createCatalogCharacterStub({
            id: complete.chaId,
            name: complete.name,
            image: complete.image,
            configuredIndex,
            recentAt: complete.lastInteraction ?? 0,
            trashed: complete.trashTime !== undefined,
            conversationCount: complete.chats.length,
            type: complete.type,
            creatorNotes: complete.creatorNotes,
            trashTime: complete.trashTime,
        })
        if (index < 0) database.characters.push(stub)
        else database.characters[index] = stub
        residency.markCharacterReleased(state.characterId)
        return
    }
    if (index < 0) database.characters.push(complete)
    else database.characters[index] = complete
    residency.markCharacterHydrated(state.characterId)
}

export interface PersistentDataRuntimeStateAdapter {
    captureCharacters?(): readonly CompleteCharacter[]
    captureCharacterIndex?(): ReadonlyMap<string, CompleteCharacter>
    beforeCapture?(): void
    afterRemoteApply?(): void
    ensureDefaultPersona?(): boolean
    /** Received root fields take the normalized value a load gives them. */
    fillRootFieldDefaults?(fields: readonly string[]): void
    /** Root fields whose working-set value changed when stored units were projected into it. */
    afterRemoteRootChange?(fields: ReadonlySet<string>): void
    /** A received plugin record changed which plugins run or how they are loaded. */
    afterRemotePluginChange?(): void
    /** The working set now holds stored values that rendered messages of the selected conversation can show. */
    afterDisplayedDataChange?(): void
    /** An adopted native commit changed these chat variables of the selected conversation, by name. */
    afterChatVariablesChange?(keys: readonly string[]): void
    canonicalCapture?: PersistenceCanonicalCapture
    captureRoot(): RootDatabase
    capturePluginStorage?(): Database['pluginCustomStorage'] | null
    publishPluginStorageWorkingSet?(storage: Database['pluginCustomStorage']): void
    publishPluginStorageMutations?(
        mutations: readonly PluginStorageMutation[],
        keys: readonly string[],
    ): void
    capturePresetRecords?(): readonly botPreset[]
    captureDisplayPreset?(): { id: string; digest: string } | null
    capturePresets?(): botPreset[] | null
    captureSelectedCharacter(): CompleteCharacter | null
    captureCharacter(id: string): CompleteCharacter | null
    getSelectedCharacterId(): string | null | undefined
    getSelectedConversationId?(): string | null | undefined
    replaceDatabase(
        database: Database,
        activeCharacterIds?: ReadonlySet<string>,
        forceScalableProjection?: boolean,
    ): void
    publishPresetWorkingSet?(state: PersistentPresetMutationResult): void
    publishCharacterMutation?(state: PersistentCharacterMutationResult): void
    publishConversationReplacement?(result: PersistentConversationReplacementResult): void
    installCompleteDatabase?(database: Database): void
    /** An archived character is selected only with `keepArchived`. */
    restoreSelection?(characterId: string | null, conversationId: string | null, keepArchived?: boolean): void
    publishCharacter(character: CompleteCharacter): void
    publishConversation(
        characterId: string,
        conversation: Chat,
        nextCharacter?: CompleteCharacter,
        options?: ConversationPublicationOptions,
    ): void
    captureActivationRollback?(characterIds: readonly string[]): () => void
    shouldHydrateFullCharacter?(): boolean
    canReleaseConversation?(
        character: CompleteCharacter,
        conversationId: string,
        nextConversationId: string,
    ): boolean
    canUseWindowedSelectedConversation?(): boolean
    isConversationOperationActive?(): boolean
    subscribeConversationOperationActive?(listener: (active: boolean) => void): () => void
    /** The working set a targeted pass patches in place of a full reprojection. */
    captureWorkingSetDatabase?(): Database | null
    /** Host caches outside the working set that a remote change invalidates. */
    onPluginStorageChanged?(owner: string, key: string): void
    onPluginStorageAuthorityChanged?(): void
    onPluginDeviceStorageChanged?(owner?: string): void
    getGeneratingConversations?(): readonly GeneratingConversation[]
    conversationViewportRowBudget?: number
    canActivateWorkingSet?(): boolean
    /** Returns whether a send has started since the call. */
    watchForSend?(): () => boolean
    canDeactivateWorkingSet?(): boolean
    canDeactivateCharacter?(id: string): boolean
    releaseInactiveCharacter?(id: string): void
}

export interface PersistentDataRuntimeDependencies {
    store: PersistentDataStore
    state: PersistentDataRuntimeStateAdapter
    officialPublisher?: OfficialRevisionPublisher | null
    getOfficialPublisher?(): OfficialRevisionPublisher | null
    clock?: SaveCoordinatorClock
    now?(): number
    onLocalRevision?(revision: DataRevision): void
    onFlushPromise?(promise: Promise<void> | null): void
    onBackgroundError?(error: unknown): void
    onLocalSaveFailure?(error: unknown | null): void
    onWorkingSetRefreshRequired?(revision: DataRevision | null): void
    onReceiveConflictChanged?(conflict: PersistentReceiveConflict | null): void
    onDestructiveReplacementFenceChanged?(active: boolean): void
    /** Detaches the input synchronously before any asynchronous preparation. */
    prepareDatabase(database: Database): Promise<Database>
    /** Gives a stored root read by a refresh the same preparation boot applies. */
    prepareRoot?(root: PersistentRoot): Promise<PersistentRoot>
    deletedCharacterAssets?: SaveCoordinatorDependencies['deletedCharacterAssets']
    forgetStrongBans?: SaveCoordinatorDependencies['forgetStrongBans']
    diagnostics?: SaveCoordinatorDependencies['diagnostics']
    /** The native generation commands, or null where the build has none. */
    getNativeGenerationPort?(): NativeGenerationPort | null
    startNativeLiveReply?(status: NativeGenerationLiveReplyStatus, read: NativeGenerationPort['stream'], onEmotions?: NativeStreamEmotionHandler): () => void
    isNativeLiveReplyOnScreen?(target: { characterId: string; conversationId: string }): boolean
    /** The page state of a send that outlived the page which started it; `stop` cancels it as Stop does. */
    restoreGeneration?(stop: () => void): RestoredGeneration
    /** Reads of native generation state before giving up, and the first backoff delay. */
    nativeGenerationRetry?: { readonly attempts: number; readonly delayMs: number }
    /**
     * A native generation's Issued writes or a native script command's commit were adopted, reported
     * inside that adoption and so never to be awaited, or a ticket stopped being guarded, reported
     * after its adoption or release once the working set takes writes again.
     */
    onNativeGenerationSettled?(event: NativeGenerationSettledEvent): void
}

export type NativeGenerationSettledEvent =
    | { readonly at: 'issued'; readonly revision: DataRevision }
    /** A native script command's commit, made outside a generation. */
    | { readonly at: 'script'; readonly revision: DataRevision }
    | {
        readonly at: 'terminal'
        readonly revision: DataRevision
        /** The conversation the ticket generated into. */
        readonly target: GeneratingConversation
        /** Native committed a reply, in any phase. */
        readonly replyCommitted: boolean
        /** Aborted when the storage authority the ticket was reported under is replaced. */
        readonly signal: AbortSignal
    }

export interface PersistentActivatedLibraryGuard {
    complete(): void
    abortUnchanged(): Promise<void>
}

export interface ActivatedLibraryRecoveryLifecycle {
    beforeRefresh(): Promise<number | void>
    afterRefresh(): Promise<void>
}

export interface PersistentUnitIntentProjectionReceipt {
    readonly revision: DataRevision
    readonly authorityEpoch: number
    readonly target: SelectedConversationTarget | null
    readonly session: ActiveConversationSession | null
    readonly sessionVersion: number | null
    readonly generationInvalidationVersion: number | null
}

export interface PersistentUnitIntentProjectionObserver {
    beforeProjection(): void
    afterProjection(receipt: PersistentUnitIntentProjectionReceipt): void
}

export interface PersistentReceiveConflict {
    id: string
    kind: 'history-conflict' | 'history-budget' | 'archived-owner'
    canSaveSeparateCopy: boolean
    canDiscard: boolean
    operationError?: unknown
}

export interface PersistentReceiveConflictRequest {
    id: string
    action: 'save-separate-copy' | 'discard-covered-edits'
}

export interface PersistentReceiveConflictOutcome {
    kind: 'resolved' | 'conflict-changed' | 'committed-refresh-required'
}

export interface PersistentReceiveDiscardAction {
    readonly characterId: string
    readonly conversationId: string
    discard(): Promise<CommittedApplyOutcome>
}

export interface PersistentDataRuntime {
    adoptObservedRevision(revision: DataRevision): Promise<void>
    withLiveConversationWrite<T>(reason: string, operation: () => Promise<T>, saveFailed?: (error: unknown) => void): Promise<T>
    withPausedPersistentWrites<T>(reason: string, operation: (token: PersistentMutationToken) => Promise<T>): Promise<T>
    withPausedSyncBindingWrites?<T>(mode: 'resume' | 'unbind', operation: () => Promise<T>): Promise<T>
    /** Whether a receive lost its connection midway. Nothing else can commit until sync reconnects or disconnects. */
    receiveInterrupted(): Promise<boolean>
    beginActivatedLibraryGuard(token: PersistentMutationToken): PersistentActivatedLibraryGuard
    setActivatedLibraryRecoveryLifecycle(token: PersistentMutationToken, lifecycle: ActivatedLibraryRecoveryLifecycle): void
    refreshActivatedLibraryUnderPause(token: PersistentMutationToken): Promise<CommittedApplyOutcome>
    applyLwwReceive(request: LwwStageReceive, signal?: AbortSignal): Promise<LwwApplyResult | NativeReceiveCompletion>
    applyStoredLwwReceive(request: LwwStoredReceive, signal?: AbortSignal): Promise<NativeReceiveCompletion>
    captureStoredReceiveDiscard(characterId: string, conversationId: string): PersistentReceiveDiscardAction | null
    resolveStoredReceiveConflict(request: PersistentReceiveConflictRequest): Promise<PersistentReceiveConflictOutcome>
    drainLwwDeferred(expectedAuthorityEpoch?: number): Promise<void>
    commitPersistentUnitIntent(reason: string, mutations: readonly PersistentUnitMutation[], conversations?: readonly ConversationMutation[], wholeMessages?: readonly WholeMessageIntent[], projectionObserver?: PersistentUnitIntentProjectionObserver, check?: PluginStorageWriteCheck): Promise<void>
    /** Prepares at the revision the commit expects, through a reader pinned there; `null` commits nothing. */
    commitPreparedUnitIntent(reason: string, prepare: (reader: ScopedRevisionReader) => Promise<PreparedUnitIntent | null>, applyToLive?: (revision: DataRevision) => Promise<void>, lifecycle?: PreparedUnitPublicationLifecycle, write?: { projectionObserver?: PersistentUnitIntentProjectionObserver; check?: PluginStorageWriteCheck }): Promise<DataRevision | null>
    /** Those of the root fields that another writer stored and the page does not hold, with the values the page would show. */
    readSettingsChangedElsewhere(reader: ScopedRevisionReader, fields: readonly string[]): Promise<Record<string, unknown>>

    readonly store: PersistentDataStore
    readonly revision: DataRevision
    readonly mutationGeneration: number
    peekDisplayRecordRevision(characterId: string, conversationId: string): DataRevision | null
    getStorageAuthorityEpoch(): number
    assertPersistentMutationAllowed(expectedAuthorityEpoch?: number): void
    markCommittedWorkingSetRefreshRequired(revision: DataRevision, error: unknown): void
    readonly pendingWorkingSetRefreshRevision: DataRevision | null
    initializeActiveWorkingSet(database: Database): Promise<void>
    expirePersistentTrash(now?: number): Promise<number>
    refreshActiveWorkingSetFromStore(revision: DataRevision): Promise<CommittedApplyOutcome>
    retryCommittedWorkingSetRefresh(): Promise<CommittedApplyOutcome | null>
    runStorageOnlyMutation(
        operation: (expectedRevision: DataRevision) => Promise<DataRevision>,
    ): Promise<void>
    markPersistentDataDirty(estimatedBytes: number): void
    flushPendingData(reason: string): Promise<void>
    flushPendingDataLocally(reason: string): Promise<void>
    /** A local flush at a generation checkpoint; false when a storage failure took the background save path. */
    flushPendingDataLocallyForCheckpoint(reason: string, untilSettled?: boolean): Promise<boolean>
    /** Whether complete conversations are saved against immutable captured values. */
    capturesImmutableCharacters(): boolean
    /** Unacknowledged conversation mutation events and the age of the oldest, for diagnostics. */
    pendingConversationMutationDiagnostics(): { pendingEvents: number; unacknowledgedMs?: number }
    acknowledgeGenerationCompletion(expectedAuthorityEpoch?: number): Promise<void>
    commitCharacterAddition(
        request: CharacterAdditionRequest,
        reason: string,
    ): Promise<void>
    activateCharacter(
        id: string,
        options?: CharacterActivationOptions,
    ): Promise<boolean>
    activateConversation(id: string, options?: NavigationOptions): Promise<boolean>
    getActiveConversationSession(): ActiveConversationSession | null
    getSelectedConversationMode(): 'complete' | 'windowed' | null
    getActiveConversationViewportSource(): ConversationViewportSource | null
    subscribeActiveConversationViewportSource(
        listener: ActiveConversationViewportSourceListener,
    ): () => void
    captureSelectedConversationTarget(): SelectedConversationTarget | null
    captureSelectedConversationAuthority(): WindowedConversationPersistenceAuthority | null
    recordSelectedCharacterLastInteraction(authority: WindowedConversationPersistenceAuthority, before: number | undefined, after: number): boolean
    captureWindowedMessageMutation(target: SelectedConversationTarget, absoluteIndex: number, evidence: Readonly<Message>): Promise<WindowedConversationMutationController | null>
    acquireCompleteConversation(
        reason: string,
        target?: SelectedConversationTarget | null,
        assertPublicationAllowed?: () => void,
    ): Promise<CompleteConversationLease>
    captureWindowedConversationMutationController(
        target: SelectedConversationTarget,
        chat: Chat,
        absoluteStartIndex: number,
    ): WindowedConversationMutationController | null
    editWindowedChatList(
        target: SelectedConversationTarget,
        edit: (character: character) => string | null | false,
    ): WindowedChatListEditResult
    tryDemoteSelectedConversation(
        target?: SelectedConversationTarget | null,
    ): boolean
    refreshSelectedConversationAfterReplacement(
        target: SelectedConversationTarget,
        expectedSession: ActiveConversationSession,
    ): boolean
    invalidateActiveConversationSession(): void
    deactivateActiveWorkingSet(): Promise<boolean>
    reconcileActiveCharacterIds(
        database: Database,
        selectedCharacterId: string | null,
    ): ReadonlySet<string>
    getNavigationGeneration(): number
    fenceNavigation(): number
    invalidateNavigation(): void
    replacePersistentDatabase(
        database: Database,
        reason: string,
        options?: PersistentReplacementOptions,
    ): Promise<CommittedApplyOutcome>
    mutatePersistentPluginStorage(
        reason: string,
        mutations: readonly PluginStorageMutation[],
        check?: PluginStorageWriteCheck,
    ): Promise<void>
    mutatePersistentPresets(
        reason: string,
        mutate: PersistentPresetMutation,
        bodies?: PresetBodyScope,
    ): Promise<void>
    appendPersistentRootModule(
        reason: string,
        input: import('./saveCoordinator').PersistentRootModuleAppend,
        signal?: AbortSignal,
    ): Promise<void>
    mutateConversationBinding(
        characterId: string,
        conversationId: string,
        patch: import('./conversationBinding').ConversationBindingPatch,
        publish: (committedPatch: import('./conversationBinding').ConversationBindingPatch) => void,
        expected?: import('./conversationBinding').ConversationBindingPatch,
    ): Promise<void>
    /** Edits fields of a character's own record without reading its conversations; see `SaveCoordinator.mutateCharacterDetailFields`. */
    mutateCharacterDetailFields(
        characterId: string,
        reason: string,
        mutate: import('./saveCoordinator').CharacterDetailFieldsMutation,
        readResident: import('./saveCoordinator').ResidentCharacterRecord,
    ): Promise<boolean>
    mutatePersistentCharacterDetail<Order extends boolean = false>(
        characterId: string,
        reason: string,
        mutate: PersistentCharacterDetailMutation<Order>,
        options?: PersistentCharacterDetailOptions<Order>,
    ): Promise<boolean>
    deletePersistentCharacters(
        characterIds: readonly string[],
        reason: string,
    ): Promise<number>
    replacePersistentCompleteCharacter(
        characterId: string,
        reason: string,
        mutate: PersistentCompleteCharacterMutation,
        options?: PersistentScopedReplacementOptions,
    ): Promise<boolean>
    replacePersistentConversation(
        characterId: string,
        conversationId: string,
        reason: string,
        replacement: Chat,
        options?: PersistentScopedReplacementOptions,
    ): Promise<boolean>
    upsertPersistentCompleteCharacter(
        characterId: string,
        reason: string,
        createOrMutate: PersistentCompleteCharacterUpsert,
        options?: PersistentCompleteCharacterUpsertOptions,
    ): Promise<boolean>
    readPersistentCharacterDetail(
        characterId: string,
        reason: string,
    ): Promise<CharacterDetail | null>
    readPersistentCompleteCharacter(
        characterId: string,
        reason: string,
    ): Promise<CompleteCharacter | null>
    readPersistentConversation(
        characterId: string,
        conversationId: string,
        reason: string,
    ): Promise<Chat | null>
    readPersistentConversationAt(
        characterId: string,
        orderedPosition: number,
        reason: string,
    ): Promise<Chat | null>
    readPersistentSelectedConversation(
        characterId: string,
        reason: string,
    ): Promise<PersistentSelectedConversation | null>
    capturePersistentMutationToken(
        reason: string,
        options?: { publishOfficial?: boolean },
    ): Promise<PersistentMutationToken>
    /** A revision committed while this fence is held is reported as a local revision on release. */
    acquireDestructiveReplacementFence(
        expected: PersistentMutationToken,
    ): Promise<PersistentDestructiveReplacementFence>
    acquireCommittedWorkingSetRefreshFence(): Promise<PersistentDestructiveReplacementFence>
    materializePersistentDatabaseSnapshot(reason: string): Promise<Database>
    materializePersistentDatabaseSnapshotWithRevision(
        reason: string,
        options?: PersistentDatabaseMaterializationOptions,
    ): Promise<PersistentDatabaseSnapshot>
    releaseInactiveWorkingSet(
        canRelease?: () => boolean | Promise<boolean>,
        isCurrent?: () => boolean,
    ): Promise<boolean>
    publishCurrentOfficialRevision(): Promise<void>
    hasPendingOfficialPublication(): boolean

    /**
     * Guards a native generation's target from install until its committed state is
     * adopted. Synchronous, so it can run inside the paused-writes callback before execute.
     */
    assertNativeGenerationPreparationCurrent(token: PersistentMutationToken): void
    installNativeGenerationGuard(ticket: NativeGenerationGuardTicket, target: NativeGenerationGuardTarget, effectKeys?: readonly string[]): void
    setNativeGenerationEffectKeys(ticket: NativeGenerationGuardTicket, effectKeys: readonly string[]): boolean
    /** Starts the display reader after the local route projects the Issued commit. */
    followNativeGenerationStream(status: NativeGenerationRouteStatus, onEmotions?: NativeStreamEmotionHandler): void
    /** Brings in what native stored up to `revision` for a send that still runs. */
    followNativeGenerationCommit(ticket: NativeGenerationGuardTicket, revision: DataRevision): void
    /** Records a status; a settled one releases the ticket, after adopting its committed output. Never call it inside the save queue. */
    settleNativeGeneration(status: NativeGenerationRouteStatus): Promise<NativeGenerationSettlement>
    /**
     * Takes over a send of this page that native could not settle in this process. Its conversation stays guarded until
     * native does, and the send itself can end.
     */
    followStalledNativeGeneration(status: NativeGenerationRouteStatus): void
    /** A detached page gets pending only before dispatch, so it can resume outside the save queue. */
    finishNativeReroll(request: NativeGenerationFinishRerollRequest, authorityEpoch: number, isCurrent: () => boolean | 'detached'): Promise<NativeGenerationFinishRerollResult>
    /** Projects a proof's units into the working set in the save queue, without flushing first. */
    adoptNativeGenerationCommit(proof: NativeGenerationProof, beforeNewerReply?: () => Promise<void>): Promise<void>
    /** The same adoption from inside the paused-writes callback that owns the token. */
    adoptNativeGenerationCommitInQueue(token: PersistentMutationToken, proof: NativeGenerationProof): Promise<void>
    /**
     * Projects a native script command's commit into the working set from inside the paused-writes
     * callback that owns the token, and announces it as an edit; resolves to the revision the working
     * set is then at. Throws, having adopted nothing, when the storage authority or the library changed
     * or when unsaved state of the target cannot be placed on the commit.
     */
    adoptNativeScriptCommitInQueue(token: PersistentMutationToken, commit: NativeScriptCommit): Promise<DataRevision>
    /** Requires a working-set refresh, which loads a script commit that was not adopted, and announces the commit after it. */
    requireNativeScriptCommitRefresh(commit: NativeScriptCommit, error: unknown): void
    /** Cancels every guarded ticket and waits up to the bound for settlement, then fences the rest. */
    closeNativeGenerations(boundMs: number): Promise<NativeGenerationCloseResult>
    getNativeGenerationGuards(): NativeGenerationGuardEntry[]
    /** The present moment, for a write that must know later whether it began beside a native generation. */
    markNativeGenerations(): number
    /** The reply that a native generation stored in the conversation, when one guards it now or did since the mark. */
    getNativeReplySince(target: NativeGenerationGuardTarget, mark: number): NativeStoredReply | undefined
    /** Waits until no native generation runs in the conversation. */
    waitForNativeGenerationTarget(target: NativeGenerationGuardTarget): Promise<NativeGenerationHoldOutcome>
    /** Resolves once native tried to settle a send that an ended process left in the conversation, and could not. */
    waitForStalledNativeRecovery(target: NativeGenerationGuardTarget): Promise<StalledNativeSend>
    /** What native last said about such a send in the conversation. */
    getStalledNativeSend(target: NativeGenerationGuardTarget): StalledNativeSend | undefined
    /** Adopts what a native generation in the conversation stored so far. Never call it inside the save queue. */
    adoptNativeTargetCommits(target: NativeGenerationGuardTarget): Promise<NativeGenerationHoldOutcome>
}

/**
 * One revision a native script command committed outside a generation, with what it was called with.
 * The caller flushed pending data before the call and passed the revision it reached.
 */
export interface NativeScriptCommit {
    /** The conversation the script ran in. */
    readonly characterId: string
    readonly conversationId: string
    /** The revision the command was built on. */
    readonly expectedRevision: DataRevision
    readonly libraryIdentity: string
    /** The sync binding the command was called under; native refuses another, so adoption does not check it. */
    readonly bindingAuthority: string
    /** The storage authority epoch when `expectedRevision` was read. */
    readonly authorityEpoch: number
    /** The revision native committed. */
    readonly revision: DataRevision
    readonly affectedUnitKeys: readonly string[]
}

/** Why a native generation's committed state could not be adopted into the working set. */
export class NativeGenerationAdoptionError extends Error {
    constructor(readonly reason: 'unguarded' | 'proof-mismatch' | 'library-changed' | 'unplaceable-edit' | 'windowed-journal' | 'fenced', message = `Native generation adoption failed: ${reason}`) {
        super(message)
        this.name = 'NativeGenerationAdoptionError'
    }
}

export interface PersistentDestructiveReplacementFence {
    /** Revision the working set is pinned to while the fence is held. */
    readonly revision: DataRevision
    refreshCommittedWorkingSet(
        revision: DataRevision,
        options?: PersistentCommittedWorkingSetRefreshOptions,
    ): Promise<CommittedApplyOutcome>
    release(options?: { verifyStoreRevision: boolean }): void | Promise<void>
}

export interface PersistentCommittedWorkingSetRefreshOptions {
    forceScalableProjection?: boolean
    changeSet?: ReplacementChangeSet
    /** For a known local successor which did not edit the selected conversation. */
    unchangedSelectedConversation?: Pick<SelectedConversationTarget, 'characterId' | 'conversationId'>
}

function unitIntentAffectedKeys(mutations: readonly PersistentUnitMutation[], conversations: readonly ConversationMutation[]): string[] {
    const affectedKeys = mutations.map((value) => value.key)
    for (const value of conversations) {
        if (value.type === 'delete') affectedKeys.push(JSON.stringify(['exists', 'conversation', value.characterId, value.conversationId]))
        else if (value.type === 'reorder') affectedKeys.push(JSON.stringify(['order', 'conversations', value.characterId]))
        else if (!value.patch || value.messages.length || value.deleteCount) {
            affectedKeys.push(JSON.stringify(['messages', value.characterId, value.conversationId]))
        }
    }
    affectedKeys.push(...conversationPatchKeys(conversations))
    return affectedKeys
}

interface NativeStoredReply {
    readonly messageId: string
    /** The revision at which the working set took the row as it is stored. */
    readonly revision: DataRevision
}

const nativeTicketId = (ticket: NativeGenerationGuardTicket) => JSON.stringify([ticket.epoch, ticket.sequence])

function createDynamicOfficialPublisher(
    getPublisher: () => OfficialRevisionPublisher | null,
): OfficialRevisionPublisher {
    return {
        async pin(revision) {
            const publisher = getPublisher()
            if (!publisher) {
                return {
                    publish: async () => undefined,
                    dispose: async () => undefined,
                }
            }
            return publisher.pin(revision)
        },
    }
}

export function createPersistentDataRuntime(
    dependencies: PersistentDataRuntimeDependencies,
): PersistentDataRuntime {
    let workingSet: ActiveWorkingSet
    let activatedLibraryGuard: { owner: symbol; ready: boolean; lifecycle?: ActivatedLibraryRecoveryLifecycle } | null = null
    let committedWorkingSetRecovery: Promise<CommittedApplyOutcome | null> | null = null
    let receivingNative = false
    const startRecovery = <T extends CommittedApplyOutcome | null>(start: () => Promise<T>): Promise<T> => {
        const promise = Promise.resolve().then(start)
        committedWorkingSetRecovery = promise
        const clear = () => { if (committedWorkingSetRecovery === promise) committedWorkingSetRecovery = null }
        void promise.then(clear, clear)
        return promise
    }
    type ReceiveAction = PersistentReceiveDiscardAction & { saveCopy?(): Promise<CommittedApplyOutcome> }
    let receiveConflict: { id: string; action: ReceiveAction } | null = null
    const publishReceiveConflict = (kind?: PersistentReceiveConflict['kind'], action?: ReceiveAction | null, failed = false) => {
        if (!action && !receiveConflict) return
        receiveConflict = action ? { id: crypto.randomUUID(), action } : null
        try {
            dependencies.onReceiveConflictChanged?.(receiveConflict && kind
                ? { id: receiveConflict.id, kind, canSaveSeparateCopy: !!action?.saveCopy, canDiscard: true,
                    ...(failed ? { operationError: true } : {}) } : null)
        } catch (error) { dependencies.onBackgroundError?.(error) }
    }
    let pendingStoredReceiveRecovery: {
        /** The receive is projected, and only a native reply that settled behind it is still to be adopted. */
        readonly received: boolean
        retry(): Promise<CommittedApplyOutcome>
        captureDiscard(characterId: string, conversationId: string): PersistentReceiveDiscardAction | null
    } | null = null
    let pendingRefreshChangeSet: ReplacementChangeSet | null = null
    /** A receive was refused for good, so only a reload shows the rows it stored. */
    let refusedReceive = false
    const captureChanges = (changes: Partial<ReplacementChangeSet>): ReplacementChangeSet => ({
        root: changes.root ?? false,
        presets: changes.presets ?? false,
        pluginStorage: changes.pluginStorage ?? false,
        wholeLibrary: changes.wholeLibrary ?? false,
        characterIds: [...(changes.characterIds ?? [])],
        conversations: (changes.conversations ?? []).map((target) => ({ ...target })),
    })
    const publishCommittedProjection = (
        changes: Partial<ReplacementChangeSet>,
        publish: () => void,
    ): void => {
        try {
            publish()
        } catch (error) {
            pendingRefreshChangeSet = pendingRefreshChangeSet
                ? captureChanges({ wholeLibrary: true })
                : captureChanges(changes)
            coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, error)
        }
    }
    // Native generation tickets this runtime guards: what their adoption rechecks, and the
    // windowed baseline a journal edit held on the target is rebased from.
    interface NativeTicketRecord {
        readonly target: NativeGenerationGuardTarget
        authorityEpoch: number
        readonly library: Promise<string | undefined>
        issued: boolean
        /** The revision through which the working set holds this ticket's commits. */
        adopted: DataRevision
        /** Units of other writers whose revision the working set passed before it took them. */
        readonly owed: Set<string>
        /** Whether the reply is still to be added below the last row. A streamed one has its place from its first text. */
        reply?: 'awaited' | 'placed'
        restored?: 'following' | 'reroll'
        pin: Promise<PersistentRevisionLease | null> | null
        /** The windowed baseline revision `pin` leases, or null while the target is not the windowed selection. */
        pinRevision: DataRevision | null
        releaseLiveReply?: () => void
        unwatchBans?: () => void
        page?: RestoredGeneration
        /** Set for a send that no longer runs and that native has not settled yet. */
        stalled?: { reached: Promise<StalledNativeSend>; report(outcome: StalledNativeSend): void; outcome?: StalledNativeSend; replaced?: boolean }
    }
    const nativeTickets = new Map<string, NativeTicketRecord>()
    /** The reply that the last ticket of each conversation stored. */
    const nativeReplies = new Map<string, NativeStoredReply>()
    const nativeReplyKey = ({ characterId, conversationId }: NativeGenerationGuardTarget) => JSON.stringify([characterId, conversationId])
    /**
     * Tickets a refresh retry adopts again: fenced ones, with the status, failure and reason of
     * their last fence, and held ones a write that lost the race to them twice is fenced behind.
     */
    const nativeRecoveries = new Map<string, {
        status: NativeGenerationRouteStatus | null
        error: unknown
        reason: NativeGenerationFenceReason | 'conflict'
    }>()
    /** The failure a fence raised outside an adoption carries instead of a generic one. */
    let nativeFenceCause: { error: unknown } | null = null
    /** Native's ticket list could not be read after a reload, with the last failure. */
    let nativeReinstallFailure: { error: unknown } | null = null
    const nativeRetryAttempts = Math.max(1, dependencies.nativeGenerationRetry?.attempts ?? 4)
    const nativeRetryDelayMs = Math.max(0, dependencies.nativeGenerationRetry?.delayMs ?? 500)
    const waitForNativeRetry = (attempt: number) => new Promise<void>((resolve) => {
        const delay = nativeRetryDelayMs * 2 ** attempt
        if (dependencies.clock) dependencies.clock.setTimeout(resolve, delay)
        else setTimeout(resolve, delay)
    })
    let nativeRecoveryOwner: symbol | null = null
    let adoptingNativeTarget: NativeGenerationGuardTarget | null = null
    const requireNativePort = (): NativeGenerationPort => {
        const port = dependencies.getNativeGenerationPort?.()
        if (!port) throw new Error('Native generation is unavailable')
        return port
    }
    // `onBackgroundError` shows an alert, which helps nobody when nothing was lost.
    const logBackgroundError = (error: unknown) => console.error('Background data work failed', error)
    const releaseLease = (lease: PersistentRevisionLease | null | undefined) => {
        if (lease) void releasePersistentRevisionLease(lease).catch(logBackgroundError)
    }
    const recordNativeTicket = (ticket: NativeGenerationGuardTicket, target: NativeGenerationGuardTarget) => {
        const id = nativeTicketId(ticket)
        if (nativeTickets.has(id)) return
        const library = Promise.resolve().then(() => dependencies.store.readLibraryIdentity?.())
        library.catch(() => undefined)
        const record: NativeTicketRecord = {
            target: { characterId: target.characterId, conversationId: target.conversationId },
            authorityEpoch: coordinator.storageAuthorityEpoch, library, issued: false, adopted: coordinator.revision, owed: new Set(),
            pin: null, pinRevision: null,
        }
        nativeTickets.set(id, record)
        nativeReplies.delete(nativeReplyKey(target))
        // A superseded baseline can no longer be leased, and native may commit before an edit is recorded.
        pinNativeBaseline(record)
    }
    /** Leases the target's current windowed baseline, which a held journal edit is rebased from. */
    const pinNativeBaseline = (record: NativeTicketRecord) => {
        const { characterId, conversationId } = record.target
        const revision = coordinator.windowedSelectedConversationBaselineRevision(characterId, conversationId)
        if (revision === record.pinRevision) return
        const previous = record.pin
        record.pinRevision = revision
        if (revision === null) {
            record.pin = null
            void previous?.then(releaseLease)
            return
        }
        const pin: Promise<PersistentRevisionLease | null> = (async () => {
            try {
                const lease = await dependencies.store.acquireRevision(revision)
                if (record.pin === pin && [...nativeTickets.values()].includes(record) &&
                    coordinator.windowedSelectedConversationBaselineRevision(characterId, conversationId) === revision) return lease
                releaseLease(lease)
            } catch {
                // Without the baseline, adopting over a held journal edit fences instead.
            }
            return null
        })()
        record.pin = pin
        void previous?.then(releaseLease)
    }
    /** The pin follows the windowed baseline while the store head still equals it. */
    const repinNativeBaselines = () => {
        if (adoptingNativeTarget) return
        for (const record of nativeTickets.values()) pinNativeBaseline(record)
    }
    const releaseNativeObservers = (record: NativeTicketRecord) => {
        record.releaseLiveReply?.()
        record.unwatchBans?.()
        record.unwatchBans = undefined
        record.page?.release()
    }
    const pruneNativeTickets = () => {
        const guarded = new Set(nativeGuard.snapshot().map((entry) => nativeTicketId(entry.ticket)))
        for (const [id, record] of nativeTickets) {
            if (guarded.has(id)) continue
            releaseNativeObservers(record)
            void record.pin?.then(releaseLease)
            record.pin = null
            record.pinRevision = null
            nativeTickets.delete(id)
            nativeRecoveries.delete(id)
        }
    }
    /** Ends the reports of settled tickets still waiting for their conversation, per storage authority. */
    const nativeSettlementScopes = new Map<number, AbortController>()
    const releaseStaleNativeLiveReplies = (currentAuthority?: number) => {
        for (const record of nativeTickets.values()) {
            if (record.authorityEpoch !== currentAuthority) releaseNativeObservers(record)
        }
        for (const [authorityEpoch, scope] of nativeSettlementScopes) {
            if (authorityEpoch === currentAuthority) continue
            nativeSettlementScopes.delete(authorityEpoch)
            scope.abort()
        }
    }
    const nativeSettlementSignal = () => {
        const authorityEpoch = coordinator.storageAuthorityEpoch
        let scope = nativeSettlementScopes.get(authorityEpoch)
        if (!scope) nativeSettlementScopes.set(authorityEpoch, scope = new AbortController())
        return scope.signal
    }
    const reportNativeGeneration = (event: NativeGenerationSettledEvent) => {
        void coordinator.deferNativeCommitPublication(event.revision).catch((error) => dependencies.onBackgroundError?.(error))
        try { dependencies.onNativeGenerationSettled?.(event) }
        catch (error) { dependencies.onBackgroundError?.(error) }
    }
    /** Tickets no longer guarded and not yet reported, with their conversation and whether native committed a reply. */
    const settledNativeTickets = new Map<string, { target: GeneratingConversation; replyCommitted: boolean }>()
    const recordNativeSettlement = (
        guarded: Pick<NativeGenerationRouteStatus, 'ticket' | 'characterId' | 'conversationId'>,
        replyCommitted: boolean,
    ) => {
        const id = nativeTicketId(guarded.ticket)
        const target = { characterId: guarded.characterId, conversationId: guarded.conversationId }
        settledNativeTickets.set(id, { target, replyCommitted: replyCommitted || settledNativeTickets.get(id)?.replyCommitted === true })
    }
    /** Reports settled tickets once the working set takes writes again, so their deferred receives can drain. */
    const reportNativeSettlements = () => {
        if (coordinator.pendingWorkingSetRefreshRevision !== null || coordinator.hasDestructiveReplacementFence) return
        for (const [id, { target, replyCommitted }] of settledNativeTickets) {
            settledNativeTickets.delete(id)
            reportNativeGeneration({ revision: coordinator.revision, at: 'terminal', target, replyCommitted, signal: nativeSettlementSignal() })
        }
    }
    const trackNative = <T>(promise: Promise<T>): Promise<T> => {
        const settled = () => {
            pruneNativeTickets()
            reportNativeSettlements()
        }
        void promise.then(settled, settled)
        return promise
    }
    const nativeGuard: NativeGenerationGuard<NativeGenerationRouteStatus> = new NativeGenerationGuard<NativeGenerationRouteStatus>({
        cancel: (ticket) => requireNativePort().cancel(ticket, 'lifecycle'),
        adopt: async (status) => {
            // Read before any await: a retry under the committed-refresh fence sets it for this call only.
            const owner = nativeRecoveryOwner
            const record = nativeTickets.get(nativeTicketId(status.ticket))
            // A lost acknowledgement can clear the pending flag even though adoption still needs the receipt.
            if (status.rerollPending && record?.restored) record.restored = 'reroll'
            // Nothing of the send is in the library the working set shows now, and native proves nothing for it.
            if (record?.stalled?.replaced) return recordNativeSettlement(status, false)
            const proof = await requireNativePort().proof(status.ticket)
            if (nativeTicketId(proof.ticket) !== nativeTicketId(status.ticket) || !endedNativeProof(proof) ||
                (status.committedRevision != null && proof.revision < status.committedRevision)) {
                throw new NativeGenerationAdoptionError('proof-mismatch')
            }
            if (owner) await adoptNativeCommit(proof, { owner })
            else await coordinator.enqueueWithoutFlush(() => adoptNativeCommit(proof, {}))
            recordNativeSettlement(status, status.output === 'committed')
        },
        catchUp: (ticket, revision) => catchUpNativeGeneration(ticket, revision),
        fence: (event) => {
            const error = event.error ?? nativeFenceCause?.error
            nativeRecoveries.set(nativeTicketId(event.ticket), { status: event.status, error, reason: event.reason })
            const committed = event.status?.committedRevision
            // The receive still owns the old baseline and epoch. Keep the newer revision as a refresh minimum only.
            coordinator.markCommittedWorkingSetRefreshRequired(
                typeof committed === 'number' ? Math.max(coordinator.revision, committed) : coordinator.revision,
                error ?? new NativeGenerationAdoptionError('fenced', `Native generation was fenced: ${event.reason}`),
                receivingNative || pendingStoredReceiveRecovery !== null,
            )
        },
        onError: (error) => dependencies.onBackgroundError?.(error),
    })
    const endedNativeProof = (proof: NativeGenerationProof) => proof.at !== 'preparing' && proof.at !== 'issued'
    /** Running tickets whose commits are being adopted for writes that met them, with the newest revision one met. */
    const nativeCatchUps = new Map<string, { through: DataRevision }>()
    const catchUpNativeGeneration = (ticket: NativeGenerationGuardTicket, revision: DataRevision) => {
        const id = nativeTicketId(ticket)
        const running = nativeCatchUps.get(id)
        if (running) {
            running.through = Math.max(running.through, revision)
            return
        }
        const met = { through: revision }
        nativeCatchUps.set(id, met)
        void (async () => {
            try {
                const record = nativeTickets.get(id)
                for (let failures = 0; record;) {
                    if (nativeGuard.snapshot().find((entry) => nativeTicketId(entry.ticket) === id)?.state !== 'holding') return
                    if (record.adopted >= met.through) return nativeGuard.releaseAdoptedConflicts(ticket, record.adopted)
                    try {
                        const proof = await requireNativePort().proof(ticket)
                        if (nativeTicketId(proof.ticket) !== id) throw new NativeGenerationAdoptionError('proof-mismatch')
                        // The settlement of an ended ticket adopts it and then releases these writes.
                        if (endedNativeProof(proof)) return
                        await coordinator.enqueueWithoutFlush(() => adoptNativeCommit(proof, { foreign: true }))
                        failures = 0
                    } catch (error) {
                        if (++failures >= nativeRetryAttempts) throw error
                        await waitForNativeRetry(failures - 1)
                    }
                }
            } finally {
                nativeCatchUps.delete(id)
            }
        })().catch((error) => dependencies.onBackgroundError?.(error))
    }
    /** An edit of a guarded target pins the baseline it was made against. */
    const pinRecordedConversationMutation = (event: ActiveConversationMutationEvent) => {
        for (const record of nativeTickets.values()) {
            if (record.target.characterId === event.characterId && record.target.conversationId === event.conversationId) pinNativeBaseline(record)
        }
    }
    const acquireNativeAdoptionLease = async (minimum: DataRevision): Promise<PersistentRevisionLease> => {
        const lease = await dependencies.store.acquireCurrentRevision()
        if (lease.revision >= minimum) return lease
        releaseLease(lease)
        throw new RevisionConflictError(minimum, lease.revision)
    }
    /** Puts the target's unsaved message edits onto the committed history in the projection's own turn. */
    const planTargetMessages = async (
        database: Database,
        baseline: ReturnType<typeof captureLwwWorkingSetBaseline>,
        reader: PersistentRevisionReader,
        target: NativeGenerationGuardTarget,
        rebased: { session?: ActiveConversationSession } | null,
        replyId?: string,
    ): Promise<PersistentUnitIntentProjectionObserver | null> => {
        const owner = database.characters.find((value) => value.chaId === target.characterId)
        const live = owner && !isWorkingSetCharacterStub(owner)
            ? owner.chats.find((value) => value.id === target.conversationId) : undefined
        const before = baseline.characters.find((value) => value.chaId === target.characterId)
            ?.chats.find((value) => value.id === target.conversationId)
        if (!live || !before || !Object.hasOwn(before, 'message') || !Object.prototype.propertyIsEnumerable.call(live, 'message')) return null
        const committed = await reader.readConversation(target.characterId, target.conversationId)
        const unsaved = () => canonicalJson(live.message) !== canonicalJson(before.message)
        if (!committed) {
            if (unsaved()) throw new NativeGenerationAdoptionError('unplaceable-edit')
            return null
        }
        return {
            beforeProjection() {
                const session = workingSet.activeConversationSession
                // The projection then sees changed rows and only moves the baseline to the committed ones.
                if (rebased && session?.matchesConversation(target.characterId, live)) {
                    // A running script or an open editor keeps its session.
                    coordinator.rebaseCompleteConversation(session, before, committed.value, reader.revision, replyId)
                    rebased.session = session
                } else if (unsaved()) live.message = mergeUnsavedMessages(before.message, live.message, committed.value.message, replyId)
            },
            afterProjection() {},
        }
    }
    /** A summary stub of the target keeps no rows to patch, so it takes the committed count instead. */
    const planTargetSummaryRefresh = async (database: Database, reader: PersistentRevisionReader, target: NativeGenerationGuardTarget) => {
        const findStub = () => {
            const owner = database.characters.find((value) => value.chaId === target.characterId)
            if (!owner || isWorkingSetCharacterStub(owner)) return null
            const index = owner.chats.findIndex((value) => value.id === target.conversationId)
            const summary = index < 0 ? null : getConversationSummaryStub(owner.chats[index])
            return summary ? { owner, index, summary } : null
        }
        if (!findStub()) return null
        const metadata = await reader.readConversationMetadata(target.characterId, target.conversationId)
        if (!metadata) return null
        return () => {
            const stub = findStub()
            if (!stub) return
            stub.owner.chats[stub.index] = withConversationSummary(stub.owner.chats[stub.index], createConversationSummaryFromMetadata(target.characterId,
                metadata.value.conversation, stub.summary.configuredIndex, metadata.value.totalMessages, stub.summary.recentAt, stub.summary))
        }
    }
    /**
     * Projects the units native committed at `commit.revision` into the working set. `commit.base`, when
     * known, is the revision the commit was built on, and `commit.foreign` asks for the units other writers
     * stored below it. `commit.owed` keeps those units until a projection takes them. `retainLease` may keep
     * the lease it is given and then returns true. A `commit.lease` at or above the revision stays with the caller.
     */
    const projectNativeCommit = async (
        commit: {
            readonly revision: DataRevision; readonly affectedUnitKeys: readonly string[]; readonly base?: DataRevision
            readonly foreign?: boolean; readonly owed?: Set<string>; readonly replyId?: string; beforeNewerReply?: () => Promise<void>
            readonly lease?: PersistentRevisionLease; readonly afterPause?: (open: () => void) => void
        },
        target: NativeGenerationGuardTarget, pin: PersistentRevisionLease | null, assertCurrent: () => void, owner?: symbol,
        retainLease?: (lease: PersistentRevisionLease) => boolean,
    ) => {
        const lease = commit.lease ?? await acquireNativeAdoptionLease(commit.revision)
        let leaseKept = lease === commit.lease
        try {
            assertCurrent()
            const captureBaseline = () => {
                const database = dependencies.state.captureWorkingSetDatabase?.()
                return database && { database, baseline: captureLwwWorkingSetBaseline(database, coordinator.capturePersistentBaselineEntries(), dependencies.state.capturePresets?.() ?? null, coordinator.captureMaterializedBaseline(), coordinator.capturePresetRecordBaseline()) }
            }
            const owed = commit.owed ?? new Set<string>()
            // Another writer committed after the proof, or between the working set's revision and the
            // commit's base: its units are merged as a receive would.
            if (coordinator.revision < lease.revision && (commit.foreign || pendingStoredReceiveRecovery ||
                lease.revision !== commit.revision || (commit.base !== undefined && coordinator.revision !== commit.base))) {
                const passed = captureBaseline()
                if (passed) for (const key of (await readLwwReceiveRebaseKeys(passed.database, passed.baseline, lease, coordinator.revision)).keys) owed.add(key)
            }
            const keys = new Set([...commit.affectedUnitKeys, ...owed])
            const { characterId, conversationId } = target
            const messagesChanged = keys.has(JSON.stringify(['messages', characterId, conversationId]))
            if (messagesChanged && lease.revision > commit.revision && commit.beforeNewerReply) {
                await commit.beforeNewerReply()
                assertCurrent()
            }
            const authority = workingSet.captureSelectedConversationAuthority()
            const windowed = authority?.characterId === characterId && authority.conversationId === conversationId ? authority : null
            let baselineLease: PersistentRevisionLease | undefined
            if (authority?.overlay && (!pendingStoredReceiveRecovery || pendingStoredReceiveRecovery.received)) {
                const shown = authority.overlay.revision
                const changes = await readChangesSince(lease, shown)
                const unchanged = !!changes && !changes.some((key) => key.key1 === authority.characterId &&
                    (key.kind === 'character' || key.kind === 'conversation' && key.key2 === authority.conversationId))
                assertCurrent()
                // Unsaved edits of the open window follow their rows to the committed revision, as after another writer's commit.
                await coordinator.prepareWindowedRevision(lease.revision, lease, undefined, windowed ? commit.replyId : undefined,
                    unchanged ? shown : undefined)
                if (windowed && messagesChanged) workingSet.releaseReplacedMessageEditors()
                if (owner) coordinator.advanceCommittedRefreshFence(owner)
                assertCurrent()
                if ((workingSet.captureSelectedConversationAuthority()?.overlay?.revision ?? lease.revision) !== lease.revision) {
                    throw new ConversationJournalConflictError('journal-changed')
                }
            } else {
                baselineLease = windowed && pin && pin.revision === coordinator.windowedSelectedConversationBaselineRevision(characterId, conversationId) ? pin : undefined
                // A stored receive rebases an unsaved edit only from the baseline it was recorded against.
                if (windowed && messagesChanged && windowed.sessionVersion !== windowed.persistedSessionVersion && !baselineLease) {
                    throw new NativeGenerationAdoptionError('windowed-journal')
                }
            }
            const working = captureBaseline()
            const rebased: { session?: ActiveConversationSession } = {}
            // A refresh takes no recorded edits, so it opens the session again instead.
            const messages = working && messagesChanged ? await planTargetMessages(working.database, working.baseline, lease, target, owner ? null : rebased, commit.replyId) : null
            const refreshSummary = working && messagesChanged ? await planTargetSummaryRefresh(working.database, lease, target) : null
            const observer: PersistentUnitIntentProjectionObserver | undefined = messages || refreshSummary ? {
                beforeProjection: () => messages?.beforeProjection(),
                afterProjection: (receipt) => {
                    messages?.afterProjection(receipt)
                    refreshSummary?.()
                },
            } : undefined
            assertCurrent()
            adoptingNativeTarget = target
            try {
                await projectAppliedUnits({ revision: lease.revision, affectedKeys: [...keys] }, working?.baseline, false,
                    observer, { owner, lease, baselineLease, allowLocalFields: true, rebased, afterPause: commit.afterPause })
                owed.clear()
                coordinator.refreshPendingConversationMetadata(characterId, conversationId)
            } finally {
                adoptingNativeTarget = null
            }
            leaseKept ||= retainLease?.(lease) === true
        } finally {
            if (!leaseKept) await releasePersistentRevisionLease(lease)
        }
    }
    /** Runs a projection again when an edit changed the journal while it was planned. */
    const projectAcrossJournalChanges = async (assertCurrent: () => void, project: () => Promise<void>): Promise<void> => {
        for (let attempt = 0; ; attempt++) {
            assertCurrent()
            try {
                return await project()
            } catch (error) {
                if (!(error instanceof ConversationJournalConflictError) || error.reason !== 'journal-changed' || attempt >= 7) throw error
            }
        }
    }
    const nativeLibraryReplaced = async (record: NativeTicketRecord) => {
        const library = await record.library
        return library !== undefined && await dependencies.store.readLibraryIdentity?.() !== library
    }
    /** Without an answer the ticket ends as one of the present library. */
    const settledNativeLibraryReplaced = async (record: NativeTicketRecord) => {
        for (let failures = 0; failures < nativeRetryAttempts; failures++) {
            if (failures > 0) await waitForNativeRetry(failures - 1)
            try { return await nativeLibraryReplaced(record) }
            catch (error) { dependencies.onBackgroundError?.(error) }
        }
        return false
    }
    const assertNativeLibrary = async (record: NativeTicketRecord) => {
        if (await nativeLibraryReplaced(record) ||
            (pendingStoredReceiveRecovery && record.authorityEpoch !== coordinator.storageAuthorityEpoch)) {
            throw new NativeGenerationAdoptionError('library-changed')
        }
    }
    const resolveNativeReroll = async (request: NativeGenerationFinishRerollRequest) => {
        const port = requireNativePort()
        if (!port.finishReroll) throw new Error('Native reroll settlement is unavailable')
        // A lost reply can follow a durable commit. Repeat only the idempotent settlement.
        let result: NativeGenerationFinishRerollResult
        try { result = await port.finishReroll(request) }
        catch { result = await port.finishReroll(request) }
        if (result.kind === 'pending') throw new Error('Native reroll settlement is pending')
        return result
    }
    const unconfirmedRerolls = new Map<string, NativeGenerationFinishRerollRequest>()
    const finishNativeReroll: PersistentDataRuntime['finishNativeReroll'] = async (request, authorityEpoch, isCurrent) => {
        const assertCurrent = () => coordinator.assertPersistentMutationAllowed(authorityEpoch)
        const release: NativeGenerationFinishRerollRequest = { ticket: request.ticket, action: 'release' }
        const pending = { kind: 'pending' } as const
        if (nativeTickets.get(nativeTicketId(request.ticket))?.stalled) return { kind: 'stalled' }
        let started = false
        const finish = async (action: NativeGenerationFinishRerollRequest, queued: boolean) => {
            started = true
            let result: NativeGenerationFinishRerollResult | undefined
            try {
                result = await resolveNativeReroll(action)
                if (result.kind === 'projected' || result.kind === 'retained') {
                    const commit = result
                    const owed = new Set<string>()
                    const adopt = async () => {
                        await projectAcrossJournalChanges(assertCurrent, () =>
                            projectNativeCommit({ ...commit, base: commit.revision - 1, owed }, commit, null, assertCurrent))
                        repinNativeBaselines()
                        void coordinator.deferNativeCommitPublication(coordinator.revision).catch(error => dependencies.onBackgroundError?.(error))
                        dependencies.onLocalRevision?.(coordinator.revision)
                    }
                    if (queued) await adopt()
                    else await coordinator.enqueueWithoutFlush(adopt)
                    // A retained answer is no longer owned by rollback. Restore the original beside it.
                    if (result.kind === 'retained') return { kind: 'released' } as const
                }
                return result
            } catch (error) {
                if (coordinator.storageAuthorityEpoch === authorityEpoch) {
                    if (!result) unconfirmedRerolls.set(nativeTicketId(request.ticket), action)
                    coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, error)
                }
                throw error
            }
        }
        // Stop may arrive inside a plugin callback which itself needs the queue.
        const releaseOnly = async () => {
            const result = await finish(release, false)
            assertCurrent()
            return result
        }
        try {
            const initial = isCurrent()
            if (initial === 'detached') return pending
            if (request.action === 'release' || !initial) return releaseOnly()
            return await coordinator.withPausedPersistentWrites('finish-native-reroll', async () => {
                const current = isCurrent()
                if (current === 'detached') return pending
                assertCurrent()
                return finish(current ? request : release, true)
            })
        } catch (error) {
            // A flush can fail before the callback. A dispatched commit must never turn into a release.
            if (started) throw error
            if (isCurrent() === 'detached') {
                dependencies.onBackgroundError?.(error)
                return pending
            }
            const result = await releaseOnly()
            dependencies.onBackgroundError?.(error)
            return result
        }
    }
    /** With `lease`, the caller has its turn in the save queue and keeps the lease, which is at or above the proof. */
    const adoptNativeCommit = async (proof: NativeGenerationProof, mode: { owner?: symbol; token?: PersistentMutationToken; foreign?: boolean; beforeNewerReply?: () => Promise<void>
        lease?: PersistentRevisionLease; afterPause?: (open: () => void) => void }): Promise<void> => {
        const record = nativeTickets.get(nativeTicketId(proof.ticket))
        if (!record) throw new NativeGenerationAdoptionError('unguarded')
        const assertCurrent = () => {
            if (mode.owner) return coordinator.assertDestructiveReplacementFence(mode.owner)
            if (mode.lease) coordinator.assertQueuedMutationAllowed(record.authorityEpoch)
            else coordinator.assertPersistentMutationAllowed(record.authorityEpoch)
            if (mode.token) coordinator.assertPausedPersistentWrites(mode.token)
        }
        assertCurrent()
        await assertNativeLibrary(record)
        const { characterId, conversationId } = record.target
        const ended = endedNativeProof(proof)
        const placement = { foreign: mode.foreign, lease: mode.lease, afterPause: mode.afterPause, owed: record.owed, replyId: record.reply === 'awaited' ? proof.outputMessageId ?? undefined : undefined }
        let commit: Parameters<typeof projectNativeCommit>[0] = { ...placement, revision: proof.revision, affectedUnitKeys: proof.affectedUnitKeys, beforeNewerReply: mode.beforeNewerReply }
        if (record.restored === 'reroll') {
            assertCurrent()
            const result = await resolveNativeReroll({ ticket: proof.ticket, action: 'recover' })
            if (result.kind === 'projected' || result.kind === 'retained') {
                if (result.characterId !== characterId || result.conversationId !== conversationId) {
                    throw new NativeGenerationAdoptionError('proof-mismatch')
                }
                // Publish the original effects and the candidate or corrected recovery record
                // in one projection before any waiter can restore the old tail.
                commit = { ...placement, revision: result.revision, base: result.revision - 1, affectedUnitKeys: [...proof.affectedUnitKeys, ...result.affectedUnitKeys] }
            }
        }
        const variables = watchChatVariables(record.target)
        await projectAcrossJournalChanges(assertCurrent, async () => {
            variables.capture()
            await projectNativeCommit(commit, record.target, (await record.pin) ?? null, assertCurrent, mode.owner, (lease) => {
                // A ticket that keeps running is rebased from this revision next.
                if (ended || coordinator.windowedSelectedConversationBaselineRevision(characterId, conversationId) !== lease.revision) return false
                const previous = record.pin
                record.pin = Promise.resolve(lease)
                record.pinRevision = lease.revision
                void previous?.then(releaseLease)
                return true
            })
        })
        record.adopted = coordinator.revision
        variables.show()
        if (proof.outputMessageId) {
            record.reply = 'placed'
            const key = nativeReplyKey(record.target)
            if (nativeReplies.get(key)?.messageId !== proof.outputMessageId || proof.affectedUnitKeys.includes(JSON.stringify(['messages', characterId, conversationId]))) {
                nativeReplies.set(key, { messageId: proof.outputMessageId, revision: coordinator.revision })
            }
        }
        if (ended) return
        // Repinning paused while the projection moved the baseline.
        pinNativeBaseline(record)
        if (proof.at === 'issued') {
            // Preparation is complete, but output scripts may still write records.
            nativeGuard.setEffectKeys(proof.ticket, nativeGenerationRecordGuardKeys(proof.outputRecordKeys))
            record.issued = true
        }
        nativeGuard.releaseAdoptedConflicts(proof.ticket, coordinator.revision)
        if (proof.at === 'issued') reportNativeGeneration({ revision: coordinator.revision, at: 'issued' })
    }
    /** The chat variables, by `$` name, of `target` when it is the selected conversation. */
    const captureSelectedChatVariables = (target: NativeGenerationGuardTarget): Readonly<Record<string, unknown>> | null => {
        const selected = workingSet.captureSelectedConversationTarget() ?? {
            characterId: dependencies.state.getSelectedCharacterId() ?? null,
            conversationId: dependencies.state.getSelectedConversationId?.() ?? null,
        }
        if (selected.characterId !== target.characterId || selected.conversationId !== target.conversationId) return null
        const owner = dependencies.state.captureWorkingSetDatabase?.()?.characters.find((value) => value.chaId === target.characterId)
        const conversation = owner && !isWorkingSetCharacterStub(owner) ? owner.chats.find((value) => value.id === target.conversationId) : undefined
        return conversation ? { ...conversation.scriptstate } : null
    }
    /** Rows that read a chat variable a projection changed render again, as after a script's own variable write. */
    const watchChatVariables = (target: NativeGenerationGuardTarget) => {
        let before: ReturnType<typeof captureSelectedChatVariables> = null
        return {
            capture() { before = captureSelectedChatVariables(target) },
            /** `placed` names every variable when none changed, because a save may have placed the commit first. */
            show(placed = false) {
                const [old, now] = [before, captureSelectedChatVariables(target)]
                const names = (keys: string[]) => keys.filter((key) => key.startsWith('$')).map((key) => key.slice(1))
                let changed = old && now ? names([...new Set([...Object.keys(old), ...Object.keys(now)])]
                    .filter((key) => !canonicalValuesEqual(old[key], now[key]))) : []
                if (now && changed.length === 0 && placed) changed = names(Object.keys(now))
                if (changed.length === 0) return
                try { dependencies.state.afterChatVariablesChange?.(changed) }
                catch (error) { logBackgroundError(error) }
            },
        }
    }
    /** The last revision sync was told of as this WebView's own. */
    let announcedLocalRevision: DataRevision | null = null
    /** Tells sync of a script commit as an edit, unless it was already told of the revision the working set holds. */
    const announceScriptCommit = () => {
        if (announcedLocalRevision === coordinator.revision) return
        announcedLocalRevision = coordinator.revision
        reportNativeGeneration({ revision: coordinator.revision, at: 'script' })
    }
    /** Script commits a refresh loads in place of their adoption; sync is told of them once the working set takes writes again. */
    const owedScriptCommits: NativeScriptCommit[] = []
    const reportOwedScriptCommits = () => {
        const settled = () => coordinator.pendingWorkingSetRefreshRevision === null && !coordinator.hasDestructiveReplacementFence
        if (owedScriptCommits.length === 0 || !settled()) return
        const owed = owedScriptCommits.splice(0)
        void (async () => {
            const library = await dependencies.store.readLibraryIdentity?.()
            // A commit to another library is not in this working set.
            const current = owed.filter((commit) => commit.libraryIdentity === library)
            if (current.length === 0) return
            if (!settled() || current.some((commit) => coordinator.revision < commit.revision)) owedScriptCommits.push(...current)
            else announceScriptCommit()
        })().catch((error) => {
            owedScriptCommits.push(...owed)
            dependencies.onBackgroundError?.(error)
        })
    }
    const adoptNativeScriptCommit = async (commit: NativeScriptCommit, token: PersistentMutationToken): Promise<DataRevision> => {
        const target = { characterId: commit.characterId, conversationId: commit.conversationId }
        const assertCurrent = () => {
            coordinator.assertQueuedMutationAllowed(commit.authorityEpoch)
            // A refresh that waits loads the commit itself.
            if (coordinator.hasCommittedWorkingSetRefreshFence) throw new PersistentMutationFencedError()
            coordinator.assertPausedPersistentWrites(token)
        }
        assertCurrent()
        if (await dependencies.store.readLibraryIdentity?.() !== commit.libraryIdentity) {
            throw new NativeGenerationAdoptionError('library-changed')
        }
        const variables = watchChatVariables(target)
        const owed = new Set<string>()
        await projectAcrossJournalChanges(assertCurrent, async () => {
            variables.capture()
            await projectNativeCommit({ ...commit, base: commit.expectedRevision, owed }, target, null, assertCurrent)
        })
        // A generation guarding the target follows the baseline this projection moved.
        repinNativeBaselines()
        variables.show(commit.affectedUnitKeys.includes(JSON.stringify(['conversation', commit.characterId, commit.conversationId, 'scriptstate'])))
        announceScriptCommit()
        return coordinator.revision
    }
    const settledNativeStatus = (status: NativeGenerationGuardStatus) =>
        status.phase !== 'reserved' && status.phase !== 'running' && !status.pendingCommit
    const noteNativeReply = (record: NativeTicketRecord | undefined, status: NativeGenerationRouteStatus) => {
        // Until the request is sent, a status does not tell whether the reply will stream.
        if (record && status.messageId && status.dispatch !== 'none') record.reply ??= status.continuedMessageId || status.streaming ? 'placed' : 'awaited'
    }
    const followNativeGenerationStream = (status: NativeGenerationRouteStatus, onEmotions?: NativeStreamEmotionHandler) => {
        const record = nativeTickets.get(nativeTicketId(status.ticket))
        noteNativeReply(record, status)
        if (!record || activatedLibraryGuard || record.releaseLiveReply || !status.streaming || status.phase !== 'running'
            || status.dispatch !== 'issued' || !status.messageId
            || status.characterId !== record.target.characterId || status.conversationId !== record.target.conversationId
            || coordinator.storageAuthorityEpoch !== record.authorityEpoch) return
        const port = dependencies.getNativeGenerationPort?.()
        if (!port) return
        record.releaseLiveReply = dependencies.startNativeLiveReply?.({
            ...record.target, ticket: status.ticket, messageId: status.messageId,
            ...(status.continuedMessageId !== undefined && { continuedMessageId: status.continuedMessageId }),
            time: status.messageTime ?? dependencies.now?.() ?? Date.now(),
            deferDisplay: status.deferStreamingDisplay === true,
        },
            (...args) => port.stream(...args), onEmotions)
    }
    const settleNativeGeneration = (status: NativeGenerationRouteStatus) => {
        const record = nativeTickets.get(nativeTicketId(status.ticket))
        noteNativeReply(record, status)
        if (settledNativeStatus(status) && status.output === 'none') record?.releaseLiveReply?.()
        return trackNative(nativeGuard.settle(status))
    }
    /** The settled status that stops guarding a ticket whose output native cannot report. */
    const unavailableNativeStatus = (
        guarded: Pick<NativeGenerationRouteStatus, 'ticket' | 'characterId' | 'conversationId'>,
        last: NativeGenerationRouteStatus | null,
    ): NativeGenerationRouteStatus => ({
        ...last, ticket: guarded.ticket, characterId: guarded.characterId, conversationId: guarded.conversationId,
        phase: 'interrupted', pendingCommit: false, streaming: false, output: 'unavailable',
    })
    /** Runs a guard call whose adoption, if it starts one, projects under the refresh fence `owner` holds. */
    const adoptUnderRefreshFence = (owner: symbol, run: () => Promise<NativeGenerationSettlement>) => {
        nativeRecoveryOwner = owner
        try { return run() }
        finally { nativeRecoveryOwner = null }
    }
    /**
     * One recovery attempt: adopted, still running, failed for now (kept fenced with the held
     * edits), or beyond adoption.
     */
    const attemptNativeRecovery = async (port: NativeGenerationPort, id: string, entry: NativeGenerationGuardEntry, owner: symbol): Promise<'adopted' | 'pending' | 'transient' | 'abandon' | 'gone'> => {
        let status: NativeGenerationRouteStatus
        try {
            status = await port.status(entry.ticket)
        } catch (error) {
            if (error instanceof NativeGenerationUnknownTicketError) return 'abandon'
            const recovery = nativeRecoveries.get(id)
            if (recovery) recovery.error = error
            return 'transient'
        }
        if (nativeTicketId(status.ticket) !== id || status.characterId !== entry.characterId || status.conversationId !== entry.conversationId) {
            return 'transient'
        }
        // A held ticket adopts as it settles; a fenced one records native's current status first.
        let settlement = await adoptUnderRefreshFence(owner, () => nativeGuard.settle(status))
        if (settlement === 'pending') return 'pending'
        if (entry.state === 'fenced' && settlement === 'fenced') {
            // A send that nothing runs for any more ends in a later process at the earliest.
            if (!settledNativeStatus(status)) return status.recovering ? 'abandon' : 'pending'
            if (status.output === 'unavailable') return status.rerollPending ? 'transient' : 'abandon'
            settlement = await adoptUnderRefreshFence(owner, () => nativeGuard.retryAdoption(entry.ticket))
        } else if (settlement === 'fenced' && status.output === 'unavailable') {
            return status.rerollPending ? 'transient' : 'abandon'
        }
        if (settlement === 'released') return 'adopted'
        if (settlement !== 'fenced') return 'gone'
        // Held edits that cannot be placed, a lost pin or another library stay so on every retry.
        const error = nativeRecoveries.get(id)?.error
        if (isLastingConflict(error)) return 'abandon'
        if (!(error instanceof NativeGenerationAdoptionError) || error.reason === 'fenced') return 'transient'
        if (status.rerollPending && error.reason === 'proof-mismatch') return 'transient'
        // A failed proof projection behind a receive cannot be replaced by a refresh without its affected keys.
        return pendingStoredReceiveRecovery && (error.reason === 'proof-mismatch' || error.reason === 'library-changed') ? 'transient' : 'abandon'
    }
    // An unavailable ticket has no proof to adopt. Merge the store head before releasing it
    // so a full reload does not erase edits the receive preserved.
    const refreshUnavailableTarget = async (id: string, owner: symbol) => {
        const record = nativeTickets.get(id)
        if (!record) throw new NativeGenerationAdoptionError('unguarded')
        await assertNativeLibrary(record)
        const assertCurrent = () => coordinator.assertDestructiveReplacementFence(owner)
        const revision = Math.max(coordinator.revision, coordinator.pendingWorkingSetRefreshRevision ?? 0)
        try {
            await projectAcrossJournalChanges(assertCurrent, async () =>
                projectNativeCommit({ revision, affectedUnitKeys: [], owed: record.owed }, record.target, await record.pin, assertCurrent, owner))
            return true
        } catch (error) {
            if (isLastingConflict(error) || error instanceof NativeGenerationAdoptionError &&
                (error.reason === 'unplaceable-edit' || error.reason === 'windowed-journal')) return false
            throw error
        }
    }
    /** Stops guarding a fenced ticket whose committed state cannot be adopted; a refresh reloads its target. */
    const abandonNativeRecovery = async (port: NativeGenerationPort, id: string, unsettled: boolean) => {
        const last = nativeRecoveries.get(id)?.status ?? null
        nativeRecoveries.delete(id)
        const entry = nativeGuard.snapshot().find((value) => nativeTicketId(value.ticket) === id)
        if (!entry) return
        // A ticket native may still run is asked to stop before its target reloads.
        if (unsettled) void port.cancel(entry.ticket, 'authority').catch((error) => dependencies.onBackgroundError?.(error))
        await nativeGuard.settle(unavailableNativeStatus(entry, last))
        if (nativeGuard.release(entry.ticket)) recordNativeSettlement(entry, false)
    }
    /**
     * Adopts again under the committed-refresh fence. After a failed adoption the target is reloaded,
     * behind a receive only when the edits it preserved cannot be merged. Only a standalone refresh
     * can reload after the close bound.
     */
    const retryNativeAdoptions = async (): Promise<CommittedApplyOutcome | 'reload'> => {
        const owner = await coordinator.acquireCommittedWorkingSetRefreshFence()
        let reload = unconfirmedRerolls.size > 0 || refusedReceive
        try {
            const port = requireNativePort()
            for (const id of [...nativeRecoveries.keys()]) {
                let result: Awaited<ReturnType<typeof attemptNativeRecovery>> = 'transient'
                for (let attempt = 0; (result === 'transient' || result === 'pending') && attempt < nativeRetryAttempts; attempt++) {
                    if (attempt > 0) await waitForNativeRetry(attempt - 1)
                    const entry = nativeGuard.snapshot().find((value) => nativeTicketId(value.ticket) === id)
                    result = entry ? await attemptNativeRecovery(port, id, entry, owner) : 'gone'
                }
                if (result === 'adopted') {
                    nativeRecoveries.delete(id)
                    // Each adoption moves the baselines the next one is checked against.
                    coordinator.completeCommittedUnitProjection(owner, nativeRecoveries.size > 0 || reload)
                } else if (result === 'gone') {
                    nativeRecoveries.delete(id)
                } else if (result === 'abandon' || (result === 'pending' && nativeRecoveries.get(id)?.reason === 'close-timeout')) {
                    const receiving = pendingStoredReceiveRecovery !== null
                    if (receiving && result === 'pending') continue
                    const merged = receiving && await refreshUnavailableTarget(id, owner)
                    await abandonNativeRecovery(port, id, result === 'pending')
                    if (merged) {
                        pruneNativeTickets()
                        coordinator.completeCommittedUnitProjection(owner, nativeRecoveries.size > 0 || reload)
                    } else reload = true
                }
            }
            pruneNativeTickets()
            const remaining = [...nativeRecoveries.values()].pop()
            if (remaining) return requireCommittedRefresh(coordinator.revision, remaining.error ?? new NativeGenerationAdoptionError('fenced'))
            if (reload || coordinator.pendingWorkingSetRefreshRevision !== null) return 'reload'
            return { kind: 'committed', revision: coordinator.revision, projection: 'applied' }
        } catch (error) {
            return requireCommittedRefresh(coordinator.revision, error)
        } finally {
            coordinator.releaseDestructiveReplacementFence(owner)
        }
    }
    /**
     * Fenced tickets whose target a full committed refresh reloaded from the store stop guarding
     * it, and a held ticket no longer has a fenced write behind it.
     */
    const releaseRefreshedNativeGenerations = () => {
        for (const entry of nativeGuard.snapshot()) {
            const released = entry.state === 'fenced' && nativeGuard.release(entry.ticket)
            if (entry.state !== 'fenced' || released) nativeRecoveries.delete(nativeTicketId(entry.ticket))
            if (released) recordNativeSettlement(entry, false)
        }
        pruneNativeTickets()
    }
    /** Drives a ticket native still lists after a reload until it settles. */
    const resumeNativeGeneration = (initial: NativeGenerationRouteStatus, newlyFollowed: boolean) => {
        const id = nativeTicketId(initial.ticket)
        const authorityEpoch = coordinator.storageAuthorityEpoch
        const port = initial.phase === 'running' ? dependencies.getNativeGenerationPort?.() : undefined
        const record = nativeTickets.get(id)!
        if (newlyFollowed) record.restored = 'following'
        if (newlyFollowed && initial.recovering) {
            let resolve!: (outcome: StalledNativeSend) => void
            const reached = new Promise<StalledNativeSend>(resolved => { resolve = resolved })
            record.stalled = { reached, report(outcome) {
                this.outcome = outcome
                resolve(outcome)
            } }
        }
        const page = newlyFollowed && port ? dependencies.restoreGeneration?.(() => {
            void port.cancel(initial.ticket, 'user', { onScreen: dependencies.isNativeLiveReplyOnScreen?.(record.target) }).catch(error => dependencies.onBackgroundError?.(error))
        }) : undefined
        if (page) record.page = page
        // Dispatch or settlement can commit between loading the working set and listing the tickets.
        // A refresh retry already reloads the store under its own fence.
        const missedCommit = newlyFollowed && initial.committedRevision != null && initial.committedRevision > coordinator.revision &&
            coordinator.pendingWorkingSetRefreshRevision === null
        const missedIssue = missedCommit && initial.phase === 'running' && initial.dispatch === 'issued'
        const followIssue = missedIssue || (newlyFollowed && initial.dispatch === 'none')
        let readyForDrain: (() => void) | undefined
        const startup = (missedIssue && !initial.pendingCommit) || ((missedCommit || initial.rerollPending) && settledNativeStatus(initial))
            ? new Promise<void>(resolve => { readyForDrain = resolve }) : undefined
        const stopWatchingBans = () => {
            record.unwatchBans?.()
            record.unwatchBans = undefined
        }
        const host = port?.handoffRestoredHost && !initial.recovering ? new AbortController() : undefined
        let onProviderStart: (() => (streaming: boolean) => void) | undefined
        if (newlyFollowed && port && initial.banCharacterset?.length) {
            const cancelBuffered = () => {
                stopWatchingBans()
                void port.cancel(initial.ticket, 'user', { beforeReply: true }).catch(error => dependencies.onBackgroundError?.(error))
            }
            let onBanEdit = cancelBuffered
            onProviderStart = () => {
                // A plugin may still return a stream, which ignores the ban list.
                let edited = false
                onBanEdit = () => { edited = true }
                return streaming => {
                    onBanEdit = cancelBuffered
                    if (streaming) stopWatchingBans()
                    else if (edited && record.unwatchBans) {
                        cancelBuffered()
                        host?.abort()
                    }
                }
            }
            record.unwatchBans = watchNativeGenerationBans(initial.banCharacterset,
                () => dependencies.state.captureWorkingSetDatabase?.(), () => onBanEdit())
        }
        if (host) void port?.handoffRestoredHost?.(initial.ticket, host.signal, onProviderStart).catch(error => dependencies.onBackgroundError?.(error))
        void (async () => {
            let status = initial
            let failures = 0
            // Input in the chat of a stalled send waits for the first look at it.
            let waitMs = initial.recovering ? 0 : NATIVE_GENERATION_STATUS_WAIT_MS
            // A restored page only reports rounds completed after it took over the ticket.
            let shownToolAlerts = initial.toolAlerts?.length ?? 0
            while (nativeTickets.has(id)) {
                if (status.streaming || status.phase !== 'running' || status.output !== 'none' || status.cancelDecision != null) stopWatchingBans()
                if (newlyFollowed && coordinator.storageAuthorityEpoch === authorityEpoch && status.toolAlerts) {
                    while (shownToolAlerts < status.toolAlerts.length) {
                        const message = status.toolAlerts[shownToolAlerts++]
                        try { port?.reportRestoredToolAlert?.(message) }
                        catch (error) { dependencies.onBackgroundError?.(error) }
                    }
                }
                followNativeGenerationStream(status)
                page?.follow(status)
                // The page is free beside a stalled send, so another library can have taken the place of the send's.
                if (record.stalled && settledNativeStatus(status) && record.authorityEpoch !== coordinator.storageAuthorityEpoch
                    && await settledNativeLibraryReplaced(record)) {
                    record.stalled.replaced = true
                    status = { ...status, output: 'none' }
                }
                const settled = await settleNativeGeneration(status)
                if (settled !== 'pending') {
                    if (settled === 'released' && newlyFollowed && coordinator.storageAuthorityEpoch === authorityEpoch) {
                        if (status.phase === 'failed') port?.reportRestoredHostFailure?.(status)
                        else if (status.phase === 'completed') page?.completed(status)
                    }
                    return
                }
                try {
                    if (followIssue && !record.issued &&
                        status.phase === 'running' && status.dispatch === 'issued' && !status.pendingCommit) {
                        const proof = await requireNativePort().proof(status.ticket)
                        if (nativeTicketId(proof.ticket) !== id || (status.committedRevision != null && proof.revision < status.committedRevision)) {
                            throw new NativeGenerationAdoptionError('proof-mismatch')
                        }
                        if (proof.at !== 'issued') {
                            // It settled during the proof read. Let terminal adoption own the writes.
                            status = await requireNativePort().status(status.ticket)
                            continue
                        }
                        await coordinator.enqueueWithoutFlush(() => adoptNativeCommit(proof, {}))
                    }
                    readyForDrain?.()
                    status = await requireNativePort().status(status.ticket, waitMs)
                    waitMs = NATIVE_GENERATION_STATUS_WAIT_MS
                    failures = 0
                    if (status.recovering) record.stalled?.report(status.replyKept ? 'stalled-reply' : 'stalled')
                } catch (error) {
                    if (!(error instanceof NativeGenerationUnknownTicketError) && ++failures < nativeRetryAttempts) {
                        await waitForNativeRetry(failures - 1)
                        continue
                    }
                    // The hold becomes the committed-refresh fence, which a refresh retry resolves;
                    // the fence reports why native's status could not be read.
                    nativeFenceCause = { error }
                    let settling: Promise<NativeGenerationSettlement>
                    try { settling = trackNative(nativeGuard.settle(unavailableNativeStatus(status, status))) }
                    finally { nativeFenceCause = null }
                    await settling
                    return
                }
            }
        })().catch((error) => dependencies.onBackgroundError?.(error)).finally(() => {
            readyForDrain?.()
            stopWatchingBans()
            page?.release()
            host?.abort()
        })
        return startup
    }
    const stalledNativeSends = ({ characterId, conversationId }: NativeGenerationGuardTarget) => [...nativeTickets.values()]
        .filter(({ target }) => target.characterId === characterId && target.conversationId === conversationId)
        .flatMap(({ stalled }) => stalled ? [stalled] : [])
    const followStalledNativeGeneration = (status: NativeGenerationRouteStatus) => {
        const record = nativeTickets.get(nativeTicketId(status.ticket))
        if (!record || !status.recovering) return
        void resumeNativeGeneration(status, true)
        // The send may have ended before it took over what native stored earlier. Other chats wait for that revision.
        if (status.committedRevision != null && status.committedRevision > coordinator.revision) {
            catchUpNativeGeneration(status.ticket, status.committedRevision)
        }
    }
    /** Guards again the tickets native still lists; false when the list could not be read. */
    const reinstallNativeGenerations = async (): Promise<boolean> => {
        const port = dependencies.getNativeGenerationPort?.()
        if (!port) return true
        let active: readonly NativeGenerationRouteStatus[] | null = null
        for (let attempt = 0; !active && attempt < nativeRetryAttempts; attempt++) {
            if (attempt > 0) await waitForNativeRetry(attempt - 1)
            try {
                active = await port.active()
            } catch (error) {
                nativeReinstallFailure = { error }
            }
        }
        if (!active) return false
        nativeReinstallFailure = null
        // A terminal ticket still owned by this document has already released its guard.
        // Its presentation may itself need the save queue or a child generation.
        active = active.filter(status => !status.rerollPending || status.rerollDetached || !settledNativeStatus(status))
        const known = new Set(nativeTickets.keys())
        nativeGuard.reinstall(active.map((status) => ({
            status, characterId: status.characterId, conversationId: status.conversationId,
            effectKeys: status.phase === 'running' && status.dispatch === 'none'
                ? nativeGenerationPreparationGuardKeys(status, status.outputRecordKeys)
                : nativeGenerationRecordGuardKeys(status.outputRecordKeys),
        })))
        for (const status of active) recordNativeTicket(status.ticket, status)
        // The startup drain needs the adopted revision, but must not wait for a running send.
        await Promise.all(active.map(status => resumeNativeGeneration(status, !known.has(nativeTicketId(status.ticket)))))
        return true
    }
    // Rendered messages read settings, presets, character and conversation fields when they are
    // displayed, so a stored change of them re-renders the mounted rows. Call after the working set holds it.
    const notifyDisplayedDataChange = (keys: Iterable<string>): void => {
        const target = workingSet?.captureSelectedConversationTarget()
        const selected = target ?? {
            characterId: dependencies.state.getSelectedCharacterId() ?? null,
            conversationId: dependencies.state.getSelectedConversationId?.() ?? null,
        }
        if (!unitKeysChangeDisplayedData(keys, selected)) return
        try { dependencies.state.afterDisplayedDataChange?.() }
        catch (error) { logBackgroundError(error) }
    }
    const coordinator = new SaveCoordinator({
        getCompleteGenerationOwner: () => {
            const session = workingSet.activeConversationSession
            const phase = session && getGenerationOutputPhase(session)
            return session && phase ? { session, phase } : null
        },
        onRoutineUnitsCommitted: dependencies.state.captureWorkingSetDatabase ? async (revision, affectedKeys) => {
            await projectAppliedUnits({revision, affectedKeys: [...affectedKeys]}, undefined, true)
        } : undefined,
        onLiveUnitsCommitted: notifyDisplayedDataChange,
        canonicalCapture: dependencies.state.canonicalCapture,
        diagnostics: dependencies.diagnostics,
        store: dependencies.store,
        captureCharacters: dependencies.state.captureCharacters,
        beforeCapture: dependencies.state.beforeCapture,
        ensureDefaultPersona: dependencies.state.ensureDefaultPersona,
        captureRoot: dependencies.state.captureRoot,
        capturePluginStorage: dependencies.state.capturePluginStorage,
        publishPluginStorageWorkingSet: dependencies.state.publishPluginStorageWorkingSet
            ? (storage) => publishCommittedProjection({ pluginStorage: true }, () =>
                dependencies.state.publishPluginStorageWorkingSet!(storage))
            : undefined,
        publishPluginStorageMutations: dependencies.state.publishPluginStorageMutations
            ? (mutations, keys) => publishCommittedProjection({ pluginStorage: true }, () =>
                dependencies.state.publishPluginStorageMutations!(mutations, keys))
            : undefined,
        capturePresets: dependencies.state.capturePresets,
        capturePresetRecords: dependencies.state.capturePresetRecords,
        captureSelectedCharacter: dependencies.state.captureSelectedCharacter,
        captureSelectedConversationAuthority: () =>
            workingSet.captureSelectedConversationAuthority(),
        captureCharacter: dependencies.state.captureCharacter,
        replaceDatabase: (database) => {
            releaseStaleNativeLiveReplies(coordinator.storageAuthorityEpoch)
            workingSet.invalidateActiveConversationSession()
            const activeCharacterIds = workingSet.reconcileActiveCharacterIds(
                database,
                dependencies.state.getSelectedCharacterId() ?? null,
            )
            dependencies.state.replaceDatabase(database, activeCharacterIds)
        },
        publishPresetWorkingSet: dependencies.state.publishPresetWorkingSet
            ? (result) => publishCommittedProjection({ root: true, presets: true }, () =>
                dependencies.state.publishPresetWorkingSet!(result))
            : undefined,
        publishCharacterMutation: dependencies.state.publishCharacterMutation
            ? (result) => publishCommittedProjection({
                root: true,
                characterIds: [result.characterId],
            }, () => dependencies.state.publishCharacterMutation!(result))
            : undefined,
        publishConversationReplacement: dependencies.state.publishConversationReplacement
            ? (result) => publishCommittedProjection({
                conversations: [{ characterId: result.characterId, conversationId: result.conversationId }],
            }, () => dependencies.state.publishConversationReplacement!(result))
            : undefined,
        isIncompleteWorkingSet: (database) =>
            hasIncompletePersistentWorkingSet(database, workingSetResidency),
        getNavigationGeneration: () => workingSet.navigationGenerationToken,
        officialPublisher: dependencies.officialPublisher || dependencies.getOfficialPublisher
            ? createDynamicOfficialPublisher(
                dependencies.getOfficialPublisher
                    ?? (() => dependencies.officialPublisher ?? null),
            )
            : undefined,
        clock: dependencies.clock,
        now: dependencies.now,
        onLocalRevision: (revision, storedTotalMessages, rewritten) => publishCommittedProjection({ wholeLibrary: true }, () => {
            workingSet.advanceStoreRevision(revision, undefined, false, storedTotalMessages, rewritten)
            if (dependencies.onLocalRevision) announcedLocalRevision = revision
            dependencies.onLocalRevision?.(revision)
        }),
        onStorageOnlyRevision: (revision, storedTotalMessages) => workingSet.advanceStoreRevision(revision, undefined, false, storedTotalMessages),
        onWindowedSelectedConversationRevision: (revision, totalMessages, preserveRows, storedTotalMessages, rewritten) => {
            workingSet.advanceStoreRevision(revision, totalMessages, preserveRows, storedTotalMessages, rewritten)
            repinNativeBaselines()
        },
        onSelectedConversationRemoved: (characterId, conversationId, remaining, archived) => {
            const database = dependencies.state.captureWorkingSetDatabase?.()
            const character = dependencies.state.captureCharacter(characterId)
            const pinned = { characterId, conversationId }
            if (!remaining && database) {
                database.characters = archived
                    ? database.characters.map((owner) => owner.chaId === characterId ? createCatalogCharacterStub(archived) : owner)
                    : database.characters.filter((owner) => owner.chaId !== characterId)
            } else if (character && remaining) {
                character.chats = reconcileConversationSummaries(character.chats, remaining)
            }
            if (database) {
                openReconciledConversation(reconcileAppliedSelection(database, pinned, !!dependencies.store.nativeReceive))
            } else {
                workingSet.invalidateNavigation()
                const next = remaining?.[0]?.id ?? null
                dependencies.state.restoreSelection?.(remaining ? characterId : null, next)
                openReconciledConversation(next)
            }
        },
        onConversationMutationRecorded: pinRecordedConversationMutation,
        nativeGenerationGuard: nativeGuard,
        async commitNativeGenerationPatch(scope, input) {
            const id = nativeTicketId(scope.ticket)
            const record = nativeTickets.get(id)
            if (!record?.issued) throw new PersistentMutationFencedError()
            const assertCurrent = () => {
                scope.assertCurrent()
                coordinator.assertPersistentMutationAllowed(record.authorityEpoch)
                if (nativeTickets.get(id) !== record || !nativeGuard.permitsRequestPatch(scope.ticket, scope, input)) {
                    throw new PersistentMutationFencedError()
                }
            }
            assertCurrent()
            await assertNativeLibrary(record)
            const { nativeGenerationRequestPatch, NativeGenerationPatchAmbiguousError } = await import('./nativeGeneration')
            try {
                return await nativeGenerationRequestPatch({ ...scope, assertCurrent }, input)
            } catch (error) {
                if (error instanceof NativeGenerationPatchAmbiguousError) {
                    coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, error)
                }
                throw error
            }
        },
        onNativeGenerationConflictFenced: (tickets, error) => {
            for (const ticket of tickets) {
                const id = nativeTicketId(ticket)
                if (!nativeRecoveries.has(id)) nativeRecoveries.set(id, { status: null, error, reason: 'conflict' })
            }
        },
        onConversationMutationPersistenceStarted: (event) =>
            workingSet.beginConversationMutationPersistence(event),
        onConversationMutationPersisted: (event) => {
            workingSet.acknowledgeConversationMutationPersisted(event)
        },
        onConversationMutationFallbackPersisted: (event) => {
            workingSet.acknowledgeConversationMutationFallbackPersisted(event)
        },
        onPersistenceIdle: () => workingSet.scheduleSelectedConversationDemotion(),
        onFlushPromise: dependencies.onFlushPromise,
        onBackgroundError: dependencies.onBackgroundError,
        deletedCharacterAssets: dependencies.deletedCharacterAssets,
        forgetStrongBans: dependencies.forgetStrongBans,
        onLocalSaveFailure: dependencies.onLocalSaveFailure,
        onWorkingSetRefreshRequired: (revision) => {
            if (revision === null) {
                pendingRefreshChangeSet = null
                refusedReceive = false
            }
            else recheckGenerationOutputOwners()
            dependencies.onWorkingSetRefreshRequired?.(revision)
        },
        onDestructiveReplacementFenceChanged: (active) => {
            if (active) recheckGenerationOutputOwners()
            // A projection can request demotion while its input guard still blocks it.
            // Retry only after the final release, preserving all ordinary demotion checks.
            if (!active) {
                workingSet.scheduleSelectedConversationDemotion()
                queueMicrotask(() => retryDeferredContent())
                queueMicrotask(reportNativeSettlements)
                queueMicrotask(reportOwedScriptCommits)
            }
            dependencies.onDestructiveReplacementFenceChanged?.(active)
        },
        isConversationOperationActive: dependencies.state.isConversationOperationActive,
    })
    workingSet = new ActiveWorkingSet({
        store: dependencies.store,
        coordinator,
        getSelectedCharacterId: dependencies.state.getSelectedCharacterId,
        getResidentCharacter: dependencies.state.captureCharacter,
        publishCharacter: dependencies.state.publishCharacter,
        publishConversation: dependencies.state.publishConversation,
        captureActivationRollback: dependencies.state.captureActivationRollback,
        canActivateWorkingSet: () =>
            coordinator.pendingWorkingSetRefreshRevision === null &&
            dependencies.state.canActivateWorkingSet?.() !== false,
        canDeactivateWorkingSet: () =>
            coordinator.pendingWorkingSetRefreshRevision === null &&
            dependencies.state.canDeactivateWorkingSet?.() !== false,
        canDeactivateCharacter: dependencies.state.canDeactivateCharacter,
        releaseInactiveCharacter: dependencies.state.releaseInactiveCharacter
            ? (id) => {
                dependencies.state.releaseInactiveCharacter!(id)
                coordinator.forgetMaterializedCharacter(id)
            }
            : undefined,
        shouldHydrateFullCharacter: dependencies.state.shouldHydrateFullCharacter,
        canReleaseConversation: dependencies.state.canReleaseConversation,
        canUseWindowedSelectedConversation:
            dependencies.state.canUseWindowedSelectedConversation,
        isConversationOperationActive: dependencies.state.isConversationOperationActive,
        subscribeConversationOperationActive:
            dependencies.state.subscribeConversationOperationActive,
        isConversationAwaitingReply: (characterId, conversationId) => nativeGuard.snapshot().some(entry =>
            entry.characterId === characterId && entry.conversationId === conversationId),
        onConversationOwnerChange: () => {
            recheckGenerationOutputOwners()
            repinNativeBaselines()
        },
        conversationViewportRowBudget: dependencies.state.conversationViewportRowBudget,
    })
    const activateCharacter = (
        id: string,
        options?: CharacterActivationOptions,
    ): Promise<boolean> => {
        coordinator.assertPersistentMutationAllowed()
        const prepare = options?.prepare
        const normalize = options?.normalize
        const onRetryExhausted = options?.onRetryExhausted
        const onNavigation = options?.onNavigation
        const sendStarted = options?.sendStarted
        if (!prepare) {
            return workingSet.activateCharacter(
                id,
                normalize || onRetryExhausted || onNavigation || sendStarted
                    ? { normalize, onRetryExhausted, onNavigation, sendStarted } : undefined,
            )
        }
        return workingSet.activateCharacter(id, {
            normalize,
            onRetryExhausted,
            onNavigation,
            sendStarted,
            async prepare() {
                const prepared = await prepare()
                if (!prepared) return null
                return {
                    ...prepared,
                    database: await dependencies.prepareDatabase(prepared.database),
                }
            },
        })
    }
    let deferredContentPending = false
    /** The startup drain failed; a refresh retry reloads the working set and drains again. */
    let startupDrainFailure: { error: unknown } | null = null
    const commitContentCursor = async (revision: DataRevision, strict = false): Promise<void> => {
        const commit = dependencies.store.commitWorkingSetChangeCursor
        if (!commit) return
        // After a failed startup drain the library can hold rows the working set lacks, so
        // the cursor stays behind them until the retry's refresh has reread them.
        // A whole-library install (strict) still moves it.
        if (startupDrainFailure && !strict) return
        try {
            await commit.call(dependencies.store, revision)
        } catch (error) {
            if (strict) throw error
            // The projection is installed either way; a stale cursor only costs
            // the next window an idempotent replay, so the user has nothing to act on.
            console.warn('The content change cursor was not committed', error)
        }
    }
    /// The change window and every record reprojected for it are read through
    /// one lease, so a targeted pass sees exactly the content it explains.
    const projectRefreshedWorkingSet = async (
        revision: DataRevision,
        pinned: {
            selectedCharacterId: string | null
            selectedConversationId: string | null
            activeCharacterIds: ReadonlySet<string>
        },
        changeSet?: ReplacementChangeSet,
        unchangedSelectedConversation?: PersistentCommittedWorkingSetRefreshOptions['unchangedSelectedConversation'],
    ): Promise<{ database: Database; deferred: boolean; windowedMetadata?: PersistentConversationMetadata }> => {
        const lease = await dependencies.store.acquireRevision(revision)
        let primaryError: unknown
        try {
            assertPinnedRevision(revision, lease.revision, 'Revision lease')
            const previous = dependencies.state.captureWorkingSetDatabase?.() ?? null
            const authority = workingSet.captureSelectedConversationAuthority()
            let windowedMetadata: PersistentConversationMetadata | undefined
            if (authority?.kind === 'windowed' &&
                authority.sessionVersion === authority.persistedSessionVersion &&
                pinned.selectedCharacterId === authority.characterId &&
                pinned.selectedConversationId === authority.conversationId) {
                const metadata = await lease.readConversationMetadata(authority.characterId, authority.conversationId)
                if (metadata) {
                    assertPinnedRevision(revision, metadata.revision, 'Selected conversation metadata')
                    windowedMetadata = metadata.value
                }
            }
            const unchanged = unchangedSelectedConversation
            const resident = workingSet.selectedConversationMode === 'complete' && unchanged &&
                unchanged.characterId === pinned.selectedCharacterId && unchanged.conversationId === pinned.selectedConversationId
                ? previous?.characters.find(character => character.chaId === unchanged.characterId)
                    ?.chats.find(chat => chat.id === unchanged.conversationId)
                : undefined
            const kept = windowedMetadata ? createMetadataOnlySelectedConversation(windowedMetadata.conversation) : resident
            const keepConversation = kept ? (id: string) => id === kept.id ? kept : null : undefined
            if (previous && isProjectedWorkingSet(previous)) {
                try {
                    const window = changeSet
                        ? (changeSet.wholeLibrary ? null : { keys: [], rootChanges: null })
                        : await readWorkingSetChangeWindow(lease)
                    if (window) {
                        // Only the selected conversation can be held by a targeted pass.
                        const deferredConversation =
                            dependencies.state.isConversationOperationActive?.() === true
                                ? generating().find((target) =>
                                    target.characterId === pinned.selectedCharacterId &&
                                    target.conversationId === pinned.selectedConversationId) ?? null
                                : null
                        const targeted = await applyTargetedWorkingSetInvalidation(
                            previous,
                            window.keys,
                            lease,
                            {
                                ...pinned,
                                keepConversation,
                                prepareRoot: dependencies.prepareRoot,
                                changeSet,
                                rootChanges: window.rootChanges,
                                deferredConversation,
                                onPluginStorageChanged:
                                    dependencies.state.onPluginStorageChanged,
                            },
                        )
                        if (targeted) return { ...targeted, windowedMetadata }
                    }
                } catch (error) {
                    // A failed pass leaves the cursor where it was and the whole
                    // working set is reprojected instead.
                    dependencies.onBackgroundError?.(error)
                }
            }
            return {
                database: await projectPinnedScalableWorkingSet(lease, {
                    ...pinned,
                    keepConversation,
                    prepareRoot: dependencies.prepareRoot,
                }),
                deferred: false,
                windowedMetadata,
            }
        } catch (error) {
            primaryError = error
            throw error
        } finally {
            try {
                await releasePersistentRevisionLease(lease)
            } catch (error) {
                if (primaryError === undefined) throw error
            }
        }
    }
    const captureLiveRootEntries = (): RootEntries =>
        dependencies.state.canonicalCapture?.rootEntries() ?? captureRootEntries(dependencies.state.captureRoot())
    const applyInstalledRootChanges = (before: RootEntries): void => {
        const changedFields = new Set(changedRootKeys(before, captureLiveRootEntries()))
        if (changedFields.size === 0) return
        try { dependencies.state.afterRemoteRootChange?.(changedFields) }
        catch (error) { logBackgroundError(error) }
        notifyDisplayedDataChange([...changedFields].map((field) => JSON.stringify(['root', field])))
    }
    const requireCommittedRefresh = (
        revision: DataRevision,
        error: unknown,
    ): CommittedApplyOutcome => {
        coordinator.markCommittedWorkingSetRefreshRequired(revision, error)
        return {
            kind: 'committed',
            revision: coordinator.revision,
            projection: 'refresh-required',
        }
    }
    const refreshCommittedWorkingSet = async (
        revision: DataRevision,
        fenceOwner: symbol,
        options?: PersistentCommittedWorkingSetRefreshOptions,
    ): Promise<CommittedApplyOutcome> => {
        const trace = dependencies.diagnostics?.storeOperation('full-refresh')
        try {
            trace?.phase('read', revision)
            coordinator.assertDestructiveReplacementFence(fenceOwner)
            const previousAuthority = coordinator.storageAuthorityEpoch
            const nativeRefreshTickets = activatedLibraryGuard ? [] : nativeGuard.snapshot()
                .flatMap(entry => {
                    const id = nativeTicketId(entry.ticket)
                    const record = nativeTickets.get(id)
                    return record?.authorityEpoch === previousAuthority && (entry.state === 'holding' || record.releaseLiveReply)
                        ? [{ id, record, pin: record.pin, holding: entry.state === 'holding' }] : []
                })
            const refreshLibrary = nativeRefreshTickets.length ? await dependencies.store.readLibraryIdentity?.() : undefined
            const nativeRefreshEvidence = await Promise.all(nativeRefreshTickets.map(async value => ({
                ...value, library: await value.record.library,
            })))
            const nativeRefreshCandidates = nativeRefreshEvidence.filter(value => value.holding && value.library !== undefined && value.library === refreshLibrary)
            const navigationGeneration = workingSet.navigationGenerationToken
            const selectedCharacterId =
                dependencies.state.getSelectedCharacterId() ?? null
            const selectedConversationId =
                dependencies.state.getSelectedConversationId?.() ?? null
            const activeCharacterIds = activatedLibraryGuard ? new Set<string>() : workingSet.activeCharacterIds
            const changes = options?.changeSet
            const unchanged = options?.unchangedSelectedConversation
            const canReuse = !activatedLibraryGuard && unchanged && changes && !changes.wholeLibrary &&
                revision === coordinator.revision + 1 &&
                !changes.conversations.some(target => target.characterId === unchanged.characterId &&
                    target.conversationId === unchanged.conversationId)
            const project = () => projectRefreshedWorkingSet(revision, {
                selectedCharacterId: activatedLibraryGuard ? null : selectedCharacterId,
                selectedConversationId: activatedLibraryGuard ? null : selectedConversationId,
                activeCharacterIds,
            }, activatedLibraryGuard ? captureChanges({wholeLibrary: true}) : changes, canReuse ? unchanged : undefined)
            let projected = await project()
            // A fenced install cannot read a body afterwards, so a preset applied once the presets were read is read again.
            while (lacksResidentPresetBody(projected.database.botPresets)) projected = await project()
            if (activatedLibraryGuard && projected.deferred) {
                throw new Error('Activated library projection is incomplete')
            }
            coordinator.assertDestructiveReplacementFence(fenceOwner)
            if (
                navigationGeneration !== workingSet.navigationGenerationToken ||
                selectedCharacterId !== (dependencies.state.getSelectedCharacterId() ?? null) ||
                selectedConversationId !== (dependencies.state.getSelectedConversationId?.() ?? null)
            ) {
                throw new PersistentMutationFencedError()
            }
            trace?.phase('projection', revision)
            const rootBefore = captureLiveRootEntries()
            releaseStaleNativeLiveReplies(activatedLibraryGuard ? undefined : previousAuthority)
            for (const { record, library } of nativeRefreshEvidence) {
                if (library !== undefined && refreshLibrary !== undefined && library !== refreshLibrary) releaseNativeObservers(record)
            }
            workingSet.invalidateNavigation()
            dependencies.state.replaceDatabase(
                projected.database,
                activeCharacterIds,
                options?.forceScalableProjection ?? true,
            )
            if (activatedLibraryGuard) {
                // The activated library has no resident character to keep selected.
                dependencies.state.restoreSelection?.(null, null)
                dependencies.state.afterRemoteApply?.()
            }
            // The identity mirrors the installed working set derives belong to its baseline.
            const installed = dependencies.state.captureWorkingSetDatabase?.() ?? projected.database
            const holdingBeforeInstall = new Set(nativeGuard.snapshot().filter(entry => entry.state === 'holding').map(entry => nativeTicketId(entry.ticket)))
            const sameNativeTickets = nativeRefreshCandidates.filter(({ id, record, pin }) =>
                holdingBeforeInstall.has(id) && nativeTickets.get(id) === record && record.pin === pin &&
                record.authorityEpoch === previousAuthority && coordinator.storageAuthorityEpoch === previousAuthority)
            workingSet.installCommittedWorkingSet(installed, revision, projected.windowedMetadata)
            const installedAuthority = coordinator.storageAuthorityEpoch
            const refreshedNativeTickets = sameNativeTickets.map(value => ({ ...value, pin: value.record.pin }))
            if (!projected.deferred && refreshedNativeTickets.length) coordinator.completeCommittedUnitProjection(fenceOwner)
            applyInstalledRootChanges(rootBefore)
            deferredContentPending = projected.deferred
            if (!projected.deferred) releaseRefreshedNativeGenerations()
            if (!projected.deferred) await commitContentCursor(revision, activatedLibraryGuard !== null)
            if (activatedLibraryGuard) {
                await activatedLibraryGuard.lifecycle?.afterRefresh()
                coordinator.finishActivatedLibraryGuard(activatedLibraryGuard.owner)
                activatedLibraryGuard = null
            }
            if (!projected.deferred && refreshedNativeTickets.length) {
                const library = await dependencies.store.readLibraryIdentity?.()
                coordinator.assertDestructiveReplacementFence(fenceOwner)
                if (coordinator.storageAuthorityEpoch !== installedAuthority || library !== refreshLibrary) {
                    throw new NativeGenerationAdoptionError('library-changed')
                }
                const holding = new Set(nativeGuard.snapshot().filter(entry => entry.state === 'holding').map(entry => nativeTicketId(entry.ticket)))
                for (const { id, record, pin } of refreshedNativeTickets) {
                    if (!holding.has(id) || nativeTickets.get(id) !== record || record.pin !== pin || record.authorityEpoch !== previousAuthority) continue
                    // A successful refresh changes the working-set epoch, not this ticket's library.
                    record.authorityEpoch = installedAuthority
                    pinNativeBaseline(record)
                }
            }
            trace?.phase('settled', revision)
            return { kind: 'committed', revision, projection: 'applied' }
        } catch (error) {
            trace?.failed(error, revision)
            return requireCommittedRefresh(revision, error)
        }
    }
    const acquireCommittedWorkingSetRefreshFence =
        async (): Promise<PersistentDestructiveReplacementFence> => {
            const owner =
                await coordinator.acquireCommittedWorkingSetRefreshFence()
            const heldRevision = coordinator.revision
            let released = false
            return {
                revision: heldRevision,
                async refreshCommittedWorkingSet(minimumRevision, options) {
                    options = options && {
                        ...options,
                        changeSet: options.changeSet ? captureChanges(options.changeSet) : undefined,
                    }
                    if (released) {
                        throw new Error(
                            'Destructive persistent replacement fence was released',
                        )
                    }
                    try {
                        coordinator.assertDestructiveReplacementFence(owner)
                        const reconciledRevision = await activatedLibraryGuard?.lifecycle?.beforeRefresh()
                        coordinator.assertDestructiveReplacementFence(owner)
                        // Resolve lost live acknowledgements before loading the head or permitting rollback.
                        if (unconfirmedRerolls.size) {
                            const active = await requireNativePort().active()
                            for (const [id, request] of unconfirmedRerolls) {
                                coordinator.assertDestructiveReplacementFence(owner)
                                if (active.some(status => status.rerollPending && nativeTicketId(status.ticket) === id)) {
                                    await resolveNativeReroll(request)
                                }
                                unconfirmedRerolls.delete(id)
                            }
                        }
                        const latestRevision = await readCurrentRevision(dependencies.store)
                        coordinator.assertDestructiveReplacementFence(owner)
                        const minimum = Math.max(
                            minimumRevision,
                            coordinator.pendingWorkingSetRefreshRevision ?? minimumRevision,
                            typeof reconciledRevision === 'number' ? reconciledRevision : minimumRevision,
                        )
                        if (latestRevision < minimum) {
                            throw new RevisionConflictError(minimum, latestRevision)
                        }
                        return refreshCommittedWorkingSet(latestRevision, owner, {
                            ...options,
                            changeSet: latestRevision === minimumRevision ? options?.changeSet : undefined,
                        })
                    } catch (error) {
                        return requireCommittedRefresh(minimumRevision, error)
                    }
                },
                release() {
                    if (released) return
                    coordinator.releaseDestructiveReplacementFence(owner)
                    released = true
                },
            }
        }
    // A change held back from a generating conversation is applied once that
    // generation ends; until then the cursor stays behind it. The generated
    // reply is persisted first, so reprojecting cannot discard it.
    let deferredRefreshRunning = false
    const retryDeferredContent = () => {
        if (deferredRefreshRunning || !deferredContentPending ||
            dependencies.state.isConversationOperationActive?.() || coordinator.hasDestructiveReplacementFence) return
        deferredRefreshRunning = true
        void (async () => {
            try {
                await coordinator.flushPendingDataLocally('deferred-content-change')
                const token = await coordinator.capturePersistentMutationToken(
                    'deferred-content-change', { publishOfficial: false },
                )
                const owner = await coordinator.acquireDestructiveReplacementFence(token)
                try {
                    await refreshCommittedWorkingSet(token.revision, owner)
                } finally {
                    coordinator.releaseDestructiveReplacementFence(owner)
                }
            } catch (error) {
                if (!(error instanceof PersistentMutationFencedError) && !(error instanceof RevisionConflictError)) {
                    dependencies.onBackgroundError?.(error)
                }
            } finally {
                deferredRefreshRunning = false
            }
        })()
    }
    let deferredConversationOpen: (() => void) | null = null
    dependencies.state.subscribeConversationOperationActive?.((active) => {
        if (active) return
        retryDeferredContent()
        const open = deferredConversationOpen
        deferredConversationOpen = null
        open?.()
    })
    const withCompleteCharacter = async <T>(characterId: string, operation: () => Promise<T>): Promise<T> => {
        const target = workingSet.captureSelectedConversationTarget()
        const lease = target?.characterId === characterId && workingSet.selectedConversationMode === 'windowed'
            ? await workingSet.acquireCompleteConversation('explicit-mutation', target)
            : null
        try {
            return await operation()
        } finally {
            lease?.release()
        }
    }
    // A native target being adopted is generating only toward the state adoption installs.
    const generating = () => [...(dependencies.state.getGeneratingConversations?.() ?? generatingConversations.snapshot())]
        .filter((owner) => owner.characterId !== adoptingNativeTarget?.characterId || owner.conversationId !== adoptingNativeTarget.conversationId)
    /// Keeps the selection on the same character and conversation after applied
    /// units moved or removed them. A removed or archived character clears the selection and a
    /// removed conversation falls back to the first remaining one, as local removal
    /// does. With `keepArchived` the archived entry stays selected and opens when it returns.
    /// Returns the conversation that still has to be opened.
    const reconcileAppliedSelection = (
        database: Database,
        pinned: { characterId: string | null; conversationId: string | null },
        keepArchived: boolean,
    ): string | null => {
        if (!pinned.characterId) return null
        const character = database.characters.find((value) => value.chaId === pinned.characterId)
        if (!character || !keepArchived && isArchivedCharacter(character)) {
            dependencies.state.restoreSelection?.(null, null)
            workingSet.invalidateNavigation()
            workingSet.reconcileActiveCharacterIds(database, null)
            coordinator.releaseRemovedSelectedConversation(true)
            return null
        }
        dependencies.state.restoreSelection?.(pinned.characterId, pinned.conversationId, keepArchived)
        if (!pinned.conversationId || character.chats.some((value) => value.id === pinned.conversationId)) return null
        character.chatPage = 0
        workingSet.invalidateNavigation()
        coordinator.releaseRemovedSelectedConversation(false)
        return character.chats[0]?.id ?? null
    }
    const openReconciled = (activate: (options: NavigationOptions) => Promise<boolean>) => {
        let generation = workingSet.navigationGenerationToken
        const epoch = coordinator.storageAuthorityEpoch
        const isClosed = () => dependencies.state.canActivateWorkingSet?.() === false &&
            dependencies.state.isConversationOperationActive?.() && dependencies.state.subscribeConversationOperationActive
        const open = () => {
            // Activation flushes first. Yield past this save queue operation, and wait out the generation
            // if its navigation gate is closed or if it starts while the content is read.
            void Promise.resolve().then(async () => {
                if (workingSet.navigationGenerationToken !== generation || coordinator.storageAuthorityEpoch !== epoch) return
                // No chat can be opened until a replacement that waits behind this operation had its turn.
                if (coordinator.hasDestructiveReplacementFence) return coordinator.afterReplacement(open)
                if (!isClosed()) {
                    const sendStarted = dependencies.state.watchForSend?.() ?? (() => false)
                    if (await activate({ onNavigation: own => { generation = own }, sendStarted }) || !isClosed() && !sendStarted()) return
                    if (workingSet.navigationGenerationToken !== generation) return
                }
                deferredConversationOpen = open
            }).catch((error) => dependencies.onBackgroundError?.(error))
        }
        open()
    }
    const openReconciledConversation = (id: string | null) => {
        if (id) openReconciled(options => workingSet.activateConversation(id, options))
    }
    type UnitProjectionRecovery = { owner?: symbol; lease: PersistentRevisionLease; baselineLease?: PersistentRevisionLease; allowLocalFields: boolean; exactReceiveKeys?: readonly string[]
        onConflict?(error: unknown, kind: PersistentReceiveConflict['kind'], target: SelectedConversationTarget, generationBlocked: () => boolean): void
        assertDiscard?(): void
        provisional?: boolean; verifyProjection?(): Promise<void>; afterPause?(open: () => void): void
        /** The open complete session whose rows already moved to the projected revision. */
        rebased?: { session?: ActiveConversationSession }
        journalPublished?(baseline: LwwWorkingSetBaseline): void; coordinatorPublished?(): void; discard?: {
        captured: CapturedReceiveConversationEdits; publication: ReturnType<CapturedReceiveConversationEdits['prepareDiscard']>
        copy?: NativeConflictCopyRequest
    } }
    type UnitProjection = Pick<LwwApplyResult, 'revision' | 'affectedKeys'>
    const openProjectedSelection = (reopen: string | null, database: Database | null | undefined, result: UnitProjection,
        recovery?: UnitProjectionRecovery) => {
        const navigation = workingSet.navigationGenerationToken
        const selected = dependencies.state.getSelectedCharacterId()
        const activate = !reopen && recovery && database && selected && result.affectedKeys.includes(JSON.stringify(['archive', selected]))
        if (!reopen && !activate) return
        const open = () => {
            if (navigation !== workingSet.navigationGenerationToken || selected !== dependencies.state.getSelectedCharacterId()) return
            openReconciledConversation(reopen)
            const character = activate && database?.characters.find(value => value.chaId === selected)
            if (selected && character && getCatalogCharacterMetadata(character)?.residency === 'catalog') {
                openReconciled(options => workingSet.activateCharacter(selected, options))
            }
        }
        if (recovery?.afterPause) recovery.afterPause(open)
        else open()
    }
    const projectAppliedUnits = async (result: UnitProjection, baseline?: UnitProjectionBaseline | LwwWorkingSetBaseline, localIntent = false, projectionObserver?: PersistentUnitIntentProjectionObserver, recovery?: UnitProjectionRecovery): Promise<void> => {
        if (recovery?.owner) coordinator.assertDestructiveReplacementFence(recovery.owner)
        const windowed = workingSet.selectedConversationMode === 'windowed'
        const observedRevision = Math.max(result.revision, coordinator.revision)
        if (!recovery && !localIntent && result.affectedKeys.length === 0 && (!windowed || observedRevision === coordinator.revision)) {
            coordinator.adoptAppliedUnitState(observedRevision, null, null, [])
            await commitContentCursor(result.revision)
            return
        }
        const database = dependencies.state.captureWorkingSetDatabase?.()
        if (!database && recovery?.discard?.copy) throw new ConversationJournalConflictError('journal-owner-changed')
        if (!database && !windowed) { coordinator.adoptAppliedUnitState(observedRevision, null, null, []); return }
        let revision = recovery?.lease.revision ?? observedRevision
        let lease = recovery?.lease
        while (!lease) {
            try {
                lease = await dependencies.store.acquireRevision(revision)
                break
            } catch (error) {
                if (!windowed && nativeTickets.size === 0 || !(error instanceof RevisionConflictError) || error.actualRevision <= revision) throw error
                // A native reply can land behind a commit of the page. It is adopted by itself, and the next save waits for that.
                coordinator.notePassedNativeRevisions(revision, error.actualRevision)
                revision = error.actualRevision
            }
        }
        let reopen: string | null = null
        try {
            if (windowed && (!recovery || !database)) await coordinator.prepareWindowedRevision(revision, lease)
            if (!database || (!recovery && result.affectedKeys.length === 0)) {
                coordinator.adoptAppliedUnitState(revision, null, null, [])
            } else {
                reopen = await projectPinnedUnits(database, lease, result, baseline, localIntent, projectionObserver, recovery)
            }
        } finally { if (!recovery) await releasePersistentRevisionLease(lease) }
        // Only the reported keys were projected, even if we had to read them at a newer head.
        if (!recovery?.provisional) await commitContentCursor(result.revision)
        if (!recovery?.afterPause) openProjectedSelection(reopen, database, result, recovery)
    }
    const projectPinnedUnits = async (database: Database, lease: PersistentRevisionLease, result: UnitProjection, baseline: UnitProjectionBaseline | LwwWorkingSetBaseline | undefined, localIntent: boolean, projectionObserver?: PersistentUnitIntentProjectionObserver, recovery?: UnitProjectionRecovery): Promise<string | null> => {
        // The pinned handoff can retire an owner or change its metadata before the received units are applied.
        const characters = recovery && baseline && 'characters' in baseline ? baseline.characters : coordinator.captureMaterializedBaseline()
        const projectionBaseline = baseline ? { ...baseline, characters } : captureLwwWorkingSetBaseline(
            database, coordinator.capturePersistentBaselineEntries(), dependencies.state.capturePresets?.() ?? null, characters, coordinator.capturePresetRecordBaseline(),
        )
        // The fields replaced since the coordinator last adopted the draft. A default or a derive can give a received
        // field its earlier value back, and the coordinator has to learn that too, or the next save writes it.
        const takeProjectedRootMutations = () => {
            const mutations = rootDraftMutations(projectionBaseline.rootEntries, projectionBaseline.root)
            projectionBaseline.rootEntries = new Map(Object.entries(projectionBaseline.root).filter(([, value]) => value !== undefined))
            return mutations
        }
        const selectedTarget = workingSet.captureSelectedConversationTarget()
        const selectedSession = workingSet.activeConversationSession
        // Remote values are patched into the live conversation in place; the
        // session that renders it is told through its own version instead.
        const selectedOwner = selectedTarget ? database.characters.find((value) => value.chaId === selectedTarget.characterId) : undefined
        const selectedChat = selectedOwner?.chats.find((value) => value.id === selectedTarget!.conversationId)
        const selectedFields = selectedChat && selectedSession?.matchesConversation(selectedTarget!.characterId, selectedChat)
            ? new Map(result.affectedKeys.map((key) => JSON.parse(key) as string[])
                .filter(([kind, characterId, conversationId]) => (kind === 'conversation' || kind === 'messages') && characterId === selectedTarget!.characterId && conversationId === selectedTarget!.conversationId)
                .map(([kind, , , field]) => kind === 'messages' ? 'message' : field)
                .map((field) => [field, (selectedChat as unknown as Record<string, unknown>)[field]] as const))
            : undefined
        const authorityEpoch = coordinator.storageAuthorityEpoch
        const refreshSelectedSession = () => {
            if (selectedFields && recovery?.rebased?.session !== selectedSession && [...selectedFields].some(([field, value]) => (selectedChat as unknown as Record<string, unknown>)[field] !== value) &&
                selectedSession!.matchesConversation(selectedTarget!.characterId, selectedChat!) &&
                !selectedSession!.adoptPersistedMetadata(selectedChat!, lease.revision)) {
                const index = selectedOwner!.chats.indexOf(selectedChat!)
                if (index >= 0) selectedOwner!.chats[index] = { ...selectedChat! }
            }
            if (selectedTarget && selectedSession) {
                workingSet.refreshSelectedConversationAfterReplacement(selectedTarget, selectedSession)
                // An adjacent receive can change display inputs without touching the complete conversation.
                if (!localIntent && selectedFields?.size === 0 && lease.revision === selectedTarget.storeRevision + 1 &&
                    workingSet.navigationGenerationToken === selectedTarget.navigationGeneration &&
                    workingSet.activeConversationSession === selectedSession && selectedSession.storeRevision === selectedTarget.storeRevision &&
                    selectedSession.matchesConversation(selectedTarget.characterId, selectedChat!)) {
                    workingSet.advanceStoreRevision(lease.revision)
                }
            }
        }
        const journalAuthority = workingSet.captureSelectedConversationAuthority()
        const navigation = workingSet.navigationGenerationToken
        const assertJournalPublicationCurrent = recovery?.baselineLease ? coordinator.captureWindowedJournalPublicationGuard() : () => {}
        let journalPlan: Awaited<ReturnType<SaveCoordinator['prepareWindowedJournalRebase']>> | null = null
        let discardSelection: Awaited<ReturnType<ActiveWorkingSet['prepareReceiveConversationDiscard']>> | null = null
        const discardedOwners = new Set<string>()
        const archivedOwners = new Set<string>()
        let selectedArchived = false
        const discardedConversations: Array<{ characterId: string; conversationId: string }> = []
        // A sibling ticket may need this projection to finish before it can adopt its own reply.
        const generationBlocksDiscard = (target: GeneratingConversation, copyTargetId?: string, allowSettled = false) => {
            const blocks = (owner: GeneratingConversation) => owner.characterId === copyTargetId ||
                owner.characterId === target.characterId && (owner.conversationId === target.conversationId ||
                    discardedOwners.has(owner.characterId) || discardedConversations.some(removed =>
                        removed.characterId === owner.characterId && removed.conversationId === owner.conversationId))
            return generating().some(blocks) || nativeGuard.snapshot().some(entry => {
                if (!blocks(entry)) return false
                // A cancelled send with no writes can only release its fence after this projection.
                const status = nativeRecoveries.get(nativeTicketId(entry.ticket))?.status
                return !allowSettled || entry.state !== 'fenced' || !status || !settledNativeStatus(status) ||
                    status.output !== 'none' || status.committedRevision != null
            })
        }
        const reportConflict = (error: unknown, kind: PersistentReceiveConflict['kind']) => {
            if (selectedTarget) recovery?.onConflict?.(error, kind, selectedTarget, () => generationBlocksDiscard(selectedTarget))
        }
        const rootFields = [...new Set(result.affectedKeys.flatMap((key) => {
            const [kind, field] = JSON.parse(key) as string[]
            return kind === 'root' ? [field] : []
        }))]
        const rootValue = (field: string) => captureEntryValue(field, (database as unknown as Record<string, unknown>)[field])
        let rootBefore: unknown[] = []
        let derivedKeys: string[] = []
        const receivedPlugins = localIntent ? [] : [...new Set(result.affectedKeys.flatMap((key) => {
            const [kind, collection, name] = JSON.parse(key) as string[]
            return kind === 'record' && collection === 'plugins' ? [name] : []
        }))]
        const pluginLoadInputs = () => receivedPlugins.map((name) => {
            const plugin = database.plugins?.find((value) => value.name === name)
            return plugin ? [plugin.enabled, plugin.script, plugin.version, plugin.arguments, plugin.realArg] : null
        })
        let pluginsBefore: unknown
        let pluginsChanged = false
        let receivedPublication = false
        const notifyReceivedChanges = () => {
            const changedRootFields = new Set(rootFields.filter((field, index) => !sameEntryValue(rootValue(field), rootBefore[index])))
            for (const key of derivedKeys) {
                if (!rootFields.includes(key)) changedRootFields.add(key)
            }
            if (changedRootFields.size > 0) {
                try { dependencies.state.afterRemoteRootChange?.(changedRootFields) }
                catch (error) { logBackgroundError(error) }
            }
            if (pluginsChanged) {
                try { dependencies.state.afterRemotePluginChange?.() }
                catch (error) { dependencies.onBackgroundError?.(error) }
            }
        }
        // Membership and order units can move the selected entries away from their indexes.
        const reselect = result.affectedKeys.some((key) => {
            const [kind, id] = JSON.parse(key) as string[]
            return kind === 'archive' || (kind === 'exists' ? id === 'character' || id === 'conversation' : kind === 'order' && id === 'conversations')
        })
        let pinnedSelection: { characterId: string | null; conversationId: string | null } | null = null
        let reopenConversation: string | null = null
        // The window already installed its metadata from the same pinned head or local patch.
        const window = workingSet.captureSelectedConversationAuthority()
        const projectedKeys = localIntent && window?.overlay?.revision === lease.revision ? result.affectedKeys.filter(key => {
            const [kind, owner, id] = JSON.parse(key)
            return kind !== 'conversation' || owner !== window.characterId || id !== window.conversationId
        }) : result.affectedKeys
        let applied: ReturnType<typeof captureLwwWorkingSetBaseline>
        try {
            if (recovery) {
                for (const key of result.affectedKeys) {
                    const [kind, scope, characterId, conversationId] = JSON.parse(key) as string[]
                    if (kind === 'archive' && (await lease.readCharacterSummary(scope))?.archived) {
                        discardedOwners.add(scope)
                        archivedOwners.add(scope)
                        if (scope === selectedTarget?.characterId) selectedArchived = true
                    }
                    if (kind === 'exists' && scope === 'character' && !await lease.readCharacterSummary(characterId)) discardedOwners.add(characterId)
                    if (kind === 'exists' && scope === 'conversation' && !await lease.readConversationMetadata(characterId, conversationId)) discardedConversations.push({ characterId, conversationId })
                }
            }
            const copy = recovery?.discard?.copy
            discardSelection = recovery?.discard ? await workingSet.prepareReceiveConversationDiscard(lease,
                recovery.discard.captured.characterId, recovery.discard.captured.conversationId,
                result.affectedKeys.includes(JSON.stringify(['messages', recovery.discard.captured.characterId, recovery.discard.captured.conversationId])), copy) : null
            const resident = discardSelection?.copy
            if (copy && (!selectedTarget || selectedTarget.characterId !== copy.source.characterId ||
                selectedTarget.conversationId !== copy.source.conversationId ||
                (!selectedArchived && discardedOwners.has(copy.source.characterId)) ||
                discardedConversations.some(value => value.characterId === copy.source.characterId && value.conversationId === copy.source.conversationId) ||
                resident?.chaId !== copy.targetCharacterId || discardedOwners.has(copy.targetCharacterId) ||
                !result.affectedKeys.includes(JSON.stringify(['exists', 'character', copy.targetCharacterId])))) {
                throw new ConversationJournalConflictError('journal-owner-changed')
            }
            const copyBaseline = resident && captureMaterializedCharacter(resident)
            const verifyProjection = copy ? async () => {
                if (!dependencies.store.verifyConflictCopyTarget || !recovery?.verifyProjection) throw new ConversationJournalConflictError('missing-history')
                await dependencies.store.verifyConflictCopyTarget(lease, copy)
                await recovery.verifyProjection()
            } : recovery?.verifyProjection
            const removedWindow = journalAuthority && (discardedOwners.has(journalAuthority.characterId) ||
                discardedConversations.some(target => target.characterId === journalAuthority.characterId &&
                    target.conversationId === journalAuthority.conversationId))
            if (recovery && journalAuthority && !recovery.discard && !removedWindow) {
                const changed = result.affectedKeys.some(key => {
                    const [kind, owner, conversation] = JSON.parse(key) as string[]
                    return kind === 'messages' && owner === journalAuthority.characterId && conversation === journalAuthority.conversationId
                })
                try {
                    journalPlan = await coordinator.prepareWindowedJournalRebase(recovery.baselineLease, lease,
                        { changed, verifyMetadataHistory: !adoptingNativeTarget })
                } catch (error) {
                    if (selectedTarget && error instanceof ConversationJournalConflictError) {
                        if (['history-budget', 'journal-budget'].includes(error.reason)) {
                            reportConflict(error, 'history-budget')
                        } else if (['ambiguous-history', 'overlapping-history', 'changed-insertion-gap'].includes(error.reason)) {
                            reportConflict(error, 'history-conflict')
                        }
                    }
                    throw error
                }
            }
            applied = await applyLwwWorkingSetUnits(database, projectionBaseline, lease, projectedKeys, dependencies.state.captureCharacterIndex?.(), localIntent || recovery?.allowLocalFields === true, () => {
                if (recovery?.owner) coordinator.assertDestructiveReplacementFence(recovery.owner)
                else coordinator.assertQueuedMutationAllowed(authorityEpoch)
                if (dependencies.state.captureWorkingSetDatabase?.() !== database) throw new Error('Persistent working set changed during unit projection')
                dependencies.state.beforeCapture?.()
                if (recovery?.verifyProjection && workingSet.navigationGenerationToken !== navigation) {
                    throw new ConversationJournalConflictError('journal-changed')
                }
                assertJournalPublicationCurrent()
                if (recovery?.discard) {
                    recovery.discard.publication.assertArchiveCovered(archivedOwners)
                    discardSelection!.assertCurrent()
                    if (copy && database.characters.some(value => value.chaId === copy.targetCharacterId)) {
                        throw new ConversationJournalConflictError('journal-owner-changed')
                    }
                    if (generationBlocksDiscard(recovery.discard.captured, copy?.targetCharacterId, !copy)) {
                        throw new ConversationJournalConflictError('active-generation')
                    }
                } else if (recovery) {
                    // The archive of a different owner can raise the same journal error.
                    if (selectedArchived && selectedTarget && recovery.onConflict) {
                        try { coordinator.assertReceiveArchiveHasNoPendingEdits(new Set([selectedTarget.characterId])) }
                        catch (error) {
                            if (error instanceof ConversationJournalConflictError && error.reason === 'journal-owner-changed') {
                                reportConflict(error, 'archived-owner')
                            }
                            throw error
                        }
                    }
                    coordinator.assertReceiveArchiveHasNoPendingEdits(archivedOwners)
                }
                if (journalPlan) {
                    journalPlan.assertCurrent()
                    if (!journalPlan.historyUnchanged && generating().some(owner => owner.characterId === journalPlan.authority.characterId && owner.conversationId === journalPlan.authority.conversationId)) {
                        throw new ConversationJournalConflictError('active-generation')
                    }
                } else if (recovery && journalAuthority && workingSet.captureSelectedConversationAuthority()?.sessionVersion !== journalAuthority.sessionVersion) {
                    throw new ConversationJournalConflictError('journal-changed')
                }
                recovery?.assertDiscard?.()
                if (recovery && result.affectedKeys.some(key => {
                    const [kind, id] = JSON.parse(key) as string[]
                    return kind === 'archive' && generating().some(owner => owner.characterId === id)
                })) throw new Error('Received archive conflicts with active generation')
                if (recovery && result.affectedKeys.some(key => {
                    const [kind, scope, characterId, conversationId] = JSON.parse(key) as string[]
                    if (kind === 'messages' && recovery.verifyProjection) {
                        return generating().some(owner => owner.characterId === scope && owner.conversationId === characterId)
                    }
                    return kind === 'exists' && generating().some(owner => owner.characterId === characterId &&
                        (scope === 'character' || scope === 'conversation' && owner.conversationId === conversationId))
                })) throw new ConversationJournalConflictError('active-generation')
                rootBefore = rootFields.map(rootValue)
                if (receivedPlugins.length) pluginsBefore = canonicalClone(pluginLoadInputs())
                if (reselect) pinnedSelection = {
                    characterId: dependencies.state.getSelectedCharacterId() ?? null,
                    conversationId: dependencies.state.getSelectedConversationId?.() ?? null,
                }
                projectionObserver?.beforeProjection()
            }, () => {
                if (journalPlan) {
                    const persisted = projectionBaseline.characters.find(character => character.chaId === journalPlan.authority.characterId)
                    if (!persisted) throw new ConversationJournalConflictError('missing-history')
                    journalPlan.adopt(persisted)
                    coordinator.adoptAppliedUnitState(lease.revision, null, null, [])
                    workingSet.adoptWindowedJournalRevision(journalPlan)
                    repinNativeBaselines()
                }
                // The effective baseline was projected before fallible derivation and coordinator adoption.
                if (recovery?.baselineLease && !recovery.discard) recovery.journalPublished?.(projectionBaseline)
                // Corrected in the same turn as the projection, before any view reads the indexes.
                if (pinnedSelection && !recovery?.discard) reopenConversation = reconcileAppliedSelection(database, pinnedSelection, recovery !== undefined)
                pluginsChanged = receivedPlugins.length > 0 && !canonicalValuesEqual(pluginsBefore, pluginLoadInputs())
                if (discardSelection && recovery?.discard) {
                    const source = projectionBaseline.characters.find(character => character.chaId === recovery.discard!.captured.characterId) ?? null
                    let target: CompleteCharacter | undefined
                    if (resident && copyBaseline) {
                        // Replace the new catalog stub and bind the session to its reactive resident.
                        const index = database.characters.findIndex(value => value.chaId === resident.chaId)
                        database.characters[index] = carryCatalogCharacterMetadata(database.characters[index], resident)
                        target = database.characters[index]
                        projectionBaseline.characters.push(copyBaseline)
                    }
                    discardSelection.publish(source)
                    const authority = discardSelection.authority
                    recovery.discard.publication.publish(copyBaseline ?? source, authority)
                    if (target) {
                        workingSet.reconcileActiveCharacterIds(database, target.chaId)
                        dependencies.state.publishCharacter(target)
                    }
                    coordinator.adoptAppliedUnitState(lease.revision, takeProjectedRootMutations(), projectionBaseline.presets,
                        projectionBaseline.characters, projectionBaseline.presetRecords, authority ? {
                            characterId: authority.characterId, conversationId: authority.conversationId, totalMessages: authority.totalMessages,
                        } : undefined)
                    recovery.journalPublished?.(projectionBaseline)
                    recovery.coordinatorPublished?.()
                    receivedPublication = !!recovery.verifyProjection
                    if (target && source && !selectedArchived) {
                        dependencies.state.releaseInactiveCharacter?.(source.chaId)
                        if (!dependencies.state.captureCharacter(source.chaId)) {
                            projectionBaseline.characters = projectionBaseline.characters.filter(value => value !== source)
                            coordinator.forgetMaterializedCharacter(source.chaId)
                        }
                    }
                    if (pinnedSelection && !copy) reopenConversation = reconcileAppliedSelection(database, pinnedSelection, recovery !== undefined)
                }
                if (recovery?.verifyProjection && !recovery.discard) {
                    coordinator.adoptAppliedUnitState(lease.revision, takeProjectedRootMutations(), projectionBaseline.presets,
                        projectionBaseline.characters, projectionBaseline.presetRecords)
                    recovery.coordinatorPublished?.()
                    receivedPublication = true
                }
                if (recovery?.afterPause) openProjectedSelection(reopenConversation, database, result, recovery)
                discardSelection?.notify()
                const beforeDerive = captureLiveRootEntries()
                if (rootFields.length > 0) dependencies.state.fillRootFieldDefaults?.(rootFields)
                dependencies.state.afterRemoteApply?.()
                const afterDerive = captureLiveRootEntries()
                // A field the derive changed holds a stored value, not an edit to save again.
                derivedKeys = changedRootKeys(beforeDerive, afterDerive)
                for (const key of derivedKeys) {
                    const root = projectionBaseline.root as unknown as Record<string, unknown>
                    if (afterDerive.has(key)) root[key] = derivedBaselineValue(key, root[key], beforeDerive.get(key), afterDerive.get(key))
                    else delete root[key]
                }
                coordinator.ensureDefaultPersona()
                if (recovery?.discard) {
                    const authority = discardSelection!.authority
                    coordinator.adoptAppliedUnitState(lease.revision, takeProjectedRootMutations(), projectionBaseline.presets,
                        projectionBaseline.characters, projectionBaseline.presetRecords, authority ? {
                            characterId: authority.characterId, conversationId: authority.conversationId, totalMessages: authority.totalMessages,
                        } : undefined)
                }
                if (projectionObserver) {
                    // Capture ownership in the publication turn, before lease release or cursor I/O can yield.
                    refreshSelectedSession()
                    const session = workingSet.activeConversationSession
                    projectionObserver.afterProjection({
                        revision: lease.revision,
                        authorityEpoch,
                        target: workingSet.captureSelectedConversationTarget(),
                        session,
                        sessionVersion: session?.version ?? null,
                        generationInvalidationVersion: session?.generationInvalidationVersion ?? null,
                    })
                }
            }, recovery !== undefined, adoptingNativeTarget, verifyProjection, recovery && (recovery.verifyProjection || pendingStoredReceiveRecovery) && nativeTickets.size ? {
                targets: nativeGuard.snapshot().filter(target =>
                    (target.characterId !== recovery.discard?.captured.characterId || target.conversationId !== recovery.discard?.captured.conversationId) &&
                    (target.characterId !== adoptingNativeTarget?.characterId || target.conversationId !== adoptingNativeTarget?.conversationId)),
                replay: mergeUnsavedMessages,
            } : undefined)
        } catch (error) {
            if (selectedArchived && selectedTarget && error instanceof LwwWorkingSetConflictError &&
                error.kind === 'archived-owner' && error.characterId === selectedTarget.characterId) {
                reportConflict(error, 'archived-owner')
            }
            throw error
        } finally {
            // A retry after publication sees the new baseline, even if mirror derivation failed.
            if (receivedPublication) notifyReceivedChanges()
            discardSelection?.dispose()
        }
        if (!recovery?.discard) {
            if (recovery && !journalPlan) {
                await coordinator.prepareWindowedRevision(lease.revision, lease)
            }
            coordinator.adoptAppliedUnitState(lease.revision, takeProjectedRootMutations(), applied.presets, applied.characters, applied.presetRecords)
            recovery?.coordinatorPublished?.()
        }
        for (const key of result.affectedKeys) {
            const [kind, id] = JSON.parse(key) as string[]
            // Opening it again reads what the store holds then.
            if (kind === 'archive') coordinator.forgetMaterializedCharacter(id)
        }
        if (!receivedPublication) notifyReceivedChanges()
        if (!projectionObserver && !recovery?.discard) refreshSelectedSession()
        // The session of a deleted chat is closed now, so no further row can follow.
        if (reselect && !recovery?.discard) coordinator.dropDeletedConversationMutations(result.affectedKeys)
        notifyDisplayedDataChange(result.affectedKeys)
        for (const key of result.affectedKeys) {
            const [kind, owner, name] = JSON.parse(key)
            if (kind === 'plugin') dependencies.state.onPluginStorageChanged?.(owner, name)
            else if (kind === 'plugin-local') dependencies.state.onPluginDeviceStorageChanged?.(owner)
            else if (kind === 'order' && owner === 'plugin-storage') {
                dependencies.state.onPluginStorageChanged?.(name, '')
            }
        }
        return reopenConversation
    }
    const fenceReceivedPluginStorage = (keys: readonly string[]) => {
        for (const unit of keys) {
            const [kind, owner, key] = JSON.parse(unit) as string[]
            if (kind === 'plugin') dependencies.state.onPluginStorageChanged?.(owner, key)
            else if (kind === 'plugin-local') dependencies.state.onPluginDeviceStorageChanged?.(owner)
        }
        advancePluginStorageRemoteChanges(keys)
    }
    const captureReceiveBaseline = (database: Database): UnitProjectionBaseline =>
        captureLwwWorkingSetBaseline(database, captureLiveRootEntries(), dependencies.state.capturePresets?.() ?? null, [], coordinator.capturePresetRecordBaseline())
    const projectReceivedUnits = async (result: LwwApplyResult, baseline?: UnitProjectionBaseline) => {
        const windowed = workingSet.selectedConversationMode === 'windowed'
        try {
            await coordinator.projectCommittedUnits(result.revision, () => projectAppliedUnits(result, baseline))
        } catch (error) {
            if (!windowed) coordinator.markCommittedWorkingSetRefreshRequired(result.revision, error)
            throw error
        }
    }
    type ProcessedReceiveProjection = {
        revision: DataRevision
        seal: string
        /** The app core no longer keeps the history of this receive. */
        abandoned?: NativeReceiveCapability
        copy?: { request: NativeConflictCopyRequest; revision?: DataRevision }
        conflict?: {
            prepareCopy?(): Promise<NativeConflictCopyRequest>
            error: unknown
            kind: PersistentReceiveConflict['kind']
            edits: CapturedReceiveConversationEdits
            isCurrent(): boolean
        }
    }
    const retainReceiveRecovery = (
        error: unknown, complete: (owner: symbol, discard?: CapturedReceiveConversationEdits, request?: NativeConflictCopyRequest) => Promise<unknown>,
        releaseJournalLeases: () => Promise<void>, baselineCoherent: () => boolean, afterRelease?: () => Promise<void>, readProcessed?: () => ProcessedReceiveProjection | null,
        prepareRetry?: () => Promise<void>,
    ) => {
        let received = false
        const publish = (error: unknown, failedCopy = false) => {
            const processed = readProcessed?.()
            const conflict = processed?.conflict
            if (!processed?.copy && conflict && (failedCopy || error === conflict.error) && baselineCoherent() && conflict.isCurrent()) {
                const { characterId, conversationId } = conflict.edits
                publishReceiveConflict(conflict.kind, recovery.captureDiscard(characterId, conversationId), failedCopy)
            } else publishReceiveConflict()
        }
        const recover = async (discard?: CapturedReceiveConversationEdits, saveCopy = false, keepEdits = false): Promise<CommittedApplyOutcome> => {
            if (!received) {
                const confirmed = readProcessed?.()
                const copying = saveCopy || !!confirmed?.copy
                try {
                    if (prepareRetry && !copying) await prepareRetry()
                    const request = saveCopy ? await confirmed?.conflict?.prepareCopy?.() : undefined
                    if ((saveCopy && !request) || (discard && !discard.isCurrent())) throw new ConversationJournalConflictError('journal-changed')
                    const owner = await coordinator.acquireCommittedWorkingSetRefreshFence()
                    try {
                        await complete(owner, discard, request)
                        if (copying && readProcessed?.() === confirmed) throw new ConversationJournalConflictError('journal-changed')
                        await releaseJournalLeases()
                        if (!nativeRecoveries.size) coordinator.completeCommittedUnitProjection(owner)
                        received = true
                    } finally { coordinator.releaseDestructiveReplacementFence(owner) }
                } catch (error) {
                    publish(error, copying && readProcessed?.() === confirmed)
                    // A reload would drop a running reply, whose end can also bring the choice about the edits.
                    if (!discard && !copying && !receiveConflict && !generating().length && isLastingConflict(error)) {
                        // Left to the reload of a plain refresh. The next receive finishes this one, which is stored.
                        await releaseJournalLeases()
                        pendingStoredReceiveRecovery = null
                        refusedReceive = true
                    }
                    return requireCommittedRefresh(coordinator.revision, error)
                }
                publishReceiveConflict()
            }
            // A running ticket can settle behind the receive. Keep the write gate until its own
            // proof projects, and never repeat delivery or a confirmed discard on a proof retry.
            if (nativeRecoveries.size) {
                const adopted = await retryNativeAdoptions()
                if (adopted === 'reload') {
                    pendingStoredReceiveRecovery = null
                    // Only a person gives up the edits that a reload drops.
                    if (keepEdits) return requireCommittedRefresh(coordinator.revision, new NativeGenerationAdoptionError('fenced'))
                    return runtime.refreshActiveWorkingSetFromStore(coordinator.pendingWorkingSetRefreshRevision ?? coordinator.revision)
                }
                if (adopted.projection === 'refresh-required') return adopted
            }
            pendingStoredReceiveRecovery = null
            try { await afterRelease?.() }
            catch (error) {
                if (drainLeftRows()) return requireCommittedRefresh(coordinator.revision, error)
                reportDrainFailure(error)
            }
            return { kind: 'committed', revision: coordinator.revision,
                projection: coordinator.pendingWorkingSetRefreshRevision === null ? 'applied' : 'refresh-required' }
        }
        const recovery = {
            get received() { return received },
            retry: () => recover(),
            captureDiscard: (characterId: string, conversationId: string): ReceiveAction | null => {
                if (received) return null
                const processed = readProcessed?.()
                if (processed?.copy || readProcessed && !processed) return null
                const conflict = processed?.conflict
                if (conflict && (characterId !== conflict.edits.characterId || conversationId !== conflict.edits.conversationId)) return null
                if (!baselineCoherent()) throw new ConversationJournalConflictError('journal-owner-changed')
                const captured = conflict?.edits ?? coordinator.captureReceiveConversationEdits(characterId, conversationId, coordinator.revision)
                const run = (saveCopy: boolean) => {
                    if (committedWorkingSetRecovery) return Promise.reject(new ConversationJournalConflictError('journal-changed'))
                    return startRecovery(async () => {
                        if (received || processed?.copy || pendingStoredReceiveRecovery !== recovery || !baselineCoherent() ||
                            readProcessed?.() !== processed || !(conflict ? conflict.isCurrent() : captured.isCurrent())) {
                            throw new ConversationJournalConflictError('journal-changed')
                        }
                        return recover(captured, saveCopy)
                    })
                }
                return {
                    characterId, conversationId, discard: () => run(false),
                    saveCopy: conflict?.prepareCopy ? () => run(true) : undefined,
                }
            },
        }
        pendingStoredReceiveRecovery = recovery
        coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, error)
        publish(error)
        // A running reply can be all that kept the rows away. Its end shows them, unless an edit is in their way as well.
        const afterReplies = () => {
            const [running] = generatingConversations.snapshot()
            if (running) return generatingConversations.afterRelease(running, afterReplies)
            if (pendingStoredReceiveRecovery !== recovery || committedWorkingSetRecovery || receiveConflict) return
            void startRecovery(() => recover(undefined, false, true)).catch(error => dependencies.onBackgroundError?.(error))
        }
        if (generatingConversations.snapshot().length) afterReplies()
    }
    let deferredReceive: { capability: NativeReceiveCapability; presets: botPreset[] | null } | null = null
    /** The receive that has to go on before anything is saved, because it blocks every other commit. */
    const deferredProducer = async () => {
        const current = deferredReceive
        const native = dependencies.store.nativeReceive
        if (!native) return null
        const receiving = receivingNative
        const producer = (await native.recover()).find(entry => entry.damaged || ['admitting', 'producing', 'finalizing'].includes(entry.state.phase))
        if (deferredReceive !== current) throw new PersistentMutationFencedError()
        if (current && producer && sameReceiveCapability(producer.state.capability, current.capability)) return current
        // The queue and the retained recovery finish the receives of this page.
        if (!current && (receiving || receivingNative || pendingStoredReceiveRecovery)) return null
        // A page or process that ended in the middle of a receive left any other one behind.
        deferredReceive = producer ? { capability: producer.state.capability, presets: canonicalClone(dependencies.state.capturePresets?.() ?? null) } : null
        return deferredReceive
    }
    /** The native receive commits and projects page by page, so its trace marks only the start and the outcome. */
    const traceNativeReceive = async (input: LwwStageReceive | LwwReceiveHeader, signal?: AbortSignal) => {
        const trace = dependencies.diagnostics?.storeOperation('sync-apply')
        trace?.phase('preparation')
        try {
            const receive = async (retry = 0): Promise<NativeReceiveCompletion> => {
                try { return (await runNativeReceive(input, coordinator.storageAuthorityEpoch, signal))! }
                catch (error) {
                    // The sync itself asks again when the store is busy.
                    if (pendingStoredReceiveRecovery || storeBusy(error) || receiveFailure(error, false) !== 'again' || retry + 1 >= nativeRetryAttempts) throw error
                }
                await waitForNativeRetry(retry)
                return receive(retry + 1)
            }
            const completion = await receive()
            trace?.phase('settled', completion.revision)
            return completion
        } catch (error) {
            trace?.failed(error)
            throw error
        }
    }
    const runNativeReceive = async (
        input: LwwStageReceive | LwwReceiveHeader | null, authorityEpoch: number, signal?: AbortSignal,
    ): Promise<NativeReceiveCompletion | null> => {
        const { store, state } = dependencies
        const native = store.nativeReceive!
        const readEvidence = store.readNativeReceiveEvidence?.bind(store)
        if (!readEvidence) throw new Error('Native receive evidence is unavailable')
        const assertPreparing = () => {
            signal?.throwIfAborted()
            coordinator.assertPersistentMutationAllowed(authorityEpoch)
        }
        assertPreparing()
        const deferred = await deferredProducer()
        assertPreparing()
        let unresumable: { capability: NativeReceiveCapability; error: unknown } | undefined
        const prepared = await prepareStoredReceive(native, input && !('changes' in input)
            ? { bindingAuthority: input.bindingAuthority, requestId: input.requestId } : undefined, assertPreparing,
            receive => { unresumable = receive })
        const openings: Array<() => void> = []
        const openAfterPause = () => {
            if (authorityEpoch === coordinator.storageAuthorityEpoch) for (const open of openings.splice(0)) open()
        }
        const receive = async (token?: PersistentMutationToken) => {
            coordinator.assertPersistentMutationAllowed(authorityEpoch)
            signal?.throwIfAborted()
            if (deferred !== deferredReceive) throw new PersistentMutationFencedError()
            const revision = token?.revision ?? coordinator.revision
            const database = state.captureWorkingSetDatabase?.()
            const captureBaseline = () => database ? captureLwwWorkingSetBaseline(database, coordinator.capturePersistentBaselineEntries(),
                deferred ? deferred.presets : state.capturePresets?.() ?? null, coordinator.captureMaterializedBaseline(), coordinator.capturePresetRecordBaseline()) : undefined
            let baseline = captureBaseline()
            let baselineLease!: PersistentRevisionLease
            const held = new Set<PersistentRevisionLease>()
            const releaseLeases = async (all = true) => {
                for (const lease of held) {
                    if (!all && lease === baselineLease) continue
                    await releasePersistentRevisionLease(lease)
                    held.delete(lease)
                }
            }
            /**
             * Takes over what the store holds now, for commits that a running send stored past the revision of the page.
             * Edits that are not saved yet are merged by message. The page then shows the revision of the lease, which later
             * commits leave as it is.
             */
            const catchUp = async (minimum: DataRevision): Promise<PersistentRevisionLease> => {
                const target = workingSet.captureSelectedConversationTarget() ?? { characterId: '', conversationId: '' }
                // Only its adoption places the reply of a send among the rows of the open chat.
                const send = nativeGuard.snapshot().find(({ ticket, state, characterId, conversationId }) => {
                    const record = nativeTickets.get(nativeTicketId(ticket))
                    return state !== 'fenced' && characterId === target.characterId && conversationId === target.conversationId &&
                        record?.authorityEpoch === authorityEpoch && record.restored !== 'reroll' && !record.stalled?.replaced
                })
                let proof: NativeGenerationProof | undefined
                if (send) {
                    try { proof = await requireNativePort().proof(send.ticket) }
                    catch (error) { if (!(error instanceof NativeGenerationUnknownTicketError)) throw error }
                    if (proof && nativeTicketId(proof.ticket) !== nativeTicketId(send.ticket)) throw new NativeGenerationAdoptionError('proof-mismatch')
                }
                const lease = await acquireNativeAdoptionLease(Math.max(minimum, proof?.revision ?? 0))
                held.add(lease)
                const afterPause = (open: () => void) => { openings.push(open) }
                const assertQueued = () => {
                    coordinator.assertQueuedMutationAllowed(authorityEpoch)
                    if (token) coordinator.assertPausedPersistentWrites(token)
                }
                try {
                    if (proof) await adoptNativeCommit(proof, { foreign: true, token, lease, afterPause })
                    else await projectAcrossJournalChanges(assertQueued, () => projectNativeCommit(
                        { revision: lease.revision, affectedUnitKeys: [], foreign: true, lease, afterPause }, target, null, assertQueued))
                } finally {
                    // What was already placed before a failure is no received change either.
                    if (coordinator.revision === lease.revision) {
                        baseline = captureBaseline()
                        baselineLease = lease
                    }
                }
                return lease
            }
            try { held.add(baselineLease = await store.acquireRevision(revision)) }
            catch (error) {
                try {
                    if (!(error instanceof RevisionConflictError)) throw error
                    await catchUp(revision)
                } catch (failure) {
                    await releaseLeases()
                    throw failure
                }
            }
            const original = await readEvidence(baselineLease).catch(async error => { await releaseLeases(); throw error })
            let effective = original
            let coherent = true
            let processed: ProcessedReceiveProjection | null = null
            // A receive retry rebuilds the projection, but the same rejected journal cannot be copied.
            let rejectedCopy: CapturedReceiveConversationEdits | undefined
            const rejectCopy = () => {
                if (!processed?.conflict) return
                rejectedCopy = processed.conflict.edits
                delete processed.conflict.prepareCopy
            }
            const assertAuthority = () => {
                if (coordinator.storageAuthorityEpoch !== authorityEpoch || state.captureWorkingSetDatabase?.() !== database) {
                    throw new ConversationJournalConflictError('receive-authority-changed')
                }
            }
            const staged = input && 'changes' in input ? input : undefined
            const driver = createNativeReceiveDriver({
                store, native, database, plugins: state, staged, generating, prepared, unresumable,
                source: input ? { mode: staged ? 'staged' : 'stored', header: { bindingAuthority: input.bindingAuthority, requestId: input.requestId } }
                    : { mode: 'drain', bindingAuthority: original.bindingAuthority },
                baseline: () => effective,
            })
            const verify = async (lease: PersistentRevisionLease, assertCurrent = assertAuthority) => {
                const evidence = await readEvidence(lease)
                assertCurrent()
                const before = original.identity, current = evidence.identity
                if (before.storeId !== current.storeId || before.libraryEpoch !== current.libraryEpoch ||
                    before.generation !== current.generation || before.selectionEpoch !== current.selectionEpoch ||
                    evidence.bindingAuthority !== original.bindingAuthority || current.revision !== lease.revision) {
                    throw new ConversationJournalConflictError('receive-authority-changed')
                }
                return evidence
            }
            const seal = (state: NativeReceiveState) => canonicalJson([state.capability, state.revision, state.phase, state.outcome, state.roots, state.foreign.scope])
            const verifySeal = async (confirmed: ProcessedReceiveProjection) => {
                const kept = await native.recover()
                const { abandoned } = confirmed
                if (abandoned ? kept.some(entry => sameReceiveCapability(entry.state.capability, abandoned))
                    : !kept.some(entry => seal(entry.state) === confirmed.seal)) {
                    throw new ConversationJournalConflictError('receive-authority-changed')
                }
            }
            const verifyCopyHead = async (lease: PersistentRevisionLease, guard = assertAuthority) => {
                try {
                    if (!processed) throw new ConversationJournalConflictError('journal-changed')
                    await verifySeal(processed)
                    return await verify(lease, guard)
                } catch (error) {
                    // The next receive retry must establish a fresh actionable seal.
                    processed = null
                    throw error
                }
            }
            const resolveCopy = async (owner: symbol, confirmed: ProcessedReceiveProjection, request?: NativeConflictCopyRequest) => {
                const lease = request && await store.acquireRevision(request.expectedRevision)
                if (lease) held.add(lease)
                try {
                    if (request && lease) {
                        await verifyCopyHead(lease)
                        coordinator.assertDestructiveReplacementFence(owner)
                        if (!confirmed.conflict?.isCurrent() || confirmed !== processed || !coherent) {
                            throw new ConversationJournalConflictError('journal-changed')
                        }
                        confirmed.conflict.edits.prepareDiscard()
                        confirmed.copy = { request }
                    }
                    // Keep the exact operation on an unknown outcome. Native consults its receipt first.
                    const copy = confirmed.copy!
                    const result = await store.copyConflictedConversation!(copy.request).catch(error => {
                        if (error instanceof RevisionConflictError && error.expectedRevision === copy.request.expectedRevision) {
                            confirmed.copy = undefined
                        }
                        throw error
                    })
                    if (result.status === 'conflict') {
                        confirmed.copy = undefined
                        if (result.kind === 'identity') processed = null
                        else if (result.kind === 'asset-binding' || result.kind === 'unsupported-field' || result.kind === 'range') rejectCopy()
                        throw new Error(`Conflict copy rejected: ${result.kind}`)
                    }
                    if (result.status === 'historical-status-unavailable') throw new Error('Conflict copy history is unavailable')
                    const revision = receiveCopyRevision(copy.request, result)
                    if (revision === null) throw new Error('Conflict copy receipt mismatch')
                    copy.revision = revision
                } finally { if (lease) await releaseLeases(false) }
            }
            let delayed = false
            const attempt = (owner?: symbol, captured?: CapturedReceiveConversationEdits) => {
                const confirmed = captured && processed
                const copy = confirmed?.copy
                if (!copy) processed = null
                const assertRetryState = (state: NativeReceiveState) => {
                    if (captured && (!confirmed || seal(state) !== confirmed.seal ||
                        (confirmed.conflict && (confirmed.conflict.edits !== captured || !confirmed.conflict.isCurrent())))) {
                        throw new ConversationJournalConflictError('journal-changed')
                    }
                }
                const assertCurrent = () => {
                    if (!owner) {
                        // A replacement that is asked for meanwhile waits in the queue behind this receive.
                        coordinator.assertQueuedMutationAllowed(authorityEpoch)
                        if (token) coordinator.assertPausedPersistentWrites(token)
                    }
                    assertAuthority()
                }
                const assertWanted = () => {
                    if (!owner) assertPreparing()
                    assertCurrent()
                }
                const project = async (operation: NativeReceiveState, scope: ReceiveProjectionScope, history: ReceiveHistory) => {
                    assertRetryState(operation)
                    const discard = captured && baseline ? {
                        ...prepareLwwReceiveDiscardBaseline(baseline, captured),
                        captured, publication: captured.prepareDiscard(), copy: copy?.request,
                    } : undefined
                    const projectionBaseline = discard?.baseline ?? baseline
                    await releaseLeases(false)
                    const lease = await acquireNativeAdoptionLease(copy?.revision ?? baselineLease.revision)
                    held.add(lease)
                    try {
                        let evidence = await verify(lease, assertCurrent)
                        if (confirmed && (copy ? copy.revision === undefined || lease.revision < copy.revision : lease.revision !== confirmed.revision)) {
                            throw new ConversationJournalConflictError('receive-authority-changed')
                        }
                        const abandoned = history === 'abandoned' ? operation.capability : undefined
                        // An ended receive no longer proves what changed, but its seal is just as final.
                        const settled = operation.phase === 'sealed' && !!operation.roots &&
                            (operation.outcome === 'superseded' || operation.outcome === 'processed' && !operation.foreign.scope)
                        if (!copy) processed = settled || abandoned ? { revision: lease.revision, seal: seal(operation), abandoned } : null
                        const onConflict: NonNullable<UnitProjectionRecovery['onConflict']> = (error, kind, target, generationBlocked) => {
                            if (captured || !processed || !coherent) return
                            const { characterId, conversationId } = target
                            const session = workingSet.activeConversationSession
                            const generation = session?.generationInvalidationVersion
                            const current = () => {
                                const selected = workingSet.captureSelectedConversationTarget()
                                return !!selected && isSameSelectedConversationTarget(selected, target) &&
                                    session === workingSet.activeConversationSession && generation === session?.generationInvalidationVersion &&
                                    state.getSelectedCharacterId() === characterId && state.getSelectedConversationId?.() === conversationId &&
                                    coordinator.storageAuthorityEpoch === authorityEpoch && state.captureWorkingSetDatabase?.() === database &&
                                    !activatedLibraryGuard && !nativeReinstallFailure && !hasCommittedWorkingSetContinuation(runtime, authorityEpoch) &&
                                    !generationBlocked()
                            }
                            if (!current()) return
                            try {
                                const edits = coordinator.captureReceiveConversationEdits(characterId, conversationId, coordinator.revision)
                                if (!edits.canDiscard) return
                                if (rejectedCopy) rejectedCopy = rejectedCopy.isCurrent() ? edits : undefined
                                const prepareCopy = !rejectedCopy && canCopyReceiveEdits(store, baselineLease, edits) ? async () => {
                                    const publication = edits.prepareDiscard()
                                    const guard = () => {
                                        if (!current()) throw new ConversationJournalConflictError('journal-changed')
                                        publication.assertCurrent()
                                    }
                                    const head = await acquireNativeAdoptionLease(lease.revision)
                                    held.add(head)
                                    try {
                                        const fresh = await verifyCopyHead(head, guard)
                                        const request = await prepareReceiveCopy(store, baselineLease, effective, fresh, edits, guard).catch(error => {
                                            if (error instanceof UnsaveableValueError || error instanceof PayloadTooLargeError ||
                                                (error instanceof ConversationJournalConflictError && error.reason === 'history-budget')) rejectCopy()
                                            throw error
                                        })
                                        guard()
                                        await store.hydrateConflictCopy!(request)
                                        guard()
                                        return request
                                    } finally { await releaseLeases(false) }
                                } : undefined
                                processed.conflict = { error, kind, edits, isCurrent: () => current() && edits.isCurrent(), prepareCopy }
                            } catch (cause) {
                                if (!(cause instanceof ConversationJournalConflictError)) dependencies.onBackgroundError?.(cause)
                            }
                        }
                        const gaps = invalidateReceiveGaps(state, operation, evidence) || history !== 'read'
                        if (!operation.outcome && !gaps && lease.revision === baselineLease.revision) return evidence
                        const refresh = async (shown: PersistentRevisionLease) => {
                            const current = await verify(shown, assertCurrent)
                            if (current.deviceRevision !== evidence.deviceRevision ||
                                current.devicePlugins.instanceId !== evidence.devicePlugins.instanceId ||
                                current.devicePlugins.revision !== evidence.devicePlugins.revision) {
                                invalidateReceiveGaps(state, operation, current)
                            }
                            return evidence = current
                        }
                        const passed = operation.foreign.library || evidence.identity.revision !== operation.revision
                        if (passed && coherent && !owner && !captured && nativeGuard.snapshot().some(entry => entry.state !== 'fenced')) {
                            const caughtUp = await catchUp(lease.revision)
                            processed = null
                            return effective = await refresh(caughtUp)
                        }
                        const foreign = gaps || !operation.outcome
                        const rebased = database && projectionBaseline
                            ? await readLwwReceiveRebaseKeys(database, projectionBaseline, lease, baselineLease.revision, foreign || !!copy, scope)
                            : null
                        const keys = rebased?.keys ?? []
                        if (discard) for (const key of discard.keys) if (!keys.includes(key)) keys.push(key)
                        const verifyProjection = async () => {
                            if (copy) await verifySeal(confirmed!)
                            await refresh(lease)
                        }
                        const publish = (applied?: LwwWorkingSetBaseline) => {
                            if (copy && !applied) throw new ConversationJournalConflictError('journal-changed')
                            if (applied) baseline = applied
                            baselineLease = lease
                            effective = evidence
                            processed = null
                            coherent = false
                        }
                        for (let retry = 0; ; retry++) {
                            try {
                                assertCurrent()
                                await projectAppliedUnits({ revision: lease.revision, affectedKeys: keys },
                                    projectionBaseline, false, undefined, {
                                        owner, lease, baselineLease, allowLocalFields: true, discard, verifyProjection, onConflict, provisional: !operation.outcome,
                                        assertDiscard: discard ? () => assertRetryState(operation) : undefined,
                                        afterPause: open => openings.push(open), journalPublished: publish,
                                        coordinatorPublished: () => {
                                            coherent = true
                                            if (copy) queueMicrotask(() => {
                                                void coordinator.deferNativeCommitPublication(lease.revision).catch(error => dependencies.onBackgroundError?.(error))
                                                try { dependencies.onLocalRevision?.(lease.revision) }
                                                catch (error) { dependencies.onBackgroundError?.(error) }
                                            })
                                        },
                                    })
                                if (copy && processed === confirmed) throw new ConversationJournalConflictError('journal-changed')
                                if (!database) { publish(); coherent = true }
                                return evidence
                            } catch (error) {
                                if (discard || !(error instanceof ConversationJournalConflictError) || error.reason !== 'journal-changed' || retry >= 7) throw error
                            }
                        }
                    } finally { await releaseLeases(false) }
                }
                return { assertCurrent, assertWanted, delayed: () => {
                    if (!delayed) dependencies.onBackgroundError?.({ code: 'saving-delayed' })
                    delayed = true
                }, assertRetryState, verifyBaseline: async () => { await verify(baselineLease, assertCurrent) }, project }
            }
            try {
                if (original.identity.revision !== baselineLease.revision || (input && input.bindingAuthority !== original.bindingAuthority)) {
                    throw new ConversationJournalConflictError('receive-authority-changed')
                }
                receivingNative = true
                // An operation that stopped keeps its turn for a few more tries, so that editing pauses only when its rows cannot be shown.
                const take = async (retry = 0, failure?: { error: unknown }): Promise<NativeReceiveCompletion | null> => {
                    try {
                        if (failure) {
                            const resumed = await driver.resume(attempt())
                            if (resumed) return resumed
                            if (driver.ended && (input || driver.unreported)) throw failure.error
                        }
                        return await driver.run(attempt())
                    } catch (error) {
                        if (receiveFailure(error, driver.pending) !== 'resume' || retry + 1 >= nativeRetryAttempts) throw error
                        failure ??= { error }
                    }
                    await waitForNativeRetry(retry)
                    return take(retry + 1, failure)
                }
                const completion = await take()
                if (!completion && input) throw new Error('Native receive completion is missing')
                if (deferred === deferredReceive) deferredReceive = null
                await releaseLeases()
                return completion
            } catch (error) {
                if (!driver.missing) {
                    await releaseLeases()
                    if (!driver.ended && !driver.pending) throw error
                    if (deferred === deferredReceive) deferredReceive = null
                    // The next sync reports an ended page. What fails after it is the drain itself.
                    // A drain that made way for a replacement is a refused one, and its rows wait for the next.
                    if (input || !driver.unreported || error instanceof PersistentMutationFencedError) throw error
                    dependencies.onBackgroundError?.(error)
                    return null
                }
                const resumeDrain = !input && driver.helpingPrior
                const afterRelease = async () => {
                    openAfterPause()
                    if (!input && startupDrainFailure) {
                        startupDrainFailure = null
                        await commitContentCursor(coordinator.revision)
                    }
                    if (resumeDrain) await drainLwwDeferred(authorityEpoch)
                }
                retainReceiveRecovery(error, async (owner, discard, request) => {
                    const confirmed = processed
                    if (request || confirmed?.copy) {
                        if (!confirmed?.conflict) throw new ConversationJournalConflictError('journal-changed')
                        if (confirmed.copy?.revision === undefined) await resolveCopy(owner, confirmed, request)
                        discard = confirmed.conflict.edits
                    }
                    await driver.retry(attempt(owner, discard))
                }, releaseLeases, () => coherent, afterRelease, () => processed, () => driver.prepareRetry(assertAuthority))
                throw error
            } finally { receivingNative = false }
        }
        // The retained producer blocks ordinary commits. Resume it before flushing its dirty overlay.
        const result = deferred ? coordinator.enqueueWithoutFlush(() => receive())
            : coordinator.withPausedPersistentWrites(input ? 'lww-receive' : 'generation-deferred-drain', receive)
        return result.finally(() => {
            if (!pendingStoredReceiveRecovery) openAfterPause()
        })
    }
    let queuedNativeDrain: { authorityEpoch: number; promise: Promise<void> } | undefined
    /** Whether a failed drain left rows in the store that the page lacks. A store that drains in one call cannot tell. */
    const drainLeftRows = () => !dependencies.store.nativeReceive || pendingStoredReceiveRecovery !== null
    const reportDrainFailure = (error: unknown) => {
        if (!(error instanceof PersistentMutationFencedError)) dependencies.onBackgroundError?.(error)
    }
    const drainAgain = async (retry?: number) => {
        try { await drainLwwDeferred(undefined, retry) }
        catch (error) { reportDrainFailure(error) }
    }
    /** For a drain that took nothing over. After about two minutes its rows are left to the next one. */
    const drainLater = async (authorityEpoch: number, retry: number) => {
        if (retry >= 8) return
        await waitForNativeRetry(retry)
        // A refresh or a replacement that is under way comes first.
        if (authorityEpoch === coordinator.storageAuthorityEpoch) coordinator.afterReplacement(() => { void drainAgain(retry + 1) })
    }
    const drainLwwDeferred = (authorityEpoch = coordinator.storageAuthorityEpoch, retry = 0): Promise<void> => runLwwDrain(authorityEpoch, retry).catch(error => {
        // A replacement refused it. Nothing else would show its rows until the next reply ends.
        if (error instanceof PersistentMutationFencedError && error.replacing) coordinator.afterReplacement(() => { void drainAgain() })
        throw error
    })
    const runLwwDrain = async (authorityEpoch: number, retry: number): Promise<void> => {
        coordinator.assertPersistentMutationAllowed(authorityEpoch)
        if (queuedNativeDrain?.authorityEpoch === authorityEpoch) return queuedNativeDrain.promise
        if (dependencies.store.nativeReceive) {
            // A release wakes the settlement listener and the send together. Later releases need a fresh drain.
            const promise: Promise<void> = Promise.resolve().then(async () => {
                if (queuedNativeDrain?.promise === promise) queuedNativeDrain = undefined
                try { await runNativeReceive(null, authorityEpoch) }
                catch (error) {
                    if (pendingStoredReceiveRecovery || receiveFailure(error, false) !== 'again') throw error
                    void drainLater(authorityEpoch, retry)
                }
            })
            queuedNativeDrain = { authorityEpoch, promise }
            return promise
        }
        if (!dependencies.store.lwwBindingState || !dependencies.store.lwwDrainDeferred) return
        await coordinator.withPausedPersistentWrites('generation-deferred-drain', async () => {
            coordinator.assertPersistentMutationAllowed(authorityEpoch)
            const binding = await dependencies.store.lwwBindingState!()
            coordinator.assertPersistentMutationAllowed(authorityEpoch)
            const database = dependencies.state.captureWorkingSetDatabase?.()
            const baseline = database ? captureReceiveBaseline(database) : undefined
            let result: LwwApplyResult
            try {
                result = await dependencies.store.lwwDrainDeferred!({ bindingAuthority: binding.targetAuthority, requestId: crypto.randomUUID(), generating: generating() })
            } catch (error) {
                fenceUnknownPluginStorageDrain()
                throw error
            }
            fenceReceivedPluginStorage(result.pluginStorageChangedKeys ?? result.affectedKeys)
            coordinator.assertQueuedMutationAllowed(authorityEpoch)
            await projectReceivedUnits(result, baseline)
            coordinator.assertQueuedMutationAllowed(authorityEpoch)
        })
    }
    const readSelectionElsewhere = async (reader: ScopedRevisionReader): Promise<SelectionElsewhere> => {
        const known = coordinator.capturePersistentBaselineEntries()
        const names = ['botPresetsId', 'appearancePresetId', ...new Set(Object.values(protectedPresetGroups))] as (keyof PersistentRoot)[]
        const { fields, orders } = await readRootSelection(reader, { fields: names, orders: ['personas', 'appearancePresets'] })
        const { botPresetsId, appearancePresetId, ...flags } = Object.fromEntries(names.filter((name) => !canonicalValuesEqual(fields[name], known.get(name))).map((name) => [name, fields[name]]))
        const personaIds = (known.get('personas') as Database['personas'] | undefined)?.map((persona) => persona.id)
        const storedAppearanceIds = orders.appearancePresets ?? []
        const knownAppearanceIds = (known.get('appearancePresets') as Database['appearancePresets'] | undefined)?.map((preset) => preset.id) ?? []
        return {
            presetId: typeof botPresetsId === 'string' ? botPresetsId : undefined,
            personaIds: canonicalValuesEqual(orders.personas, personaIds) ? undefined : orders.personas,
            appearancePresetId: typeof appearancePresetId === 'string' ? appearancePresetId : undefined,
            appearancePresetIds: canonicalValuesEqual(storedAppearanceIds, knownAppearanceIds) ? undefined : storedAppearanceIds,
            flags,
        }
    }
    const runtime: PersistentDataRuntime = {
        store: dependencies.store,
        adoptObservedRevision: (revision) => coordinator.adoptObservedRevision(revision),
        withLiveConversationWrite: (reason, operation, saveFailed) => coordinator.withLiveConversationWrite(reason, operation, saveFailed),
        withPausedPersistentWrites: (reason, operation) => coordinator.withPausedPersistentWrites(reason, operation),
        receiveInterrupted: async () => await deferredProducer() !== null,
        async withPausedSyncBindingWrites(mode, operation) {
            const authorityEpoch = coordinator.storageAuthorityEpoch
            coordinator.assertPersistentMutationAllowed(authorityEpoch)
            const deferred = await deferredProducer()
            coordinator.assertPersistentMutationAllowed(authorityEpoch)
            if (!deferred) return coordinator.withPausedPersistentWrites('sync-binding', operation)
            const result = await coordinator.enqueueWithoutFlush(async () => {
                coordinator.assertPersistentMutationAllowed(authorityEpoch)
                if (deferred !== deferredReceive) throw new PersistentMutationFencedError()
                return operation()
            })
            if (mode === 'unbind') await drainLwwDeferred(authorityEpoch)
            return result
        },
        setActivatedLibraryRecoveryLifecycle(token, lifecycle) {
            const guard = activatedLibraryGuard
            if (!guard || guard.lifecycle) throw new PersistentMutationFencedError()
            coordinator.assertActivatedLibraryGuard(guard.owner, token)
            guard.lifecycle = lifecycle
        },
        beginActivatedLibraryGuard(token) {
            const owner = coordinator.beginActivatedLibraryGuard(token)
            const guard = {owner, ready: false}
            activatedLibraryGuard = guard
            return {
                complete() {
                    if (activatedLibraryGuard !== guard || !guard.ready) throw new PersistentMutationFencedError()
                    coordinator.assertActivatedLibraryGuard(owner, token, false)
                    coordinator.finishActivatedLibraryGuard(owner)
                    activatedLibraryGuard = null
                },
                async abortUnchanged() {
                    if (activatedLibraryGuard !== guard || guard.ready) throw new PersistentMutationFencedError()
                    const latestRevision = await readCurrentRevision(dependencies.store)
                    if (latestRevision !== token.revision || coordinator.revision !== token.revision) {
                        throw new PersistentMutationFencedError()
                    }
                    coordinator.finishActivatedLibraryGuard(owner)
                    activatedLibraryGuard = null
                },
            }
        },
        async refreshActivatedLibraryUnderPause(token) {
            const guard = activatedLibraryGuard
            if (!guard) throw new PersistentMutationFencedError()
            coordinator.assertActivatedLibraryGuard(guard.owner, token)
            const latestRevision = await readCurrentRevision(dependencies.store)
            const projected = await projectRefreshedWorkingSet(latestRevision, {selectedCharacterId:null, selectedConversationId:null, activeCharacterIds:new Set()}, {wholeLibrary:true, root:true, presets:true, pluginStorage:true, characterIds:[], conversations:[]})
            if (projected.deferred) throw new Error('Activated library projection is incomplete')
            coordinator.assertActivatedLibraryGuard(guard.owner, token)
            const rootBefore = captureLiveRootEntries()
            releaseStaleNativeLiveReplies()
            workingSet.invalidateNavigation()
            dependencies.state.replaceDatabase(projected.database, new Set(), true)
            dependencies.state.restoreSelection?.(null, null)
            dependencies.state.afterRemoteApply?.()
            workingSet.installCommittedWorkingSet(dependencies.state.captureWorkingSetDatabase?.() ?? projected.database, latestRevision, projected.windowedMetadata)
            applyInstalledRootChanges(rootBefore)
            await commitContentCursor(latestRevision, true)
            guard.ready = true
            return {kind:'committed', revision:latestRevision, projection:'applied'}
        },
        async applyLwwReceive(request, signal) {
            const staged = canonicalClone(request)
            if (dependencies.store.nativeReceive) return traceNativeReceive(staged, signal)
            const trace = dependencies.diagnostics?.storeOperation('sync-apply')
            return coordinator.withPausedPersistentWrites('lww-receive', async () => {
                const store = dependencies.store
                if (!store.lwwStageReceive || !store.lwwApplyReceive || !store.lwwFinishReceive) throw new Error('LWW receive is unavailable')
                trace?.phase('preparation')
                const database = dependencies.state.captureWorkingSetDatabase?.()
                // An empty pull leaves the library alone; any key it still reports is projected against a lazy baseline.
                const baseline = database && staged.changes.length > 0 ? captureReceiveBaseline(database) : undefined
                await store.lwwStageReceive(staged)
                const header = { bindingAuthority: staged.bindingAuthority, requestId: staged.requestId }
                let result: LwwApplyResult
                trace?.phase('write-entry')
                try { result = await store.lwwApplyReceive({ ...header, generating: generating() }) }
                catch (error) {
                    fenceReceivedPluginStorage(staged.changes.map(change => change.key))
                    throw error
                }
                trace?.phase('write-outcome', result.revision)
                fenceReceivedPluginStorage(result.pluginStorageChangedKeys ?? result.affectedKeys)
                trace?.phase('projection', result.revision)
                try { await projectReceivedUnits(result, baseline) }
                finally { await store.lwwFinishReceive(header) }
                trace?.phase('settled', result.revision)
                return result
            }).catch((error: unknown) => {
                trace?.failed(error)
                throw error
            })
        },
        async applyStoredLwwReceive(request, signal) {
            if (!dependencies.store.nativeReceive) throw new Error('LWW receive is unavailable')
            return traceNativeReceive({ bindingAuthority: request.bindingAuthority, requestId: request.requestId }, signal)
        },
        captureStoredReceiveDiscard: (characterId, conversationId) => pendingStoredReceiveRecovery?.captureDiscard(characterId, conversationId) ?? null,
        async resolveStoredReceiveConflict(request): Promise<PersistentReceiveConflictOutcome> {
            const conflict = receiveConflict
            const action = request.action === 'save-separate-copy' ? conflict?.action.saveCopy
                : request.action === 'discard-covered-edits' ? conflict?.action.discard : undefined
            if (!action || request.id !== conflict?.id || committedWorkingSetRecovery) return { kind: 'conflict-changed' }
            try {
                const result = await action()
                if (request.action === 'save-separate-copy' && receiveConflict) return { kind: 'conflict-changed' }
                return { kind: result.projection === 'applied' ? 'resolved' : 'committed-refresh-required' }
            } catch (error) {
                if (!(error instanceof ConversationJournalConflictError) || error.reason !== 'journal-changed') throw error
                if (receiveConflict === conflict) publishReceiveConflict()
                return { kind: 'conflict-changed' }
            }
        },
        drainLwwDeferred: authorityEpoch => drainLwwDeferred(authorityEpoch),
        async commitPersistentUnitIntent(reason, mutations, conversations, wholeMessages, projectionObserver, check) {
            // Translation reads the effective identity records, so unsaved mirror
            // edits reach them first.
            dependencies.state.beforeCapture?.()
            const translated = translatePersistentRootUnitIntents(mutations)
            await coordinator.commitPersistentUnitIntent(reason, translated, conversations, wholeMessages, async (revision, units) => {
                const affectedKeys = unitIntentAffectedKeys(units, conversations ?? [])
                for (const value of wholeMessages ?? []) affectedKeys.push(JSON.stringify(['messages', value.characterId, value.conversationId]))
                const windowed = workingSet.selectedConversationMode === 'windowed'
                try { await projectAppliedUnits({ revision, affectedKeys }, undefined, true, projectionObserver) }
                catch (error) {
                    if (!windowed) coordinator.markCommittedWorkingSetRefreshRequired(revision, error)
                    throw error
                }
            }, check)
        },
        async commitPreparedUnitIntent(reason, prepare, applyToLive, lifecycle, write) {
            if (lifecycle?.nativeGenerationPatch && applyToLive) throw new PersistentMutationFencedError()
            dependencies.state.beforeCapture?.()
            let affectedKeys: string[] = []
            return coordinator.commitPreparedUnitIntent(reason, async (revision) => {
                const lease = await dependencies.store.acquireRevision(revision)
                let prepared: PreparedUnitIntent | null
                let elsewhere: SelectionElsewhere | undefined
                try {
                    prepared = await prepare(lease)
                    if (prepared?.unitMutations.some(({ key }) => key.startsWith('["root"'))) elsewhere = await readSelectionElsewhere(lease)
                } finally { await releasePersistentRevisionLease(lease) }
                if (!prepared) return null
                const translated = translatePersistentRootUnitIntents(prepared.unitMutations, elsewhere)
                affectedKeys = unitIntentAffectedKeys(translated, prepared.conversations)
                return { unitMutations: translated, conversations: prepared.conversations }
            }, async (revision, rebaseEdits) => {
                const windowed = workingSet.selectedConversationMode === 'windowed'
                try {
                    if (applyToLive) await applyToLive(revision)
                    else await projectAppliedUnits({ revision, affectedKeys }, undefined, true, rebaseEdits && !windowed ? {
                        beforeProjection() {
                            // Check at publication, since the editor can save during the store read.
                            const session = workingSet.activeConversationSession
                            if (session && session.version !== session.persistedVersion) rebaseEdits(session)
                        },
                        afterProjection() {},
                    } : write?.projectionObserver)
                } catch (error) {
                    if (!windowed) coordinator.markCommittedWorkingSetRefreshRequired(revision, error)
                    throw error
                }
            }, Boolean(applyToLive), lifecycle, write?.check)
        },
        async readSettingsChangedElsewhere(reader, fields) {
            const changed: Record<string, unknown> = {}
            if (!fields.length) return changed
            const known: Record<string, unknown> = Object.fromEntries(coordinator.capturePersistentBaselineEntries())
            const { fields: root, orders } = await readRootSelection(reader, { fields: [...fields, 'protectedPresetValues'] as (keyof PersistentRoot)[], orders: ['personas'] })
            const elsewhere = await readSelectionElsewhere(reader)
            for (const field of fields) {
                // A field that belongs to the selected preset is stored there.
                const read = [{ key: JSON.stringify(['root', field]), type: 'delete' as const }]
                const [{ key }] = translatePersistentRootUnitIntents(read, elsewhere)
                const moved = key !== translatePersistentRootUnitIntents(read)[0].key
                    || (field === 'selectedPersona' && elsewhere.personaIds)
                const [kind, id, name = field] = JSON.parse(key) as string[]
                const [stored, before] = (kind === 'preset'
                    ? [(await reader.readPreset(id))?.value, coordinator.capturePresetRecordBaseline().find((preset) => preset['id'] === id)]
                    : kind === 'appearance-preset'
                        ? [
                            (await readRootSelection(reader, { members: { appearancePresets: [id] } })).members.appearancePresets[id],
                            (known.appearancePresets as Database['appearancePresets'] | undefined)?.find((preset) => preset.id === id),
                        ]
                        : kind === 'preset-protected' ? [root.protectedPresetValues, known.protectedPresetValues]
                        : [root, known]) as (Record<string, unknown> | undefined)[]
                if (!moved && (!stored || !before || !Object.hasOwn(stored, name) || canonicalValuesEqual(stored[name], before[name]))) continue
                const value = stored?.[name]
                changed[field] = field === 'selectedPersona' && typeof value === 'string'
                    ? Math.max(0, orders.personas?.indexOf(value) ?? 0)
                    : value
            }
            return changed
        },
        get revision() {
            return coordinator.revision
        },
        get mutationGeneration() {
            return coordinator.mutationGeneration
        },
        peekDisplayRecordRevision(characterId, conversationId) {
            const target = workingSet.captureSelectedConversationTarget()
            if (activatedLibraryGuard || !target || target.characterId !== characterId || target.conversationId !== conversationId) return null
            const revision = coordinator.peekDisplayRecordRevision(characterId, conversationId, dependencies.state.captureDisplayPreset?.())
            return revision === target.storeRevision ? revision : null
        },
        getStorageAuthorityEpoch: () => coordinator.storageAuthorityEpoch,
        assertPersistentMutationAllowed: (expectedAuthorityEpoch) =>
            coordinator.assertPersistentMutationAllowed(expectedAuthorityEpoch),
        markCommittedWorkingSetRefreshRequired: (revision, error) =>
            coordinator.markCommittedWorkingSetRefreshRequired(revision, error),
        get pendingWorkingSetRefreshRevision() {
            return coordinator.pendingWorkingSetRefreshRevision
        },
        async initializeActiveWorkingSet(database) {
            if (activatedLibraryGuard) throw new PersistentMutationFencedError()
            dependencies.state.afterRemoteApply?.()
            const result = await workingSet.initializeActiveWorkingSet(database)
            // The loaded working set must not overwrite what a ticket that outlived the old one commits.
            const authorityEpoch = coordinator.storageAuthorityEpoch
            const reinstall = reinstallNativeGenerations()
            // A terminal adoption also requests a drain. Join it to startup before taking the save queue.
            const drain: Promise<void> = reinstall.finally(() => {
                if (queuedNativeDrain?.promise === drain) queuedNativeDrain = undefined
            }).then(() => drainLwwDeferred(authorityEpoch))
            queuedNativeDrain = { authorityEpoch, promise: drain }
            startupDrainFailure = null
            try {
                await drain
            } catch (error) {
                // What failed before it has already fenced the page. The refresh will retry the drain.
                if ((nativeRecoveries.size > 0 || dependencies.store.nativeReceive) && coordinator.pendingWorkingSetRefreshRevision !== null) {
                    startupDrainFailure = { error }
                    return result
                }
                if (error instanceof PersistentMutationFencedError && !(dependencies.store.nativeReceive && error.replacing)) throw error
                if (drainLeftRows()) startupDrainFailure = { error }
                else reportDrainFailure(error)
            }
            const reinstalled = await reinstall
            // A recreated WebView starts from a projection of the current
            // revision, so the cursor is realigned with it, unless the drain failed.
            if (!deferredReceive) await commitContentCursor(coordinator.revision)
            // Without native's list a surviving ticket is unguarded, so editing waits for a refresh retry.
            if (!reinstalled || startupDrainFailure) {
                coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, nativeReinstallFailure?.error ?? startupDrainFailure?.error)
            }
            return result
        },
        async refreshActiveWorkingSetFromStore(revision) {
            const fence = await acquireCommittedWorkingSetRefreshFence()
            try {
                return await fence.refreshCommittedWorkingSet(revision)
            } finally {
                fence.release()
            }
        },
        retryCommittedWorkingSetRefresh() {
            if (committedWorkingSetRecovery) return committedWorkingSetRecovery
            return startRecovery(async () => {
                if (coordinator.pendingWorkingSetRefreshRevision === null) return null
                // Tickets native may still commit for are guarded again before the working set reloads.
                if (nativeReinstallFailure && !await reinstallNativeGenerations()) {
                    return requireCommittedRefresh(coordinator.revision, nativeReinstallFailure?.error)
                }
                if (pendingStoredReceiveRecovery) {
                    const recovered = await pendingStoredReceiveRecovery.retry()
                    if (pendingStoredReceiveRecovery || recovered.projection === 'applied') return recovered
                }
                // A fenced native adoption keeps the edits it held until adopting again clears it. A
                // ticket that cannot be adopted stops guarding, and its target reloads below.
                const adopted = nativeRecoveries.size > 0 ? await retryNativeAdoptions() : null
                // An adoption that clears the refresh still leaves a failed startup drain's reload below.
                if (adopted && adopted !== 'reload' && !(startupDrainFailure && adopted.projection === 'applied')) return adopted
                const revision = coordinator.pendingWorkingSetRefreshRevision ?? (adopted ? coordinator.revision : null)
                if (revision === null) return null
                const changes = pendingRefreshChangeSet
                const epoch = coordinator.storageAuthorityEpoch
                const guardedRecovery = activatedLibraryGuard !== null || hasRetryableCommittedWorkingSetContinuation(runtime, epoch)
                let adoptedEpoch = epoch
                let ownsRefreshFence = false
                const releaseRecovery = claimCommittedWorkingSetRecovery(runtime, epoch,
                    activatedLibraryGuard?.owner ?? Symbol('critical-working-set-recovery'),
                    () => ownsRefreshFence || coordinator.storageAuthorityEpoch === adoptedEpoch)
                try {
                    const fence = await acquireCommittedWorkingSetRefreshFence()
                    ownsRefreshFence = true
                    let outcome: CommittedApplyOutcome
                    try {
                        outcome = await fence.refreshCommittedWorkingSet(revision, {changeSet: changes ?? undefined})
                    } finally {
                        adoptedEpoch = coordinator.storageAuthorityEpoch
                        ownsRefreshFence = false
                        fence.release()
                    }
                    if (guardedRecovery) rebaseCommittedWorkingSetContinuation(runtime, epoch, adoptedEpoch)
                    if (guardedRecovery && outcome.projection === 'applied') {
                        try { await continueCommittedWorkingSetRefresh(outcome.revision, runtime, adoptedEpoch) }
                        catch (error) {
                            if (coordinator.storageAuthorityEpoch !== adoptedEpoch) throw error
                            return requireCommittedRefresh(outcome.revision, error)
                        }
                    }
                    // A drain cannot run while the refresh is pending, so the startup drain follows it.
                    if (startupDrainFailure && outcome.projection === 'applied') {
                        // The refresh reread every row the failed drain committed, so the cursor may pass them.
                        startupDrainFailure = null
                        if (!deferredContentPending) await commitContentCursor(outcome.revision)
                        try {
                            await drainLwwDeferred()
                        } catch (error) {
                            if (drainLeftRows()) startupDrainFailure = { error }
                            if (error instanceof PersistentMutationFencedError) throw error
                            if (startupDrainFailure) return requireCommittedRefresh(coordinator.revision, error)
                            reportDrainFailure(error)
                        }
                    }
                    return outcome
                } finally { releaseRecovery() }
            })
        },
        runStorageOnlyMutation: (operation) =>
            coordinator.runStorageOnlyMutation(operation),
        markPersistentDataDirty: (estimatedBytes) =>
            coordinator.markPersistentDataDirty(estimatedBytes),
        flushPendingData: (reason) => coordinator.flushPendingData(reason),
        flushPendingDataLocally: (reason) =>
            coordinator.flushPendingDataLocally(reason),
        flushPendingDataLocallyForCheckpoint: (reason, untilSettled) =>
            coordinator.flushPendingDataLocallyForCheckpoint(reason, untilSettled),
        capturesImmutableCharacters: () => coordinator.capturesImmutableCharacters,
        pendingConversationMutationDiagnostics: () => coordinator.pendingConversationMutationDiagnostics,
        async acknowledgeGenerationCompletion(expectedAuthorityEpoch = coordinator.storageAuthorityEpoch) {
            coordinator.assertPersistentMutationAllowed(expectedAuthorityEpoch)
            await coordinator.flushPendingDataLocally('generation-completion')
            coordinator.assertPersistentMutationAllowed(expectedAuthorityEpoch)
            await drainLwwDeferred(expectedAuthorityEpoch)
        },
        commitCharacterAddition: (request, reason) =>
            coordinator.commitCharacterAddition(request, reason),
        activateCharacter,
        activateConversation: (id, options) => workingSet.activateConversation(id, options),
        getActiveConversationSession: () =>
            workingSet.activeConversationSession,
        getSelectedConversationMode: () => workingSet.selectedConversationMode,
        getActiveConversationViewportSource: () =>
            workingSet.activeConversationViewportSource,
        subscribeActiveConversationViewportSource: (listener) =>
            workingSet.subscribeActiveConversationViewportSource(listener),
        captureSelectedConversationTarget: () =>
            workingSet.captureSelectedConversationTarget(),
        captureSelectedConversationAuthority: () =>
            workingSet.captureSelectedConversationAuthority(),
        recordSelectedCharacterLastInteraction: (authority, before, after) =>
            coordinator.recordSelectedCharacterLastInteraction(authority, before, after),
        acquireCompleteConversation: (reason, target, assertPublicationAllowed) =>
            workingSet.acquireCompleteConversation(reason, target ?? undefined, assertPublicationAllowed),
        captureWindowedMessageMutation: (target, absoluteIndex, evidence) => workingSet.captureWindowedMessageMutation(target, absoluteIndex, evidence),
        captureWindowedConversationMutationController: (target, chat, absoluteStartIndex) =>
            workingSet.captureWindowedConversationMutationController(
                target,
                chat,
                absoluteStartIndex,
            ),
        editWindowedChatList: (target, edit) =>
            workingSet.editWindowedChatList(target, edit),
        tryDemoteSelectedConversation: (target) =>
            workingSet.tryDemoteSelectedConversation(target ?? undefined),
        refreshSelectedConversationAfterReplacement: (
            target,
            expectedSession,
        ) => coordinator.pendingWorkingSetRefreshRevision === null &&
            workingSet.refreshSelectedConversationAfterReplacement(
                target,
                expectedSession,
            ),
        invalidateActiveConversationSession: () =>
            workingSet.invalidateActiveConversationSession(),
        deactivateActiveWorkingSet: () => workingSet.deactivate(),
        reconcileActiveCharacterIds: (database, selectedCharacterId) =>
            workingSet.reconcileActiveCharacterIds(
                database,
                selectedCharacterId,
            ),
        getNavigationGeneration: () => workingSet.navigationGenerationToken,
        fenceNavigation: () => workingSet.fenceNavigation(),
        invalidateNavigation: () => workingSet.invalidateNavigation(),
        replacePersistentDatabase: async (database, reason, options) => {
            options?.signal?.throwIfAborted()
            if (
                !options?.authoritative &&
                hasIncompletePersistentWorkingSet(database, workingSetResidency)
            ) {
                return Promise.reject(
                    new Error(
                        'Cannot replace persistent data from an incomplete persistent working set',
                    ),
                )
            }
            if (isTauri && options?.upstreamImport) {
                const candidate = await dependencies.prepareDatabase(database)
                const {prepareBoundLibraryReplacement} = await import('./sync/bindingRegistry')
                const binding = await prepareBoundLibraryReplacement()
                const {acquireUpstreamImportPause, confirmUpstreamLibraryReplacement} = await import('./upstreamReplacement')
                if (!(await confirmUpstreamLibraryReplacement(binding.bound, options.upstreamImportWarnings, options))) throw new DOMException('Import cancelled', 'AbortError')
                options.signal?.throwIfAborted()
                const plugins = await import('../plugins/apiV3/v3.svelte')
                let pause: Awaited<ReturnType<typeof acquireUpstreamImportPause>>
                let pluginsFenced = false
                try {
                    await binding.fence()
                    pluginsFenced = true
                    await plugins.fencePluginExecutionForAuthorityReplacement()
                    pause = await acquireUpstreamImportPause(runtime, reason)
                } catch (error) {
                    try {
                        if (pluginsFenced) await plugins.restartPluginsAfterAuthorityReplacement()
                        await binding.assertAuthority()
                        await binding.resume()
                    } catch {} finally { binding.release() }
                    throw error
                }
                let committed = false
                let acceptedRevision = pause.fence.revision
                const restartPlugins = async () => {
                    await plugins.invalidatePluginCachesAfterAuthorityReplacement()
                    await plugins.restartPluginsAfterAuthorityReplacement()
                    options.onPluginsRestarted?.()
                }
                runtime.setActivatedLibraryRecoveryLifecycle(pause.token, {
                    beforeRefresh: () => binding.assertAuthority(),
                    afterRefresh: restartPlugins,
                })
                try {
                    if ((options.expectedRevision !== undefined && options.expectedRevision !== pause.fence.revision) ||
                        (options.expectedMutationGeneration !== undefined && options.expectedMutationGeneration !== pause.token.mutationGeneration)) {
                        throw new PersistentMutationFencedError()
                    }
                    await binding?.assertAuthority()
                    options.signal?.throwIfAborted()
                    const result = await dependencies.store.replaceFromDatabase(candidate, pause.fence.revision, [], options.pluginStorageValues,
                        binding.bound ? {bindingAuthority:binding.state.targetAuthority,requestId:crypto.randomUUID()} : undefined)
                    committed = true
                    acceptedRevision = result.revision
                    const outcome = await pause.fence.refreshCommittedWorkingSet(result.revision)
                    await restartPlugins()
                    pause.complete()
                    await pause.finish()
                    await coordinator.finishUpstreamReplacementPublication(outcome.revision, options.publishOfficial)
                    await binding?.resume()
                    return outcome
                } catch (error) {
                    let abortedUnchanged = false
                    if (!committed) {
                        try {
                            const unchangedRevision = await readCurrentRevision(dependencies.store)
                            if (unchangedRevision !== pause.fence.revision || coordinator.revision !== pause.fence.revision) throw new PersistentMutationFencedError()
                            await plugins.restartPluginsAfterAuthorityReplacement()
                            await pause.abortUnchanged(async () => { await binding.assertAuthority() })
                            abortedUnchanged = true
                            await binding.resume()
                        } catch { await pause.finish() }
                    } else await pause.finish()
                    if (!abortedUnchanged) {
                        coordinator.markCommittedWorkingSetRefreshRequired(acceptedRevision, error)
                        registerCommittedWorkingSetContinuation(acceptedRevision, runtime, runtime.getStorageAuthorityEpoch(), async () => {
                            await binding.assertAuthority()
                            await coordinator.finishUpstreamReplacementPublication(coordinator.revision, options.publishOfficial)
                            await binding.resume()
                        }, undefined, true)
                    }
                    throw error
                }
            }
            return coordinator.replacePreparedPersistentDatabase(
                () => dependencies.prepareDatabase(database),
                reason,
                options,
            )
        },
        mutatePersistentPluginStorage: (reason, mutations, check) =>
            coordinator.mutatePersistentPluginStorage(reason, mutations, check),
        mutatePersistentPresets: (reason, mutate, bodies) =>
            coordinator.mutatePersistentPresets(reason, mutate, bodies),
        appendPersistentRootModule: (reason, input, signal) =>
            coordinator.appendPersistentRootModule(reason, input, signal),
        mutateConversationBinding: (
            characterId,
            conversationId,
            patch,
            publish,
            expected,
        ) =>
            coordinator.mutateConversationBinding(
                characterId,
                conversationId,
                patch,
                publish,
                expected,
            ),
        expirePersistentTrash: (now) => coordinator.expirePersistentTrash(now),
        // A windowed selection is not promoted: the mutation reads no conversation.
        mutateCharacterDetailFields: (characterId, reason, mutate, readResident) =>
            coordinator.mutateCharacterDetailFields(characterId, reason, mutate, readResident),
        async mutatePersistentCharacterDetail(characterId, reason, mutate, options) {
            const commit = () => coordinator.mutatePersistentCharacterDetail(characterId, reason, mutate, options)
            // The coordinator writes a windowed selection by unit where it can project the committed units.
            return dependencies.state.captureWorkingSetDatabase ? commit() : withCompleteCharacter(characterId, commit)
        },
        deletePersistentCharacters: (characterIds, reason) => {
            const selectedId = workingSet.captureSelectedConversationTarget()?.characterId
            const remove = () => coordinator.deletePersistentCharacters(characterIds, reason)
            return selectedId !== undefined && characterIds.includes(selectedId)
                ? withCompleteCharacter(selectedId, remove)
                : remove()
        },
        replacePersistentCompleteCharacter: (
            characterId,
            reason,
            mutate,
            options,
        ) =>
            withCompleteCharacter(characterId, () => coordinator.replacePersistentCompleteCharacter(
                characterId,
                reason,
                mutate,
                options,
            )),
        replacePersistentConversation: (
            characterId,
            conversationId,
            reason,
            replacement,
            options,
        ) =>
            coordinator.replacePersistentConversation(
                characterId,
                conversationId,
                reason,
                replacement,
                options,
            ),
        upsertPersistentCompleteCharacter: (
            characterId,
            reason,
            createOrMutate,
            options,
        ) =>
            withCompleteCharacter(characterId, () => coordinator.upsertPersistentCompleteCharacter(
                characterId,
                reason,
                createOrMutate,
                options,
            )),
        readPersistentCharacterDetail: (characterId, reason) =>
            coordinator.readPersistentCharacterDetail(characterId, reason),
        readPersistentCompleteCharacter: (characterId, reason) =>
            coordinator.readPersistentCompleteCharacter(characterId, reason),
        readPersistentConversation: (characterId, conversationId, reason) =>
            coordinator.readPersistentConversation(
                characterId,
                conversationId,
                reason,
            ),
        readPersistentConversationAt: (characterId, orderedPosition, reason) =>
            coordinator.readPersistentConversationAt(
                characterId,
                orderedPosition,
                reason,
            ),
        readPersistentSelectedConversation: (characterId, reason) =>
            coordinator.readPersistentSelectedConversation(characterId, reason),
        capturePersistentMutationToken: (reason, options) =>
            coordinator.capturePersistentMutationToken(reason, options),
        async acquireDestructiveReplacementFence(expected) {
            const owner = await coordinator.acquireDestructiveReplacementFence(expected)
            const heldRevision = coordinator.revision
            let released = false
            let releasing: Promise<void> | undefined
            return {
                revision: heldRevision,
                refreshCommittedWorkingSet(revision, options) {
                    options = options && {
                        ...options,
                        changeSet: options.changeSet ? captureChanges(options.changeSet) : undefined,
                    }
                    if (released) {
                        return Promise.reject(
                            new Error(
                                'Destructive persistent replacement fence was released',
                            ),
                        )
                    }
                    return refreshCommittedWorkingSet(revision, owner, options)
                },
                release(options) {
                    if (releasing) return releasing
                    if (released) return
                    const finish = () => {
                        coordinator.releaseDestructiveReplacementFence(owner)
                        released = true
                        // Nothing else can commit while the fence is held, so a later
                        // revision is the holder's own change and sync must send it.
                        const committed = coordinator.revision
                        if (committed <= heldRevision) return
                        try {
                            dependencies.onLocalRevision?.(committed)
                        } catch (error) {
                            dependencies.onBackgroundError?.(error)
                        }
                    }
                    if (!options?.verifyStoreRevision || coordinator.revision > heldRevision) return finish()
                    releasing = (async () => {
                        try {
                            const latestRevision = await readCurrentRevision(dependencies.store)
                            if (latestRevision > coordinator.revision) coordinator.markCommittedWorkingSetRefreshRequired(
                                latestRevision, new Error('Native commit completed without a working-set acknowledgement'))
                        } catch (error) {
                            coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, error)
                        } finally { finish() }
                    })()
                    return releasing
                },
            }
        },
        acquireCommittedWorkingSetRefreshFence,
        materializePersistentDatabaseSnapshot: (reason) =>
            coordinator.materializePersistentDatabaseSnapshot(reason),
        materializePersistentDatabaseSnapshotWithRevision: (reason, options) =>
            coordinator.materializePersistentDatabaseSnapshotWithRevision(
                reason,
                options,
            ),
        async releaseInactiveWorkingSet(canRelease, isCurrent) {
            const token = await coordinator.capturePersistentMutationToken(
                'plugin-scalable-working-set',
            )
            const selectedCharacterId =
                dependencies.state.getSelectedCharacterId() ?? null
            const selectedConversationId =
                dependencies.state.getSelectedConversationId?.() ?? null
            const navigationGeneration = workingSet.navigationGenerationToken
            const database = await projectScalableWorkingSetAtRevision(
                dependencies.store,
                token.revision,
                {
                    selectedCharacterId,
                    selectedConversationId,
                    activeCharacterIds: workingSet.activeCharacterIds,
                    prepareRoot: dependencies.prepareRoot,
                },
            )
            const releaseAllowed = canRelease ? await canRelease() : true
            if (
                !releaseAllowed ||
                isCurrent?.() === false ||
                token.revision !== coordinator.revision ||
                token.mutationGeneration !== coordinator.mutationGeneration ||
                navigationGeneration !== workingSet.navigationGenerationToken ||
                selectedCharacterId !==
                    (dependencies.state.getSelectedCharacterId() ?? null) ||
                selectedConversationId !==
                    (dependencies.state.getSelectedConversationId?.() ?? null)
            )
                return false
            workingSet.invalidateNavigation()
            const activeCharacterIds = workingSet.reconcileActiveCharacterIds(
                database,
                selectedCharacterId,
            )
            dependencies.state.replaceDatabase(
                database,
                activeCharacterIds,
                true,
            )
            dependencies.state.restoreSelection?.(
                selectedCharacterId,
                selectedConversationId,
            )
            const resident = dependencies.state.captureSelectedCharacter()
            if (
                resident &&
                !coordinator.adoptHydratedCharacter(
                    token.revision,
                    token.mutationGeneration,
                    resident,
                )
            )
                return false
            return true
        },
        assertNativeGenerationPreparationCurrent: (token) => coordinator.assertNativeGenerationPreparationCurrent(token),
        installNativeGenerationGuard(ticket, target, effectKeys = []) {
            nativeGuard.install(ticket, target, effectKeys)
            recordNativeTicket(ticket, target)
        },
        setNativeGenerationEffectKeys: (ticket, effectKeys) => nativeGuard.setEffectKeys(ticket, effectKeys),
        followNativeGenerationStream,
        followNativeGenerationCommit: catchUpNativeGeneration,
        settleNativeGeneration,
        followStalledNativeGeneration,
        finishNativeReroll,
        adoptNativeGenerationCommit: (proof, beforeNewerReply) => coordinator.enqueueWithoutFlush(() => adoptNativeCommit(proof, { beforeNewerReply })),
        async adoptNativeGenerationCommitInQueue(token, proof) {
            coordinator.assertPausedPersistentWrites(token)
            await adoptNativeCommit(proof, { token })
        },
        async adoptNativeScriptCommitInQueue(token, commit) {
            coordinator.assertPausedPersistentWrites(token)
            return adoptNativeScriptCommit(commit, token)
        },
        requireNativeScriptCommitRefresh(commit, error) {
            owedScriptCommits.push(commit)
            // The refresh loads the stored head, which holds the commit. Marking at the current revision
            // keeps the storage authority, so what other operations wait for under it stays.
            coordinator.markCommittedWorkingSetRefreshRequired(coordinator.revision, error)
        },
        closeNativeGenerations: (boundMs) => trackNative(nativeGuard.close(boundMs)),
        getNativeGenerationGuards: () => nativeGuard.snapshot(),
        markNativeGenerations: () => nativeGuard.mark(),
        getNativeReplySince: (target, mark) => nativeGuard.guardedSince(target, mark) ? nativeReplies.get(nativeReplyKey(target)) : undefined,
        waitForNativeGenerationTarget: ({ characterId, conversationId }) => nativeGuard.holdConflict([
            { kind: 'conversation', key1: characterId, key2: conversationId },
        ])?.settled ?? Promise.resolve('released'),
        waitForStalledNativeRecovery: target => Promise.race(stalledNativeSends(target).map(({ reached }) => reached)),
        getStalledNativeSend: target => stalledNativeSends(target)[0]?.outcome,
        async adoptNativeTargetCommits({ characterId, conversationId }) {
            const adopting = nativeGuard.holdWrite({ conversations: [{ type: 'replace-range', characterId, conversationId }] })
            if (adopting && await adopting.settled === 'fenced') return 'fenced'
            if (!nativeGuard.snapshot().some((entry) => entry.characterId === characterId && entry.conversationId === conversationId)) return 'released'
            const revision = await readCurrentRevision(dependencies.store)
            if (revision <= coordinator.revision) return 'released'
            return nativeGuard.holdConflict([{ kind: 'conversation', key1: characterId, key2: conversationId }], revision)?.settled ?? 'released'
        },
        publishCurrentOfficialRevision: () =>
            coordinator.publishCurrentOfficialRevision(),
        hasPendingOfficialPublication: () =>
            coordinator.hasPendingOfficialPublication,
    }
    return runtime
}
