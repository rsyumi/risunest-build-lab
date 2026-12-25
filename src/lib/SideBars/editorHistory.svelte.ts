import { untrack } from 'svelte'
import { fromStore } from 'svelte/store'
import { hasCbsHistoryChanges, type CbsHistoryAccess, type CbsHistoryDependencies } from '../../ts/cbsHistoryAccess'
import type { ConversationViewportSource, PersistentConversationWindowReader } from '../../ts/conversationViewportSource'
import { prepareCbsHistory } from '../../ts/prepareCbsHistory'
import { doingChat } from '../../ts/process/generationState'
import { getPersistentDataRuntime } from '../../ts/storage/persistentDataRuntime.svelte'
import { RevisionConflictError, type PersistentRevisionLease } from '../../ts/storage/persistentDataStore'
import { withPersistentRevisionLease } from '../../ts/storage/persistentRecordIterator'
import type { WindowedEditorHistory } from './characterEditor'

/** The state of the conversation that a read started from. */
interface HistoryBasis {
    source: ConversationViewportSource
    version: number
    historyVersion: number | undefined
    /** Known once the read has finished. */
    dependencies?: CbsHistoryDependencies
}

function isCurrent(basis: HistoryBasis, source: ConversationViewportSource | null): boolean {
    if (source !== basis.source) return false
    const snapshot = source.snapshot()
    if (snapshot.historyVersion === basis.historyVersion) return snapshot.version === basis.version
    return !!basis.dependencies && !hasCbsHistoryChanges(snapshot, basis.historyVersion, basis.dependencies)
}

function startEditorHistoryRead(request: WindowedEditorHistory, signal: AbortSignal) {
    const { characterId, conversationId, plan } = request
    const runtime = getPersistentDataRuntime()
    const authority = runtime.captureSelectedConversationAuthority()
    const source = runtime.getActiveConversationViewportSource()
    if (!source || authority?.characterId !== characterId || authority.conversationId !== conversationId) return null
    const { storeRevision, totalMessages } = authority
    const { version, historyVersion } = source.snapshot()
    let lease: PersistentRevisionLease
    const stored: PersistentConversationWindowReader = {
        readConversationWindow: (query) => lease.readConversationWindow(query),
    }
    // Unsaved rows are captured here, together with the count they belong to.
    const windows = source.captureProjectedReader?.(stored) ?? stored
    const read = async () => {
        lease = await runtime.store.acquireRevision(storeRevision)
        return withPersistentRevisionLease(lease, () => prepareCbsHistory({
            characterId, conversationId, totalMessages, chatID: -1, plan, signal,
            pageSize: plan.requiresFullHistory ? 128 : undefined,
            reader: {
                revision: storeRevision,
                readConversationWindow: async (query) => {
                    const result = await windows.readConversationWindow(query)
                    return result && { ...result, value: { ...result.value, totalMessages } }
                },
            },
        }))
    }
    const basis: HistoryBasis = { source, version, historyVersion }
    return {
        basis,
        access: read(),
        superseded: () => runtime.captureSelectedConversationAuthority()?.storeRevision !== storeRevision,
    }
}

/**
 * Reads the messages that the macros of an editor text need while the conversation is only partly in
 * memory, and reads them again when one of them changes. Call it while the component initializes.
 */
export function createEditorHistory(read: () => WindowedEditorHistory | null, active: () => boolean = () => true) {
    const generating = fromStore(doingChat)
    const request = $derived(read())
    const key = $derived(request && active() ? JSON.stringify([request.characterId, request.conversationId,
        request.plan.requiresFullHistory, request.plan.absoluteMessageIndices, request.plan.requirements]) : null)
    let prepared = $state.raw<{ key: string; access: CbsHistoryAccess } | null>(null)
    let failed = $state(false)
    let changes = $state(0)
    let basis: HistoryBasis | undefined

    $effect(() => {
        if (key === null) {
            prepared = null
            return
        }
        const runtime = getPersistentDataRuntime()
        const refresh = () => untrack(() => {
            // A response rewrites its row many times a second. It is read once it is finished.
            if (generating.current) return
            if (!basis || !isCurrent(basis, runtime.getActiveConversationViewportSource())) changes++
        })
        let stop = runtime.getActiveConversationViewportSource()?.subscribe(refresh)
        const unsubscribe = runtime.subscribeActiveConversationViewportSource(() => {
            stop?.()
            stop = runtime.getActiveConversationViewportSource()?.subscribe(refresh)
            refresh()
        })
        return () => {
            unsubscribe()
            stop?.()
        }
    })

    $effect(() => {
        changes
        const requested = key
        failed = false
        if (requested === null || generating.current && untrack(() => prepared?.key === requested)) return
        const controller = new AbortController()
        const started = untrack(() => startEditorHistoryRead(request!, controller.signal))
        const current = basis = started?.basis
        started?.access.then((access) => {
            if (controller.signal.aborted) return
            current!.dependencies = access.dependencies
            prepared = { key: requested, access }
        }, (error) => {
            if (controller.signal.aborted) return
            // The next change of the conversation starts another read.
            basis = undefined
            if (!(error instanceof RevisionConflictError)) {
                failed = true
                console.error('Editor history read failed', error)
            } else if (started.superseded()) changes++
        })
        return () => controller.abort()
    })

    const access = $derived(key !== null && prepared?.key === key ? prepared.access : undefined)
    return {
        /** The text needs messages that are not in memory and have not been read yet. */
        get pending() { return request !== null && !access },
        /** The read failed. It starts again when the conversation changes or on `retry`. */
        get failed() { return failed },
        get access() { return access },
        retry() { changes++ },
    }
}
