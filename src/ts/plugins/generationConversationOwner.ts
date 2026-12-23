import type { GenerationOutputPhase } from '../process/generationOutputPhase'
import { valuesEqual } from '../process/conversationOperationContext'
import { safeStructuredClone } from '../safeStructuredClone'
import { cloneConversationMetadata, captureConversationMetadata, conversationMetadataEqual, type ActiveConversationOperationRange, type ActiveConversationSession } from '../storage/activeConversationSession'
import type { SelectedConversationTarget, WindowedConversationRowEdit } from '../storage/activeWorkingSet.svelte'
import type { Chat, Message } from '../storage/database.svelte'
import { RevisionConflictError } from '../storage/persistentDataStore'
import { withPersistentRevisionLease } from '../storage/persistentRecordIterator'
import type { ScopedPersistentDataStore } from '../storage/storeSelectors'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import { isMetadataOnlySelectedConversation } from '../storage/selectedConversationLifecycle'
import type { WindowedConversationOverlay } from '../storage/windowedConversationOverlay'

/** Freeze the shell and the sparse row projection together at admission, then load its base in bounded pages. */
export async function readGenerationConversation(target: SelectedConversationTarget, shell: Chat, store: Pick<ScopedPersistentDataStore, 'acquireRevision'>, runtime: PersistentDataRuntime): Promise<Chat> {
    const session = runtime.getActiveConversationSession()
    if (session?.matchesConversation(target.characterId, shell)) return safeStructuredClone(shell)
    const source = runtime.getActiveConversationViewportSource()
    if (!source?.captureProjectedReader) throw new Error('Generating conversation has no projected reader')
    const snapshot = source.snapshot()
    const lease = store.acquireRevision(snapshot.storeRevision)
    const projected = source.captureProjectedReader({
        readConversationWindow: async query => (await lease).readConversationWindow(query),
    })
    const messages: Message[] = []
    const chat = { ...cloneConversationMetadata(shell), message: messages } as Chat
    try {
        for (let start = 0; start < snapshot.totalMessages; start += 128) {
            const limit = Math.min(128, snapshot.totalMessages - start)
            const page = await projected.readConversationWindow({ characterId: target.characterId, conversationId: target.conversationId, startIndex: start, limit })
            if (!page || page.revision !== snapshot.storeRevision || page.value.messages.length !== limit)
                throw new Error('Incomplete generating conversation projection')
            messages.push(...page.value.messages)
        }
        return chat
    } finally {
        await (await lease).release()
    }
}

export function applyGenerationConversationRanges(
    target: SelectedConversationTarget, shell: Chat, phase: GenerationOutputPhase,
    ranges: readonly WindowedConversationRowEdit[], metadata: Record<string, unknown>, runtime: PersistentDataRuntime,
): boolean {
    const expectedMetadata = captureConversationMetadata(shell)
    if (!ranges.length && conversationMetadataEqual(expectedMetadata, metadata)) return true
    const session = runtime.getActiveConversationSession()
    if (session?.matchesConversation(target.characterId, shell)) {
        const previousVersion = session.version
        const replyIndex = phase.messageIndex
        // The setter and patch planners emit non-overlapping ranges in application order.
        // Session positions address the original array, so undo the preceding count deltas.
        const baseRanges: ActiveConversationOperationRange[] = []
        let offset = 0, previousEnd = 0
        for (const range of ranges) {
            const start = range.start - offset
            if (start < previousEnd || !valuesEqual(range.before, shell.message.slice(start, start + range.before.length))) return false
            baseRanges.push({ position: session.positionAt(start), deleteCount: range.before.length, messages: range.messages })
            previousEnd = start + range.before.length
            offset += range.messages.length - range.before.length
        }
        if (baseRanges.length > 1 && baseRanges.some(range => range.deleteCount !== range.messages.length)) {
            const first = baseRanges[0].position.absoluteIndex
            let cursor = first
            const replacement: Message[] = []
            for (const range of baseRanges) {
                const start = range.position.absoluteIndex
                for (; cursor < start; cursor++) replacement.push(shell.message[cursor])
                for (const message of range.messages) replacement.push(message)
                cursor = start + range.deleteCount
            }
            baseRanges.splice(0, baseRanges.length, { position: session.positionAt(first), deleteCount: cursor - first, messages: replacement })
        }
        session.applyOperation({ expectedVersion: previousVersion, expectedMetadata, metadata, ranges: baseRanges })
        phase.acceptCommit({ follows: (owner, version, chat) => owner === session && chat === shell &&
            version !== null && version <= previousVersion && replyIndex >= 0 && session.isActive,
            mapSessionIndex(index) {
                if (index !== replyIndex) return null
                for (const range of ranges) {
                    if (index < range.start) continue
                    if (index >= range.start + range.before.length) {
                        index += range.messages.length - range.before.length
                        continue
                    }
                    const offset = index - range.start
                    if (range.messages.length === range.before.length &&
                        range.before[offset].chatId === range.messages[offset].chatId) continue
                    const id = range.before[offset].chatId
                    const next = id && range.messages.findIndex(message => message.chatId === id)
                    if (typeof next !== 'number' || next < 0 || range.messages.findLastIndex(message => message.chatId === id) !== next) return null
                    index = range.start + next
                }
                return index
            },
        })
        return true
    }
    return applyWindowedRanges(target, expectedMetadata, ranges, runtime, metadata)
}

function applyWindowedRanges(
    target: SelectedConversationTarget, expectedMetadata: Record<string, unknown>,
    ranges: readonly WindowedConversationRowEdit[], runtime: PersistentDataRuntime, metadata?: Record<string, unknown>,
): boolean {
    const authority = runtime.captureSelectedConversationAuthority()
    if (!authority) return false
    const chat = { ...expectedMetadata, message: [] } as Chat
    const controller = runtime.captureWindowedConversationMutationController(target, chat, authority.totalMessages)
    if (!controller) return false
    try {
        if (metadata) {
            const record = chat as unknown as Record<string, unknown>
            for (const key of Object.keys(expectedMetadata)) if (!Object.hasOwn(metadata, key)) delete record[key]
            Object.assign(record, metadata)
        }
        return controller.applyAbsoluteRanges?.(ranges) ?? false
    } finally {
        controller.release()
    }
}

export function rollbackAppendedMessage(characterId: string, chat: Chat, session: ActiveConversationSession | null, messageId: string): void {
    if (isMetadataOnlySelectedConversation(chat) || (session && !session.matchesConversation(characterId, chat))) return
    const matches = (message: Message) => message.chatId === messageId
    const index = chat.message.findIndex(matches)
    if (index < 0 || index !== chat.message.findLastIndex(matches)) return
    if (session) session.delete(session.locate(index))
    else chat.message.splice(index, 1)
}

/** The caller checks storage authority and navigation each time it returns the live chat. */
export async function rollbackGenerationMessage(
    target: SelectedConversationTarget, messageId: string, runtime: PersistentDataRuntime, currentChat: () => Chat | undefined,
    pending?: { overlay: WindowedConversationOverlay; version: number; sessionVersion: number; index: number },
): Promise<void> {
    while (true) {
        const chat = currentChat()
        if (!chat) return
        const session = runtime.getActiveConversationSession()
        if (session) return rollbackAppendedMessage(target.characterId, chat, session, messageId)

        const authority = runtime.captureSelectedConversationAuthority()
        const overlay = authority?.overlay
        if (!authority || !overlay || authority.characterId !== target.characterId || authority.conversationId !== target.conversationId) return
        const { sessionVersion } = authority
        const { revision, version } = overlay
        // The first flush can fail before acquiring a reader. Cancel only our unchanged local append.
        if (pending && pending.overlay === overlay && pending.version === version &&
            pending.sessionVersion === sessionVersion && target.storeRevision === revision &&
            overlay.count === pending.index + 1) {
            const row = overlay.row(pending.index)
            if (row && 'message' in row && row.message.chatId === messageId &&
                applyWindowedRanges(target, captureConversationMetadata(chat),
                    [{ start: pending.index, before: [row.message], messages: [] }], runtime)) return
        }
        const changed = () => {
            const live = runtime.captureSelectedConversationAuthority()
            return !live || live.overlay !== overlay || live.sessionVersion !== sessionVersion ||
                overlay.revision !== revision || overlay.version !== version
        }
        let found: { index: number; message: Message } | null
        try {
            found = await withPersistentRevisionLease(await runtime.store.acquireRevision(revision),
                reader => overlay.locateById(reader, messageId))
        } catch (error) {
            if (!currentChat()) return
            if (changed()) continue
            if (!(error instanceof RevisionConflictError) || error.actualRevision <= revision) throw error
            await runtime.adoptObservedRevision(error.actualRevision)
            if (!currentChat()) return
            if (runtime.captureSelectedConversationAuthority()?.overlay === overlay && overlay.revision <= revision) throw error
            continue
        }

        // A save or a promotion can replace the projection while the pinned lookup is in flight.
        const live = currentChat()
        if (!live) return
        if (changed()) continue
        const selected = runtime.captureSelectedConversationTarget()
        if (!found || !selected || selected.navigationGeneration !== target.navigationGeneration ||
            selected.characterId !== target.characterId || selected.conversationId !== target.conversationId) return
        applyWindowedRanges(selected, captureConversationMetadata(live),
            [{ start: found.index, before: [found.message], messages: [] }], runtime)
        return
    }
}
