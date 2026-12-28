import { joinAbortSignals } from '../abortSignals'
import { newInlayMetadata } from './files/inlays'
import { openGenerationRequestPhase, openNativeGenerationRequestPhase } from './generationRequestPhase'
import {
    isUnknownNativeGenerationTicket, NATIVE_GENERATION_STATUS_WAIT_CAP_MS, retryNativeGenerationRead,
    type NativeGenerationDecimal, type NativeHostCall,
} from '../storage/nativeGeneration'
import { releaseLocalChat } from './nativeLocalChat'
import { documentConsumer, failureAnswer, encodeAnswer, waitWhileLive, type Exchange, type HostSend } from './nativePluginHostWire'
import {
    type NativeInferencePreparation, runDialog, runImage, previewProviderAnswers, serveProvider, isMediaRead,
    type MCPCall, type ProviderCall, type ProviderUnit, runPluginCall, runInferenceCall, previewHook, previewPageCall, type NativePluginHostOptions,
} from './nativePluginHostCalls'

export interface NativePluginHost {
    stop(): void
    finished: Promise<void>
}

const pumps = new Map<string, NativePluginHost>()

async function pumpHost(send: HostSend, controller: AbortController, preparation?: NativeInferencePreparation,
    options: NativePluginHostOptions = {}): Promise<void> {
    const { signal } = controller
    const stopHost = () => controller.abort()
    let holding: NativeGenerationDecimal | undefined
    let watching = false
    let watchFailure: { error: unknown } | undefined
    const pendingDialogs = new Set<NativeGenerationDecimal>()
    // A plugin can save while a Lua question of a preview is open.
    const assertPreview = () => pendingDialogs.size ? options.preview?.assertTarget() : options.preview?.assertCurrent()
    const exchange: Exchange = (serve, answer, waitMs = NATIVE_GENERATION_STATUS_WAIT_CAP_MS, heldId = holding) => {
        const request = { consumer: documentConsumer(), serve, holding: heldId, answer, waitMs }
        return waitWhileLive(retryNativeGenerationRead(() => {
            if (serve) preparation?.assertCurrent()
            if (serve) assertPreview()
            else options.preview?.assertTarget()
            return send(request)
        }, signal), signal)
    }
    let dispatchMCP: ReturnType<typeof import('./mcp/mcp').createNativeMCPDispatch> | undefined
    const runMCP = async (call: MCPCall) => {
        if (!dispatchMCP) {
            const { createNativeMCPDispatch } = await import('./mcp/mcp')
            signal.throwIfAborted()
            dispatchMCP = createNativeMCPDispatch(signal, options.target)
        }
        try {
            const value = await dispatchMCP(call)
            signal.throwIfAborted()
            return JSON.stringify({ ok: true, value })
        } catch (error) {
            signal.throwIfAborted()
            return failureAnswer(String(error))
        }
    }
    let holdingProvider: NativeGenerationDecimal | undefined
    let activeEmbedding: AbortController | undefined
    let previewId: NativeGenerationDecimal | undefined
    const watchFailed = (error: unknown) => {
        if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) watchFailure = { error }
        controller.abort()
    }
    const loseDialogs = () => {
        // A detached Lua question may already have been dropped. Only its owner can tell.
        for (const id of pendingDialogs) {
            void exchange(false, { id, abandoned: true, index: 0, last: true, text: '' }, 0, id).then(receipt => {
                if (receipt.state === 'closed' || receipt.state === 'cancelled') stopHost()
            }).catch(watchFailed)
        }
        pendingDialogs.clear()
    }
    const answerDialog = async (id: NativeGenerationDecimal, answer: Promise<string>) => {
        const json = await waitWhileLive(answer, signal, options.preview?.assertTarget)
        options.preview?.afterHook()
        for (const part of encodeAnswer(id, 'dialog', json)) {
            if (!pendingDialogs.has(id)) return
            const receipt = await exchange(false, part, 0, id)
            if (receipt.state === 'closed' || receipt.state === 'cancelled') return stopHost()
            if (receipt.state === 'idle') return // Accepted or no longer awaited.
            if (part.last || receipt.state !== 'more') throw new Error('Invalid native Lua dialog acknowledgement')
        }
    }
    const openDialog = async (id: NativeGenerationDecimal, call: Extract<NativeHostCall, { kind: 'dialog' }>) => {
        // Lua may issue another call before awaiting this one. Retry only the acknowledgement.
        if (!pendingDialogs.size) window.addEventListener('pagehide', loseDialogs, { once: true })
        pendingDialogs.add(id)
        const answer = runDialog(call)
        const opened = await exchange(false, { id, opened: true, index: 0, last: true, text: '' }, 0, id)
        if (opened.state === 'closed' || opened.state === 'cancelled') return stopHost()
        if (opened.state !== 'idle') throw new Error('Invalid native Lua dialog acknowledgement')
        void answerDialog(id, answer).catch(watchFailed).finally(() => {
            pendingDialogs.delete(id)
            if (!pendingDialogs.size) window.removeEventListener('pagehide', loseDialogs)
        })
    }
    // A tool and its grants belong to the document that received it.
    const page = options.ticket && typeof window !== 'undefined' ? window : undefined
    let pageLost = !!options.pageLost
    let holdingTool = false
    let holdingPreparationPlugin = false
    const losePage = () => {
        pageLost = true
        options.outputTarget = undefined
        options.avatarTarget = undefined
        if (holdingTool) watchFailed(new Error('MCP page closed'))
        if (holdingPreparationPlugin) watchFailed(new Error('Native preparation page closed'))
    }
    // Keep watching for Stop while a preview runs editoutput, even if the provider has no new delta.
    const answerPreview = async (providerId: NativeGenerationDecimal, id: NativeGenerationDecimal,
        call: Extract<NativeHostCall, { kind: 'script' | 'dialog' | 'luaAvatar' }>) => {
        if (call.kind === 'dialog' && 'deferred' in call && call.deferred) return openDialog(id, call)
        const json = await runPluginCall(call, signal, options, id)
        signal.throwIfAborted()
        for (const part of encodeAnswer(id, call.kind, json)) {
            const receipt = await exchange(false, part, 0, providerId)
            if (receipt.state === 'closed' || receipt.state === 'cancelled') return stopHost()
            if (receipt.state !== (part.last ? 'idle' : 'more')) throw new Error('Invalid stream preview acknowledgement')
        }
    }
    const watchCancellation = async () => {
        if (watching) return
        watching = true
        try {
            // A held callback may never return. The observer also serves editoutput during a provider stream.
            while ((holding || holdingProvider) && !signal.aborted) {
                const observed = previewId ?? holding ?? holdingProvider
                const reply = await exchange(false, undefined, undefined, observed)
                if (reply.state === 'detached') {
                    if (reply.id !== observed || observed !== holding) continue
                    activeEmbedding?.abort()
                    return
                }
                if (reply.state === 'call' && (reply.call.kind === 'dialog' || reply.call.kind === 'luaAvatar'
                    || (reply.call.kind === 'script' && reply.call.mode === 'editoutput'))) {
                    if (!holdingProvider || observed !== holdingProvider) continue
                    previewId = reply.id
                    const stops = reply.call.kind === 'luaAvatar' ? options.callStop : undefined
                    if (stops?.aborted) return stopHost()
                    stops?.addEventListener('abort', stopHost, { once: true })
                    void answerPreview(holdingProvider, reply.id, reply.call).catch(watchFailed).finally(() => {
                        stops?.removeEventListener('abort', stopHost)
                        if (previewId === reply.id) previewId = undefined
                    })
                    continue
                }
                if (reply.state === 'closed' || reply.state === 'cancelled') {
                    controller.abort()
                    return
                }
                if (reply.state !== 'idle') throw new Error('Invalid native plugin host observation')
            }
        } catch (error) {
            watchFailed(error)
        } finally {
            watching = false
        }
    }

    if (pageLost) losePage()
    else page?.addEventListener('pagehide', losePage, { once: true })
    try {
        let reply = await exchange(true)
        while (!signal.aborted) {
            if (reply.state === 'closed' || reply.state === 'cancelled') return
            if (reply.state !== 'call') {
                reply = await exchange(true)
                continue
            }
            holdingProvider = undefined
            previewId = undefined
            if (!preparation && reply.call.kind === 'dialog' && 'deferred' in reply.call && reply.call.deferred) {
                assertPreview()
                await openDialog(reply.id, reply.call)
                if (signal.aborted) return
                reply = await exchange(true)
                continue
            }
            holding = reply.id
            holdingTool = reply.call.kind === 'mcp' || (!preparation && !options.preview && reply.call.kind === 'embed')
            if (holdingTool && pageLost) return losePage()
            if (pageLost && reply.call.kind === 'image') throw new Error('Lost native image owner')
            holdingPreparationPlugin = !!options.ticket && !!reply.call.preparing && (reply.call.kind === 'provider'
                || reply.call.kind === 'replacerBeforeRequest' || reply.call.kind === 'replacerAfterRequest'
                || reply.call.kind === 'bodyIntercepter' || reply.call.kind === 'toolRoundIntercepter')
            if (holdingPreparationPlugin && pageLost) throw new Error('Native preparation page closed')
            preparation?.assertCurrent()
            assertPreview()
            const media = isMediaRead(reply.call)
            const hook = options.preview && previewHook(options.preview, reply.call) ? options.preview : undefined
            const inferenceHost = (options.preview?.localMiniLM && reply.call.kind === 'embed')
                || (options.preview?.localSummary && reply.call.kind === 'localSummary') ? options.preview : preparation
            const served = hook ?? (previewPageCall(reply.call) ? options.preview : undefined)
            if (options.preview && !media && !served && !inferenceHost) throw new Error('Unexpected native preview call')
            if (!preparation && !options.preview && reply.call.kind === 'provider' && !reply.call.preparing && !reply.call.followUp
                && !options.bufferedProviders) {
                // An idle end acknowledgement can precede a slow preview. Observe until the next foreground call.
                holdingProvider = holding
            }
            void watchCancellation()
            const ownTool = reply.call.kind === 'mcp' && (options.moduleTools || options.risuAccess && reply.call.entry === 'internal:risuai')
            if (holdingTool && !ownTool && (!options.target || (reply.call.kind === 'embed' && reply.call.preparing))) {
                throw new Error('Unexpected native MCP call')
            }
            // Even the initial tool listing can read the preparation's committed variables.
            const preparing = reply.call.preparing || media || (reply.call.kind === 'script' && reply.call.mode === 'editprocess')
                || reply.call.kind === 'dialog'
            const outputImage = (reply.call.kind === 'image' || reply.call.kind === 'luaAvatar')
                && !reply.call.preparing && !!options.ticket
            const stopInference = (reply.call.kind === 'embed' || reply.call.kind === 'localSummary') && !reply.call.finishOnStop
            const stopListing = reply.call.kind === 'mcp' && reply.call.action !== 'call' && !reply.call.finishOnStop
                && !reply.call.preparing && !reply.call.followUp
            const stops = outputImage || stopInference || stopListing ? options.callStop : undefined
            if (outputImage) window.addEventListener('pagehide', stopHost, { once: true })
            if (stops?.aborted) stopHost()
            stops?.addEventListener('abort', stopHost, { once: true })
            let json: string | undefined
            let previewReply: { call: ProviderCall; units: ProviderUnit[] } | undefined
            let closeRequestPhase: (() => Promise<void>) | undefined
            try {
                if (options.requestPhase && !preparing) await waitWhileLive(options.requestPhase, signal)
                signal.throwIfAborted()
                if (options.beforePlugin) {
                    await waitWhileLive(options.beforePlugin(), signal)
                    signal.throwIfAborted()
                }
                if (hook && (reply.call.preparing || reply.call.kind === 'replacerBeforeRequest')) {
                    closeRequestPhase = openGenerationRequestPhase(hook.target)
                }
                const { requestPatch, ticket } = options
                const hostCall = reply.call
                if (requestPatch && ticket && !preparing && !options.preview && !preparation
                    && (hostCall.kind === 'replacerBeforeRequest' || hostCall.kind === 'replacerAfterRequest')
                    && hostCall.mainRequest === true && hostCall.mode === 'model') {
                    closeRequestPhase = openNativeGenerationRequestPhase({
                        ticket, consumer: documentConsumer(), holding,
                        characterId: requestPatch.characterId, conversationId: requestPatch.conversationId,
                        assertCurrent() {
                            signal.throwIfAborted()
                            requestPatch.assertCurrent()
                        },
                    })
                }
                if (options.inputStopped?.()) json = '{"ok":true}'
                else if (inferenceHost) {
                    activeEmbedding = new AbortController()
                    const inference = joinAbortSignals([signal, activeEmbedding.signal])
                    try {
                        json = await waitWhileLive(runInferenceCall(reply.call, inference.signal, inferenceHost), inference.signal, options.preview && assertPreview)
                    } catch (error) {
                        if (!activeEmbedding.signal.aborted) throw error
                        // Lua dropped this search. Acknowledge its ID without waiting for the model.
                    } finally {
                        inference.dispose()
                        activeEmbedding = undefined
                    }
                } else if (reply.call.kind === 'mcp') {
                    const { call } = reply
                    // The stored reply can hold memory entries of its own, even if the status poll is still behind.
                    if (call.entry === 'internal:graphmem' && call.action === 'call' && call.followUp && options.beforeNextChoice) {
                        await waitWhileLive(options.beforeNextChoice(undefined, signal, true), signal)
                    }
                    json = await waitWhileLive(runMCP(call), signal, served?.assertTarget)
                } else if (reply.call.kind === 'image') {
                    // The inlay write must use the checkpoint revision, even if the status poll is still behind.
                    const ownsOutput = outputImage && options.beforeNextChoice
                        ? await waitWhileLive(options.beforeNextChoice(undefined, signal, true), signal) : undefined
                    const answer = await waitWhileLive(runImage(reply.call, signal, ownsOutput), signal, served?.assertTarget)
                    if (answer === undefined) return
                    json = answer
                } else if (hook && reply.call.kind === 'provider') {
                    const { call } = reply
                    previewReply = { call, units: await waitWhileLive(previewProviderAnswers(call, signal, hook), signal, hook.assertTarget) }
                } else if (reply.call.kind === 'provider') {
                    const { preparing, followUp, collectStream, argument } = reply.call
                    const buffered = preparing || followUp ? !collectStream : !!options.bufferedProviders
                    const providerOptions = preparing || followUp || (!buffered && argument?.mode === 'model') ? options : undefined
                    reply = await waitWhileLive(serveProvider(holding, reply.call, signal, exchange, buffered, providerOptions), signal)
                    holdingPreparationPlugin = false
                    holding = undefined
                    continue
                } else {
                    const { call } = reply
                    if (call.kind === 'script' && call.mode === 'editoutput' && options.beforeNextChoice
                        && (call.processedChoice !== undefined || call.listenerCommitted)) {
                        const ownsOutput = await waitWhileLive(options.beforeNextChoice(call.processedChoice, signal, !!call.listenerCommitted), signal)
                        signal.throwIfAborted()
                        if (!ownsOutput()) return
                    }
                    json = await waitWhileLive(runPluginCall(call, signal, options, holding), signal, served?.assertTarget)
                }
            } finally {
                if (outputImage) window.removeEventListener('pagehide', stopHost)
                stops?.removeEventListener('abort', stopHost)
                if (closeRequestPhase) {
                    if (options.requestPatch) {
                        await waitWhileLive(closeRequestPhase(), signal)
                        options.requestPatch.assertProjected()
                    } else await closeRequestPhase()
                }
            }
            signal.throwIfAborted()
            if (reply.call.kind !== 'previewBody') served?.afterHook()
            holdingPreparationPlugin = false
            holdingTool = false
            if (previewReply) {
                const { call, units } = previewReply
                reply = await waitWhileLive(serveProvider(holding, call, signal, exchange, !call.collectStream, undefined, units), signal)
                holding = undefined
                continue
            }
            const parts = json === undefined ? [{ id: holding, index: 0, last: true, text: '' }] : encodeAnswer(holding, reply.call.kind, json)
            for (const part of parts) {
                reply = await exchange(true, part)
                if (reply.state === 'closed' || reply.state === 'cancelled') return
                if (!part.last && reply.state !== 'more') throw new Error('Native plugin host did not acknowledge an answer part')
            }
            holding = undefined
        }
    } catch (error) {
        if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) throw error
    } finally {
        if (pendingDialogs.size) window.removeEventListener('pagehide', loseDialogs)
        page?.removeEventListener('pagehide', losePage)
        if (watchFailure) throw watchFailure.error
    }
}

export function startPump(
    key: string,
    send: HostSend,
    signal: AbortSignal | undefined,
    preparation?: NativeInferencePreparation,
    options?: NativePluginHostOptions,
): NativePluginHost {
    const active = pumps.get(key)
    if (active) return active
    const controller = new AbortController()
    // A preparation serves local models alone, which answer with no picture.
    const inlayMetadata = preparation ? undefined : options?.inlayMetadata ?? newInlayMetadata()
    const stop = () => controller.abort()
    if (signal?.aborted) stop()
    else signal?.addEventListener('abort', stop, { once: true })
    const finished = Promise.resolve().then(() => {
        if (!controller.signal.aborted) return pumpHost(send, controller, preparation, { ...options, inlayMetadata })
    }).finally(() => {
        stop()
        signal?.removeEventListener('abort', stop)
        pumps.delete(key)
        void releaseLocalChat(preparation ?? options?.preview)
    })
    const host = { stop, finished }
    pumps.set(key, host)
    return host
}
