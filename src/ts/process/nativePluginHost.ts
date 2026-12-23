import { get } from 'svelte/store'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { loadedStore } from '../stores.svelte'
import {
    isUnknownNativeGenerationTicket, nativeGenerationHostExchange, nativeGenerationProof, retryNativeGenerationRead,
    type NativeGenerationTicket,
} from '../storage/nativeGeneration'
import { documentConsumer, waitWhileLive, type HostSend } from './nativePluginHostWire'
import type { NativeInferencePreparation, NativePluginHostOptions } from './nativePluginHostCalls'
import { type NativePluginHost, startPump } from './nativePluginHostPump'
import { lostExchangeMessage } from './nativeRefusalMessage'

export { runBodyIntercepters } from './nativePluginHostCalls'
export { captureNativePreviewHooks, serveNativePreview } from './nativePluginHostPreview'
export { endNativeInputHost, startNativeAuxHost, startNativeEmbeddingHost, startNativeInputHost, startNativeInteractionHost } from './nativePluginHostAux'

interface NativeReleasableHost extends NativePluginHost {
    release(): Promise<void>
}

// The core cannot tell a page that lost its exchange from one that is busy. Give what stopped the exchange time to pass.
const RELEASE_RETRY_MS = 1_000
// The core gives up a running page that leaves a waiting step alone for more than a minute.
const CLAIM_INTERVAL_MS = 10_000

/** Ends the core's wait for this page. Whether the reply had already ended or was stopped. */
async function releaseHost(request: { ticket: NativeGenerationTicket; waitMs?: number; preparation?: true
    releasePreparation?: true; releasePlugins?: true }): Promise<boolean> {
    const release = () => retryNativeGenerationRead(() =>
        nativeGenerationHostExchange({ consumer: documentConsumer(), serve: false, ...request })).then(reply => reply.state === 'closed')
    try {
        return await release().catch(async error => {
            if (isUnknownNativeGenerationTicket(error)) throw error
            await new Promise(resolve => setTimeout(resolve, RELEASE_RETRY_MS))
            return release()
        })
    } catch (error) {
        if (isUnknownNativeGenerationTicket(error)) return true
        throw error
    }
}

/** Supersedes the previous document before waiting for plugin startup to serve its pending call. */
export async function handoffNativePluginHost(ticket: NativeGenerationTicket, signal: AbortSignal,
    onProviderStart?: NativePluginHostOptions['onProviderStart']): Promise<void> {
    let closing = false
    const close = () => { closing = true }
    window.addEventListener('pagehide', close, { once: true })
    try {
        if (signal.aborted) return
        const request = { ticket, consumer: documentConsumer(), serve: false, waitMs: 0 }
        const claim = () => waitWhileLive(retryNativeGenerationRead(() => nativeGenerationHostExchange(request), signal), signal)
        if ((await claim()).state !== 'idle') return
        let claimed = Date.now()
        // Only a retained host slot waits for boot and the existing plugin readiness check.
        while (!signal.aborted && (!get(loadedStore) || !capturePluginParticipation().settled)) {
            await waitWhileLive(new Promise(resolve => setTimeout(resolve, 50)), signal)
            if (Date.now() - claimed < CLAIM_INTERVAL_MS) continue
            if ((await claim()).state === 'closed') return
            claimed = Date.now()
        }
        if (signal.aborted) return
        // A restored document knows the registered wrappers, but not the original ticket's fallback list.
        const providerPins = new Map(pluginV2.providers)
        // The new document may have loaded before the first reply was committed. Only the initiating Send owns speech.
        let firstChoiceGuard: (() => boolean) | undefined
        const { getPersistentDataRuntime } = await import('../storage/persistentDataRuntime.svelte')
        const runtime = getPersistentDataRuntime()
        const epoch = runtime.getStorageAuthorityEpoch()
        const navigation = runtime.getNavigationGeneration()
        const heldTarget = () => runtime.getNativeGenerationGuards().find(entry =>
            entry.ticket.epoch === ticket.epoch && entry.ticket.sequence === ticket.sequence
            && entry.state === 'holding' && !entry.cancelled)
        const target = heldTarget()
        await startNativePluginHost(ticket, signal, {
            providerPins, onProviderStart,
            avatarTarget: target && {
                characterId: target.characterId,
                assertCurrent(preparing) {
                    runtime.assertPersistentMutationAllowed(epoch)
                    if (preparing || !heldTarget()) throw new Error('Lost native avatar owner')
                },
            },
            outputTarget: target && {
                characterId: target.characterId, conversationId: target.conversationId,
                isCurrent: () => runtime.getStorageAuthorityEpoch() === epoch && runtime.getNavigationGeneration() === navigation
                    && !!heldTarget(),
            },
            async beforeNextChoice(text, live, listenerCommitted) {
                if (firstChoiceGuard && !listenerCommitted) return firstChoiceGuard
                const ownsOutput = () => !!heldTarget()
                const checkpoint = await retryNativeGenerationRead(() => nativeGenerationProof(ticket), live)
                live.throwIfAborted()
                if (!ownsOutput()) return ownsOutput
                if (checkpoint.at !== 'issued' || (text !== undefined && checkpoint.outputMessageId === null)) {
                    throw new Error('Missing native generation checkpoint')
                }
                await runtime.adoptNativeGenerationCommit(checkpoint)
                if (text !== undefined) firstChoiceGuard = ownsOutput
                return ownsOutput
            },
        }).finished
    } catch (error) {
        // The next document serves a reply whose page is closing.
        if (signal.aborted || closing || isUnknownNativeGenerationTicket(error)) return
        // The core stops waiting for this page and keeps the reply. It answers `closed` for one that has ended or was stopped.
        const ended = await releaseHost({ ticket, releasePlugins: true }).catch(() => false)
        if (!ended) throw new Error(lostExchangeMessage(error))
    } finally {
        window.removeEventListener('pagehide', close)
    }
}

/** Starts the main-frame exchange for one live generation ticket. `release` keeps the reply when this page can no longer serve it. */
export function startNativePluginHost(ticket: NativeGenerationTicket, signal?: AbortSignal, options?: NativePluginHostOptions): NativeReleasableHost {
    return Object.assign(startHost(ticket, signal, undefined, { ...options, ticket }), {
        async release() { await releaseHost({ ticket, releasePlugins: true }) },
    })
}

/**
 * Serves only negotiated local inference while the initiating Send owns preparation. `signal` stops the host
 * during or before a call native does not mark `finishOnStop`.
 */
export function startNativeInferenceHost(
    ticket: NativeGenerationTicket,
    preparation: NativeInferencePreparation,
    signal?: AbortSignal,
): NativeReleasableHost {
    return {
        ...startHost(ticket, undefined, preparation, { callStop: signal }),
        async release() { await releaseHost({ ticket, waitMs: 0, preparation: true, releasePreparation: true }) },
    }
}

/**
 * An emotion or image view has its own port after the send's hosts have closed. It serves the plugins of the view's
 * request with `preparingProviders`, and a MiniLM search without.
 */
export function startNativeEmotionHost(ticket: NativeGenerationTicket, assertCurrent: () => void,
    preparingProviders?: NativePluginHostOptions['preparingProviders']): NativePluginHost {
    const send: HostSend = request => nativeGenerationHostExchange({ ticket, ...request, emotion: true })
    return startPump(JSON.stringify([ticket.epoch, ticket.sequence, 'emotion']), send, undefined,
        preparingProviders ? undefined : { localEmbedding: true, localSummary: undefined, assertCurrent },
        preparingProviders && { preparingProviders, async beforePlugin() { assertCurrent() } })
}

function startHost(
    ticket: NativeGenerationTicket,
    signal: AbortSignal | undefined,
    preparation?: NativeInferencePreparation,
    options?: NativePluginHostOptions,
): NativePluginHost {
    const send: HostSend = request => nativeGenerationHostExchange({ ticket, ...request, ...(preparation && { preparation: true as const }) })
    return startPump(JSON.stringify([ticket.epoch, ticket.sequence, !!preparation]), send, signal, preparation, options)
}
