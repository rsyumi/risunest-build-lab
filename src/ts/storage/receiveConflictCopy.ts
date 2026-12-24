import { ConversationJournalConflictError } from './conversationJournalRebase'
import { isLargeCommit, STAGED_REQUEST_BYTES } from './nativeCommitTransport'
import { jsonByteLength, prepareNativePersistenceValue } from './nativePersistenceValue'
import { hasNativePersistentRevisionLease, nativePersistentRevisionLease } from './nativePersistentExport'
import {
    CONVERSATION_RANGE_MAX_LIMIT, type NativeConflictCopyRequest, type NativeConflictCopyResult,
    type NativeReceiveEvidence, type PersistentDataStore, type PersistentRevisionLease,
} from './persistentDataStore'
import type { CapturedReceiveConversationEdits } from './saveCoordinator'
import { canonicalJson } from './saveCoordinatorHelpers'

export function canCopyReceiveEdits(
    store: PersistentDataStore, baseline: PersistentRevisionLease, edits: CapturedReceiveConversationEdits,
): boolean {
    if (!store.readConflictCopySource || !store.hydrateConflictCopy || !store.copyConflictedConversation ||
        !store.verifyConflictCopyTarget || !hasNativePersistentRevisionLease(baseline) ||
        !edits.canDiscard || edits.baselineRevision !== baseline.revision ||
        edits.character.chaId !== edits.characterId || edits.conversation.id !== edits.conversationId ||
        edits.character.trashTime !== undefined ||
        (!edits.ranges.length && !edits.conversationFields.length) ||
        !Number.isSafeInteger(edits.originalMessageCount) || edits.originalMessageCount < 0 ||
        isLargeCommit([edits.characterFields, edits.conversationFields, edits.ranges], STAGED_REQUEST_BYTES)) return false

    // The capture ties recency to this session. No other character edits belong to the copy.
    if (edits.characterFields.length > 1 || edits.characterFields.some(change =>
        change.field !== 'lastInteraction' || change.type !== 'set' || change.value !== edits.character.lastInteraction ||
        typeof change.value !== 'number' || !Number.isFinite(change.value) || change.value < 0)) return false
    const reserved = new Set(['id', 'message', 'folderId'])
    for (const { field } of edits.conversationFields) {
        if (!field || reserved.has(field)) return false
        reserved.add(field)
    }

    // Each journal range addresses the history produced by the preceding ranges.
    let count = edits.originalMessageCount
    for (const { start, deleteCount, messages } of edits.ranges) {
        if (!Number.isSafeInteger(start) || start < 0 || !Number.isSafeInteger(deleteCount) || deleteCount < 0 ||
            start > count - deleteCount || (!deleteCount && !messages.length) ||
            deleteCount > CONVERSATION_RANGE_MAX_LIMIT || messages.length > CONVERSATION_RANGE_MAX_LIMIT ||
            messages.some(message => typeof message?.data !== 'string')) return false
        count = count - deleteCount + messages.length
        if (!Number.isSafeInteger(count)) return false
    }
    return count === edits.messageCount
}

function freezeCopy(value: unknown): void {
    if (!value || typeof value !== 'object') return
    for (const child of Object.values(value)) freezeCopy(child)
    Object.freeze(value)
}

export async function prepareReceiveCopy(
    store: PersistentDataStore, baseline: PersistentRevisionLease, original: NativeReceiveEvidence,
    current: NativeReceiveEvidence, edits: CapturedReceiveConversationEdits, assertCurrent: () => void,
): Promise<NativeConflictCopyRequest> {
    assertCurrent()
    const { characterId, conversationId, originalMessageCount } = edits
    const expectedRevision = current.identity.revision
    if (!canCopyReceiveEdits(store, baseline, edits) || !hasNativePersistentRevisionLease(baseline) ||
        original.identity.revision !== baseline.revision || current.bindingAuthority !== original.bindingAuthority ||
        !Number.isSafeInteger(expectedRevision + 1) || expectedRevision < baseline.revision ||
        canonicalJson(current.identity) !== canonicalJson({ ...original.identity, revision: expectedRevision })) {
        throw new ConversationJournalConflictError('receive-authority-changed')
    }
    const source = await store.readConflictCopySource!(baseline, characterId, conversationId)
    assertCurrent()
    if (source.lease !== baseline[nativePersistentRevisionLease] || source.characterId !== characterId ||
        source.conversationId !== conversationId || source.messageCount !== originalMessageCount ||
        canonicalJson(source.identity) !== canonicalJson(original.identity)) {
        throw new ConversationJournalConflictError('journal-owner-changed')
    }
    // Detach every value from the journal before retaining this exact request for lost-response retries.
    const request = prepareNativePersistenceValue<NativeConflictCopyRequest>({
        source, expectedRevision, header: { bindingAuthority: current.bindingAuthority, requestId: crypto.randomUUID() },
        targetCharacterId: crypto.randomUUID(), targetConversationId: crypto.randomUUID(),
        characterFields: edits.characterFields, conversationFields: edits.conversationFields, ranges: edits.ranges,
        // The journal has no occurrence witnesses. Native must reject edits that require them.
        introducedAssetBindings: [], introducedOwnerHead: null,
    }, 'commit')
    if (jsonByteLength(request) > STAGED_REQUEST_BYTES) throw new ConversationJournalConflictError('history-budget')
    freezeCopy(request)
    return request
}

export function receiveCopyRevision(request: NativeConflictCopyRequest, result: NativeConflictCopyResult): number | null {
    if (result.status !== 'committed' && result.status !== 'replayed') return null
    if (result.sourceCharacterId !== request.source.characterId || result.sourceConversationId !== request.source.conversationId ||
        result.targetCharacterId !== request.targetCharacterId || result.targetConversationId !== request.targetConversationId ||
        (result.status === 'replayed' && result.currentIdentityMatches !== true)) return null
    const revision = result.status === 'committed' ? result.revision : result.committedRevision
    return revision === request.expectedRevision + 1 ? revision : null
}
