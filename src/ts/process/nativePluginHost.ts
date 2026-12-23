import { get } from 'svelte/store'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { loadedStore } from '../stores.svelte'
import {
    isUnknownNativeGenerationTicket, nativeGenerationCancel, nativeGenerationHostExchange, nativeGenerationProof,
    retryNativeGenerationRead, type NativeGenerationTicket,
} from '../storage/nativeGeneration'
import { documentConsumer, waitWhileLive, type HostSend } from './nativePluginHostWire'
import type { NativeInferencePreparation, NativePluginHostOptions } from './nativePluginHostCalls'
import { type NativePluginHost, startPump } from './nativePluginHostPump'
import { lostExchangeMessage } from './nativeRefusalMessage'

export { runBodyIntercepters } from './nativePluginHostCalls'
export { captureNativePreviewHooks, serveNativePreview } from './nativePluginHostPreview'
export { endNativeInputHost, startNativeAuxHost, startNativeEmbeddingHost, startNativeInputHost, startNativeInteractionHost } from './nativePluginHostAux'

interface NativeInferenceHost extends NativePluginHost {
    release(): Promise<void>
}

/** Supersedes the previous document before waiting for plugin startup to serve its pending call. */
export async function handoffNativePluginHost(ticket: NativeGenerationTicket, signal: AbortSignal,
    onProviderStart?: NativePluginHostOptions['onProviderStart']): Promise<void> {
    let closing = false
    const close = () => { closing = true }
    let lost: Error | undefined
    window.addEventListener('pagehide', close, { once: true })
    try {
        if (signal.aborted) return
        const request = { ticket, consumer: documentConsumer(), serve: false, waitMs: 0 }
        const reply = await waitWhileLive(retryNativeGenerationRead(() => nativeGenerationHostExchange(request), signal), signal)
        if (reply.state !== 'idle') return
        // Only a retained host slot waits for boot and the existing plugin readiness check.
        while (!signal.aborted && (!get(loadedStore) || !capturePluginParticipation().settled)) {
            await waitWhileLive(new Promise(resolve => setTimeout(resolve, 50)), signal)
        }
        if (signal.aborted) return
        // A restored document knows the registered wrappers, but not the original ticket's fallback list.
        const providerPins = new Map(pluginV2.providers)
        // The new document may have loaded before the first reply was committed. Only the initiating Send owns speech.
        let firstChoiceGuard: (() => boolean) | undefined
        try {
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
        }
        catch (error) {
            if (signal.aborted) return
            const { phase, cancelDecision } = await nativeGenerationCancel(ticket, 'authority')
            // The reply was complete, or Stop or an edit had ended it before.
            if (closing || phase === 'completed' || (cancelDecision && cancelDecision !== 'authority')) return
            lost = new Error(lostExchangeMessage(error))
        }
    } catch (error) {
        if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) throw error
    } finally {
        window.removeEventListener('pagehide', close)
    }
    // The cancelled reply can settle first, which aborts the signal.
    if (lost) throw lost
}

/** Starts the main-frame exchange for one live generation ticket. */
export function startNativePluginHost(ticket: NativeGenerationTicket, signal?: AbortSignal, options?: NativePluginHostOptions): NativePluginHost {
    return startHost(ticket, signal, undefined, { ...options, ticket })
}

/**
 * Serves only negotiated local inference while the initiating Send owns preparation. `signal` stops the host
 * during or before a call native does not mark `finishOnStop`.
 */
export function startNativeInferenceHost(
    ticket: NativeGenerationTicket,
    preparation: NativeInferencePreparation,
    signal?: AbortSignal,
): NativeInferenceHost {
    return {
        ...startHost(ticket, undefined, preparation, { callStop: signal }),
        async release() {
            await retryNativeGenerationRead(() => nativeGenerationHostExchange({
                ticket, consumer: documentConsumer(), serve: false, waitMs: 0, preparation: true, releasePreparation: true,
            }))
        },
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
