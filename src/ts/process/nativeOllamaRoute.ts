import { language } from 'src/lang'
import { alertStore } from '../alert'
import { isDisplayRecoveryMarked } from '../displayRecovery.svelte'
import type { PersistentDataRuntime } from '../storage/persistentDataRuntime'
import type { PersistentRevisionLease } from '../storage/persistentDataStore'
import { PersistentMutationFencedError } from '../storage/saveCoordinator'
import { acquireCurrentRevisionWithRetry, releasePersistentRevisionLease } from '../storage/persistentRecordIterator'
import { hasNativePersistentRevisionLease, nativePersistentRevisionLease } from '../storage/nativePersistentExport'
import {
    nativeGenerationHostInit, nativeGenerationReserveOllama, nativeGenerationExecute,
    nativeGenerationStatus, nativeGenerationCancel, nativeGenerationCaptureWitness,
    nativeGenerationProof, nativeGenerationFailureMessage, retryNativeGenerationRead, observeNativeGenerationStatus,
    type NativeGenerationTicket, type NativeGenerationStatus, type NativeGenerationLease,
    type NativeGenerationWitness, type NativeSendIntent, type NativeGenerationReserveRequest,
} from '../storage/nativeGeneration'
import { captureNativeHost } from './nativeHostCapture'
import type { startNativeEmbeddingHost, startNativePluginHost } from './nativePluginHost'
import { noticeScriptTimeout } from './scriptTimeoutNotice'

let hostInitialization: Promise<void> | undefined
function initializeHost(): Promise<void> {
    return hostInitialization ??= nativeGenerationHostInit(navigator.userAgent).catch(error => {
        hostInitialization = undefined
        throw error
    })
}

const terminal = (status: NativeGenerationStatus) =>
    status.phase !== 'reserved' && status.phase !== 'running' && !status.pendingCommit
function leaseDto(lease: PersistentRevisionLease): NativeGenerationLease {
    if (!hasNativePersistentRevisionLease(lease)) throw new Error('Native generation requires a native revision lease')
    return { token: lease[nativePersistentRevisionLease], revision: lease.revision }
}
function failureMessage(status: NativeGenerationStatus): string {
    if (status.failure) {
        const message = nativeGenerationFailureMessage(status.failure)
        if (message !== null) return message
        if (status.failure.category === 'plugin') {
            if (status.failure.stage === 'replacer-before' && status.failure.field === 'result') {
                return language.risuNest.plugins.generationPromptResult
            }
            if (status.failure.stage === 'replacer-after' && status.failure.field === 'result') {
                return language.risuNest.plugins.generationTextResult
            }
            return language.risuNest.plugins.generationFailure
        }
        return `Native generation ${status.failure.category}${status.failure.field ? `: ${status.failure.field}` : ''}`
    }
    return `Native generation ${status.preparationError?.kind ?? status.phase}`
}

export interface NativeOllamaRouteOptions {
    runtime: PersistentDataRuntime
    target: { characterId: string; conversationId: string }
    effectivePresetId: string
    intent: NativeSendIntent
    historyWindow?: NativeGenerationReserveRequest['historyWindow']
    authorityEpoch: number
    signal?: AbortSignal
    /** Rechecked only before dispatch; navigation never revokes an executing owner. */
    isPreparationTargetCurrent(): boolean
    /** Reads resident rows only and never materializes history. */
    residentNullishIndices(): readonly number[]
    onProgress?(completed: number): void
    onPrepared?(ticket: NativeGenerationTicket, status: NativeGenerationStatus): {
        releaseNavigation(): void
        releaseMessageEdit(): void
    }
}

/**
 * Runs the selected native route once. A reservation refusal comes before any native effect and returns `refused`, so
 * the send can take the JS route; any other failure never enters JS generation. `stopped` marks a send its start
 * trigger stopped.
 */
export async function runNativeOllamaRoute(options: NativeOllamaRouteOptions): Promise<
    | { completed: true; message: string; messageId?: string; chatOutputSampled: boolean }
    | { completed: false; stopped?: boolean }
    | { refused: string }
> {
    const { runtime, target, signal } = options
    const store = runtime.store
    let refused: string | undefined
    let ticket: NativeGenerationTicket | undefined
    let status: NativeGenerationStatus | undefined
    let guarded = false
    let prepared: ReturnType<NonNullable<NativeOllamaRouteOptions['onPrepared']>> | undefined
    let original: PersistentRevisionLease | undefined
    let witness: NativeGenerationWitness | undefined
    let cancellation: Promise<NativeGenerationStatus> | undefined
    let serveBeforeRequest = false
    let serveAfterRequest = false
    let chatOutputSampled = false
    const reportedLuaNotices = new Set<'request' | 'output'>()
    let pluginHost: ReturnType<typeof startNativePluginHost> | undefined
    let embeddingHost: ReturnType<typeof startNativeEmbeddingHost> | undefined
    const cancel = (reason: 'user' | 'authority') => {
        prepared?.releaseMessageEdit()
        if (!ticket) return undefined
        return cancellation ??= nativeGenerationCancel(ticket, reason)
    }
    const abort = () => { void cancel('user')?.catch(() => {}) }
    const stopEmbedding = () => {
        if (!embeddingHost) return
        embeddingHost.stop()
        embeddingHost = undefined
        window.removeEventListener('pagehide', loseEmbedding)
    }
    const loseEmbedding = () => {
        const host = embeddingHost
        stopEmbedding()
        void host?.release().catch(() => {})
    }
    signal?.addEventListener('abort', abort, { once: true })
    const assertAuthority = () => runtime.assertPersistentMutationAllowed(options.authorityEpoch)
    const receiveStatus = (current: NativeGenerationStatus) => {
        if (signal?.aborted || runtime.getStorageAuthorityEpoch() !== options.authorityEpoch) return current
        const notices = [['request', current.luaRequestNotice], ['output', current.luaOutputNotice]] as const
        for (const [phase, notice] of notices) {
            if (!notice || reportedLuaNotices.has(phase)) continue
            reportedLuaNotices.add(phase)
            try {
                if (notice.kind === 'timeout') noticeScriptTimeout(false)
                else alertStore.set({ type: 'error', msg: phase === 'request'
                    ? language.risuNest.luaRequestError : language.risuNest.luaOutputError })
            } catch (error) { console.error(error) }
        }
        return current
    }
    const readStatus = async () => {
        assertAuthority()
        if (signal?.aborted) abort()
        const previous = status
        return receiveStatus(await retryNativeGenerationRead(() => nativeGenerationStatus(ticket!, previous ? 25_000 : undefined,
            previous ? observeNativeGenerationStatus(previous) : undefined)))
    }
    const proof = async () => {
        if (!original || !witness) return retryNativeGenerationRead(() => nativeGenerationProof(ticket!))
        const current = await acquireCurrentRevisionWithRetry(
            revision => store.acquireRevision(revision),
            () => store.readRevision ? store.readRevision() : store.readRoot().then(value => value.revision),
        )
        try {
            return await retryNativeGenerationRead(() => nativeGenerationProof(ticket!, {
                witness: witness!, original: leaseDto(original!), current: leaseDto(current),
            }))
        } finally { await releasePersistentRevisionLease(current) }
    }
    const settle = (final: NativeGenerationStatus) => runtime.settleNativeGeneration(final)
    try {
        await runtime.withPausedPersistentWrites('native-ollama-send', async token => {
            assertAuthority()
            if (signal?.aborted) return
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            if (!store.readLibraryIdentity || !store.lwwBindingState) throw new Error('Native generation storage is unavailable')
            const libraryIdentity = await store.readLibraryIdentity()
            const binding = await store.lwwBindingState()
            await initializeHost()
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (signal?.aborted) return
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            const host = {
                ...captureNativeHost(),
                displayRecovery: isDisplayRecoveryMarked(target) || undefined,
                hanuraiContextLimitError: language.errors.toomuchtoken,
                ...(options.intent.kind === 'ordinary' && { localMiniLM: true as const }),
            }
            serveBeforeRequest = (host.plugins?.replacerBeforeRequest ?? 0) > 0
            serveAfterRequest = (host.plugins?.replacerAfterRequest ?? 0) > 0
            chatOutputSampled = (host.plugins?.chatOutput ?? 0) > 0
            const reservation = await nativeGenerationReserveOllama({
                ...target, expectedRevision: token.revision, libraryIdentity,
                bindingAuthority: binding.targetAuthority, effectivePresetId: options.effectivePresetId,
                intent: options.intent, host,
                ...(options.historyWindow && { historyWindow: options.historyWindow }),
            })
            if ('unsupported' in reservation) {
                refused = reservation.unsupported
                return
            }
            ticket = reservation.ticket
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            const effectKeys = [
                ['root', 'statics'], ['character', target.characterId, 'lastInteraction'],
                ['conversation', target.characterId, target.conversationId, 'lastMemory'],
                ['conversation', target.characterId, target.conversationId, 'supaMemoryData'],
            ].map(key => JSON.stringify(key))
            runtime.installNativeGenerationGuard(ticket, target, effectKeys)
            guarded = true
            original = await store.acquireRevision(token.revision)
            witness = await nativeGenerationCaptureWitness(ticket, leaseDto(original), options.residentNullishIndices().slice(0, 128))
            const startEmbedding = reservation.localEmbedding
                ? (await import('./nativePluginHost')).startNativeEmbeddingHost : undefined
            runtime.assertNativeGenerationPreparationCurrent(token)
            if (!options.isPreparationTargetCurrent()) throw new PersistentMutationFencedError()
            if (signal?.aborted) {
                status = await cancel('user')!
            } else {
                // A lost execute reply is recovered by status, never by executing again.
                const executing = nativeGenerationExecute(ticket)
                if (startEmbedding) {
                    const ownedTicket = ticket
                    const preparationHost = startEmbedding(ownedTicket, {
                        assertCurrent() {
                            assertAuthority()
                            if (!options.isPreparationTargetCurrent() || !runtime.getNativeGenerationGuards().some(entry =>
                                entry.state === 'holding' && !entry.cancelled
                                && entry.ticket.epoch === ownedTicket.epoch && entry.ticket.sequence === ownedTicket.sequence
                                && entry.characterId === target.characterId && entry.conversationId === target.conversationId)) {
                                throw new PersistentMutationFencedError()
                            }
                        },
                    }, signal)
                    embeddingHost = preparationHost
                    window.addEventListener('pagehide', loseEmbedding, { once: true })
                    void preparationHost.finished.catch(() => {
                        if (embeddingHost === preparationHost) loseEmbedding()
                    })
                }
                try { status = receiveStatus(await executing) }
                catch (error) {
                    status = await readStatus()
                    if (status.phase === 'reserved') throw error
                }
            }
            while (status.dispatch !== 'issued' && !terminal(status)) status = await readStatus()
            stopEmbedding()
            await runtime.adoptNativeGenerationCommitInQueue(token, await proof())
            options.onProgress?.(1)
        })
        if (refused !== undefined) return { refused }
        if (!ticket) return { completed: false }
        if (!status) status = await readStatus()
        runtime.followNativeGenerationStream(status)
        if ((serveBeforeRequest || (serveAfterRequest && !status.streaming)) && !terminal(status) && !signal?.aborted) {
            const { startNativePluginHost } = await import('./nativePluginHost')
            pluginHost = startNativePluginHost(ticket, signal)
            // A transport error must end the owner's wait as well.
            void pluginHost.finished.catch(() => cancel('authority')).catch(() => {})
        }
        prepared = options.onPrepared?.(ticket, status)
        while (!terminal(status)) {
            status = await readStatus()
            runtime.followNativeGenerationStream(status)
            if (status.phase !== 'running' || status.dispatch !== 'issued' || status.pendingCommit || status.cancelDecision !== null) {
                prepared?.releaseMessageEdit()
            }
        }
        prepared?.releaseMessageEdit()
        assertAuthority()
        const settlement = await settle(status)
        if (settlement !== 'released') throw new Error('Native generation requires recovery before editing can continue')
        options.onProgress?.(2)
        if (status.phase === 'failed' || status.phase === 'interrupted' || status.phase === 'stale') throw new Error(failureMessage(status))
        if (status.phase !== 'completed' || signal?.aborted) return { completed: false, stopped: status.stopped === true }
        if (status.output !== 'committed') throw new Error('Native generation completed without an attached output')
        const output = await store.readConversationWindow({ ...target, anchorMessageId: status.messageId, before: 0, after: 0, limit: 1 })
        const row = output?.value.messages.find(row => row.chatId === status!.messageId)
        return { completed: true, message: row?.data ?? '', messageId: row?.chatId, chatOutputSampled }
    } catch (error) {
        prepared?.releaseMessageEdit()
        if (ticket && (!status || !terminal(status))) {
            try { status = await cancel(signal?.aborted ? 'user' : 'authority')! } catch {}
        }
        if (guarded && runtime.getNativeGenerationGuards().some(entry => entry.ticket.epoch === ticket!.epoch && entry.ticket.sequence === ticket!.sequence)) {
            try {
                if (status && terminal(status)) await settle(status)
                else await runtime.settleNativeGeneration({ ...target, ticket: ticket!, phase: 'failed', pendingCommit: false, streaming: false,
                    output: 'unavailable', committedRevision: status?.committedRevision })
            } catch {
                await runtime.settleNativeGeneration({ ...target, ticket: ticket!, phase: 'failed', pendingCommit: false, streaming: false,
                    output: 'unavailable', committedRevision: status?.committedRevision })
            }
        }
        if (error && typeof error === 'object' && 'code' in error && error.code === 'validation'
            && 'message' in error && error.message === 'native-generation:invalid:continue-empty-conversation') {
            throw new RangeError('Cannot continue an empty conversation')
        }
        throw error
    } finally {
        stopEmbedding()
        pluginHost?.stop()
        prepared?.releaseMessageEdit()
        prepared?.releaseNavigation()
        signal?.removeEventListener('abort', abort)
        if (original) await releasePersistentRevisionLease(original)
    }
}
