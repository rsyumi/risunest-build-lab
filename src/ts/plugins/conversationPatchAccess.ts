import type { Chat, Message } from '../storage/database.svelte'
import { valuesEqual } from '../process/conversationOperationContext'
import { snapshotResponse } from '../responseVariants'
import type { WindowedConversationOverlay, WindowedRowTarget } from '../storage/windowedConversationOverlay'
import { getGenerationOutputPhase, type GenerationOutputWrite } from '../process/generationOutputPhase'
import { prepareGenerationMetadataPatch } from '../process/generationRequestPhase'
import type { NativeGenerationPatchScope } from '../storage/nativeGeneration'
import type { ActiveConversationSession } from '../storage/activeConversationSession'
import type { CompleteConversationLease, SelectedConversationTarget } from '../storage/activeWorkingSet.svelte'
import type { DataRevision, GeneratingConversation } from '../storage/persistentDataStore'
import type { ScopedRevisionReader } from '../storage/storeSelectors'
import type { PreparedUnitIntent, PreparedUnitPublicationLifecycle, WindowedConversationPersistenceAuthority } from '../storage/saveCoordinator'
import { captureConversationMetadata } from '../storage/activeConversationSession'
import { draftVariables, variableMap, writeVariables } from '../storage/selectedConversationLifecycle'
import { storeFirstChat } from '../storage/shownDefaults'
import {
    patchSetsMessageData,
    planLiveConversationPatch,
    planStoredConversationPatch,
    prepareConversationPatchCommit,
    type ConversationPatchRequest,
    type ConversationPatchResult,
    type ConversationPatchRun,
} from './conversationPatch'
import { throwIfAborted } from './pluginQueryInput'

const PATCH_REASON = 'plugin-conversation-patch'

export interface ConversationPatchAccessDependencies {
    commitStreamingPatch(request: ConversationPatchRequest, signal?: AbortSignal, processingWrite?: GenerationOutputWrite): Promise<ConversationPatchResult | null>
    flushPendingData(reason: string): Promise<void>
    getPersistentRevision(): DataRevision
    captureSelectedConversationTarget(): SelectedConversationTarget | null
    acquireCompleteConversation(reason: string, target: SelectedConversationTarget): Promise<CompleteConversationLease>
    getActiveConversationSession(): ActiveConversationSession | null
    captureSelectedConversationAuthority?(): WindowedConversationPersistenceAuthority | null
    /** The live object of the selected conversation, the one its session renders. */
    getSelectedConversation(): Chat | null
    /** The selected conversation while a generation runs, or a conversation being rerolled. */
    isConversationGenerating(target: GeneratingConversation): boolean
    /** Whether a native send answers the conversation. It places its reply in the rows as they are then. */
    isNativeGenerationTarget?(target: GeneratingConversation): boolean
    isGenerationRequestPhaseOpen(target: GeneratingConversation): boolean
    trackConversationPatch(target: GeneratingConversation): () => void
    commitPreparedUnitIntent(
        reason: string,
        prepare: (reader: ScopedRevisionReader) => Promise<PreparedUnitIntent | null>,
        lifecycle?: PreparedUnitPublicationLifecycle,
    ): Promise<DataRevision | null>
}

export interface ConversationPatchAccess {
    patchConversation(request: ConversationPatchRequest, signal?: AbortSignal, scope?: NativeGenerationPatchScope | null): Promise<ConversationPatchResult>
}

// Only fields the patch changed are published. An editor, chunk or script can update another
// field while the expected-revision commit is in flight.
export function publishFields<T extends object>(before: T, after: T, current: T): T {
    const result = { ...current }
    for (const key of new Set([...Object.keys(before), ...Object.keys(after)]) as Set<keyof T>) {
        if (valuesEqual(before[key], after[key]) || !valuesEqual(current[key], before[key])) continue
        if (Object.hasOwn(after, key)) result[key] = after[key]
        else delete result[key]
    }
    return result
}

function mergePendingMessage(before: Message, after: Message, current: Message): Message {
    const base = before.responseVariants
    const planned = after.responseVariants
    const live = current.responseVariants
    if (!base || !planned || valuesEqual(base, live)) {
        return before.chatId && before.chatId !== current.chatId ? current : publishFields(before, after, current)
    }
    // Switching candidates keeps the carrier's chatId. Only the originally selected response owns the patch.
    if (!live || live.groupId !== base.groupId) return current
    const original = base.candidates.find(candidate => candidate.id === base.selectedId)
    const patched = planned.candidates.find(candidate => candidate.id === base.selectedId)
    const target = live.candidates.find(candidate => candidate.id === base.selectedId)
    if (!original || !patched || !target || original.messages.length !== target.messages.length ||
        patched.messages.length !== target.messages.length) return current
    const selected = live.selectedId === base.selectedId
    const merged = selected ? publishFields(before, after, current) : { ...current }
    const messages = target.messages.map((row, i) => selected && i === target.messages.length - 1
        ? snapshotResponse([merged])[0]
        : publishFields(original.messages[i], patched.messages[i], row))
    merged.responseVariants = { ...live, candidates: live.candidates.map(candidate =>
        candidate === target ? { ...candidate, messages } : candidate) }
    return merged
}

/** Holds every row a patch rewrites so the overlay can advance by position, even for duplicate IDs. */
export function holdPatchedRows(overlay: WindowedConversationOverlay) {
    const held = new Map<WindowedRowTarget, (current: Message) => Message>()
    const release = () => {
        overlay.releaseAll(held.keys())
        held.clear()
    }
    return {
        hold(runs: readonly ConversationPatchRun[], original: (index: number) => Message) {
            const rows = runs.flatMap(run => run.messages.map((after, offset) => {
                const index = run.start + offset
                return { index, message: original(index), after }
            }))
            overlay.bindAll(rows).forEach((target, position) => {
                const { message, after } = rows[position]
                held.set(target, current => mergePendingMessage(message, after, current))
            })
        },
        release,
        committed(revision: DataRevision) { overlay.mergePendingRows(revision, held) },
        retire: release,
    }
}

export function createConversationPatchAccess(dependencies: ConversationPatchAccessDependencies): ConversationPatchAccess {
    const busy = (): ConversationPatchResult => ({ status: 'busy', revision: dependencies.getPersistentRevision() })
    const isGenerating = (request: ConversationPatchRequest) =>
        dependencies.isConversationGenerating(request) && !dependencies.isNativeGenerationTarget?.(request)
    const selectedTarget = (request: ConversationPatchRequest) => {
        const selected = dependencies.captureSelectedConversationTarget()
        return selected?.characterId === request.characterId && selected.conversationId === request.conversationId
            ? selected
            : null
    }

    async function commitThroughStore(
        request: ConversationPatchRequest,
        signal: AbortSignal | undefined,
        admitted: (revision: DataRevision) => boolean,
        duringRequest = false,
        overlay?: WindowedConversationOverlay,
        nativeGenerationPatch?: NativeGenerationPatchScope,
    ): Promise<ConversationPatchResult> {
        const attempt: { outcome?: ConversationPatchResult; adopt?: (revision: DataRevision) => Promise<void> } = {}
        storeFirstChat(request.characterId)
        const rows = overlay && holdPatchedRows(overlay)
        const revision = await dependencies.commitPreparedUnitIntent(PATCH_REASON, async (reader) => {
            rows?.release()
            // Runs after pending writes are flushed, with no other write in between until the commit lands.
            if (!admitted(reader.revision)) {
                attempt.outcome = busy()
                return null
            }
            throwIfAborted(signal)
            let original!: (index: number) => Message
            const planned = await planStoredConversationPatch(reader, request, read => { original = read })
            throwIfAborted(signal)
            if (!admitted(reader.revision)) {
                attempt.outcome = busy()
                return null
            }
            if (planned.kind === 'conflict') {
                attempt.outcome = { status: 'conflict', conflict: planned.conflict, revision: reader.revision }
                return null
            }
            if (duringRequest && !nativeGenerationPatch) attempt.adopt = prepareGenerationMetadataPatch(request, reader.revision) ?? undefined
            rows?.hold(planned.runs, original)
            return prepareConversationPatchCommit(request, planned)
        }, rows || nativeGenerationPatch ? {
            nativeGenerationPatch: nativeGenerationPatch && { ...nativeGenerationPatch, mergePendingMessage },
            committed(revision) { rows?.committed(revision) },
            retire() { rows?.release() },
        } : undefined).finally(() => rows?.release())
        // A conflict on a superseded revision can be followed by a successful retry.
        if (revision === null) return attempt.outcome!
        await attempt.adopt?.(revision)
        return { status: 'applied', revision }
    }

    const commitToOtherConversation = async (request: ConversationPatchRequest, signal: AbortSignal | undefined) => {
        const result = await commitThroughStore(request, signal, () => !isGenerating(request))
        const phase = getGenerationOutputPhase(request)
        return result.status === 'busy' && phase ? patchConversation(request, signal) : result
    }

    // The session adopts the commit as persisted metadata, which keeps the generation's
    // continuation point; the generation waits for this patch before it applies its response.
    const commitDuringRequest = (request: ConversationPatchRequest, signal: AbortSignal | undefined, scope?: NativeGenerationPatchScope) => {
        const initialTarget = selectedTarget(request)
        const initialSession = dependencies.getActiveConversationSession()
        const initialAuthority = dependencies.captureSelectedConversationAuthority?.()
        const admitted = () => {
            scope?.assertCurrent()
            const selected = selectedTarget(request)
            if (!selected || !initialTarget || selected.navigationGeneration !== initialTarget.navigationGeneration) return false
            const session = dependencies.getActiveConversationSession()
            const conversation = dependencies.getSelectedConversation()
            if (initialSession) return session === initialSession && conversation !== null &&
                session.matchesConversation(request.characterId, conversation) && session.canAdoptPersistedMetadata
            const authority = dependencies.captureSelectedConversationAuthority?.()
            return !!initialAuthority && !!authority &&
                authority.sessionToken === initialAuthority.sessionToken &&
                authority.characterId === request.characterId && authority.conversationId === request.conversationId &&
                authority.sessionVersion === authority.persistedSessionVersion
        }
        return commitThroughStore(request, signal, admitted, true, scope && initialAuthority?.overlay, scope && {
            ...scope,
            assertCurrent() {
                if (!admitted()) throw new Error('Conversation changed during request patch')
            },
        })
    }

    async function commitToSelectedConversation(
        request: ConversationPatchRequest,
        signal: AbortSignal | undefined,
        selected: SelectedConversationTarget,
    ): Promise<ConversationPatchResult> {
        let lease: CompleteConversationLease
        try {
            lease = await dependencies.acquireCompleteConversation(PATCH_REASON, selected)
        } catch (error) {
            if (selectedTarget(request)) throw error
            return commitToOtherConversation(request, signal)
        }
        try {
            await dependencies.flushPendingData(PATCH_REASON)
            throwIfAborted(signal)
            if (isGenerating(request)) return patchConversation(request, signal)
            const session = lease.session
            const conversation = dependencies.getSelectedConversation()
            if (!selectedTarget(request) || !conversation || !session.matchesConversation(request.characterId, conversation)) {
                return commitToOtherConversation(request, signal)
            }
            const revision = dependencies.getPersistentRevision()
            const messages = session.materializeCompatibilityArray()
            const planned = planLiveConversationPatch(request, messages, conversation.scriptstate as Record<string, unknown> | undefined)
            if (planned.kind === 'conflict') return { status: 'conflict', conflict: planned.conflict, revision }
            if (!planned.runs.length && !planned.scriptstate) return { status: 'applied', revision }
            const expectedMetadata = captureConversationMetadata(conversation)
            const scriptstate = draftVariables(variableMap(expectedMetadata.scriptstate) ? expectedMetadata.scriptstate : {})
            if (planned.scriptstate) writeVariables(scriptstate, planned.scriptstate)
            session.applyOperation({
                expectedVersion: session.version,
                expectedMetadata,
                metadata: planned.scriptstate ? { ...expectedMetadata, scriptstate } : expectedMetadata,
                ranges: planned.runs.map((run) => ({
                    position: session.positionAt(run.start),
                    deleteCount: run.messages.length,
                    messages: run.messages,
                })),
            })
            await dependencies.flushPendingData(PATCH_REASON)
            return { status: 'applied', revision: dependencies.getPersistentRevision() }
        } finally {
            lease.release()
        }
    }

    async function patchConversation(request: ConversationPatchRequest, signal?: AbortSignal, scope?: NativeGenerationPatchScope | null): Promise<ConversationPatchResult> {
        // A rejected native callback must never fall through to an ordinary write.
        if (scope === null) return busy()
        if (scope) {
            if (scope.characterId !== request.characterId || scope.conversationId !== request.conversationId ||
                patchSetsMessageData(request) || !selectedTarget(request)) return busy()
            scope.assertCurrent()
            return commitDuringRequest(request, signal, scope)
        }
        const output = getGenerationOutputPhase(request)
        if (output?.phase === 'processing') {
            const write = output.holdWrite()
            try {
                return await dependencies.commitStreamingPatch(request, signal, write) ?? busy()
            } finally {
                write.release()
            }
        }
        if (output?.phase === 'streaming') {
            const result = await dependencies.commitStreamingPatch(request, signal)
            // The generation ended before the queued write could acquire the owner.
            if (result) return result
            return patchConversation(request, signal)
        }
        if (isGenerating(request)) {
            if (patchSetsMessageData(request) || !dependencies.isGenerationRequestPhaseOpen(request)) return busy()
            const release = dependencies.trackConversationPatch(request)
            try {
                return await commitDuringRequest(request, signal)
            } finally {
                release()
            }
        }
        const selected = selectedTarget(request)
        const authority = selected && dependencies.captureSelectedConversationAuthority?.()
        if (selected && authority?.characterId === request.characterId && authority.conversationId === request.conversationId) {
            // The store flushes projected edits before planning and re-plans on revision conflicts.
            const result = await commitThroughStore(request, signal, (revision) => {
                const current = dependencies.captureSelectedConversationAuthority?.()
                return !isGenerating(request) && !getGenerationOutputPhase(request) &&
                    selectedTarget(request)?.navigationGeneration === selected.navigationGeneration &&
                    current?.sessionToken === authority.sessionToken && current.storeRevision === revision &&
                    current.sessionVersion === current.persistedSessionVersion
            }, false, authority.overlay)
            if (result.status === 'busy' && (!selectedTarget(request) || isGenerating(request) ||
                getGenerationOutputPhase(request))) return patchConversation(request, signal)
            return result
        }
        return selected
            ? commitToSelectedConversation(request, signal, selected)
            : commitToOtherConversation(request, signal)
    }
    return { patchConversation }
}
