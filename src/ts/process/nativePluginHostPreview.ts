import { invoke } from '@tauri-apps/api/core'
import { pluginV2 } from '../plugins/plugins.svelte'
import type { GeneratingConversation } from '../storage/persistentDataStore'
import { openGenerationRequestPhase } from './generationRequestPhase'
import { alertStore } from '../alert'
import { bodyIntercepterStore } from '../stores.svelte'
import { noticeScriptTimeout } from './scriptTimeoutNotice'
import {
    retryNativeEnd, type NativeHostCall, type NativeHostExchange, type NativeGenerationPreview,
    type NativeGenerationPreviewReply, type NativePluginParticipation,
} from '../storage/nativeGeneration'
import { documentConsumer, waitWhileLive, type HostSend } from './nativePluginHostWire'
import { lostExchangeMessage } from './nativeRefusalMessage'
import type { PreviewBodyCall } from './nativePluginHostCalls'
import { startPump } from './nativePluginHostPump'

export function captureNativePreviewHooks(plugins: NativePluginParticipation | undefined, kind: 'prompt' | 'body') {
    const beforeRequest = plugins?.settled && plugins.replacerBeforeRequest > 0 ? new Set(pluginV2.replacerbeforeRequest) : undefined
    const afterRequest = plugins?.settled && plugins.replacerAfterRequest > 0 ? new Set(pluginV2.replacerafterRequest) : undefined
    const intercepters = plugins?.settled && plugins.bodyIntercepters > 0
        ? bodyIntercepterStore.map(interceptor => ({ interceptor, callback: interceptor.callback })) : undefined
    const selected = plugins?.settled ? [...plugins.auxProviders ?? [], ...plugins.scriptProviders ?? []] : []
    const providers = new Map(selected.map(({ name, registered }) =>
        [name, registered ? pluginV2.providers.get(name) : undefined] as const))
    return {
        editProcess: plugins?.settled && plugins.editProcess > 0 ? new Set(pluginV2.editprocess) : undefined,
        beforeRequest: kind === 'body' ? beforeRequest : undefined,
        afterRequest: kind === 'body' ? afterRequest : undefined,
        // The requests of memory and start triggers run before either preview is ready.
        preparing: beforeRequest || afterRequest || intercepters || providers.size
            ? { beforeRequest, afterRequest, intercepters, providers } : undefined,
    }
}

export type NativePreviewHost = ReturnType<typeof captureNativePreviewHooks> & {
    assertCurrent(): void
    target: GeneratingConversation
    recordProcessEmotions(names: string[], assertLive: () => void): Promise<void>
    localMiniLM: boolean
    localSummary: boolean
    assertTarget(): void
    afterHook(): void
}

/** A preview has no generation ticket. Its port lives only as long as its initiating page and command. */
export async function serveNativePreview(operation: string, reply: Promise<NativeGenerationPreviewReply>,
    preview: NativePreviewHost): Promise<NativeGenerationPreview> {
    const lost = new AbortController()
    let served = false
    let refusal: unknown
    let pending: { id: string; kind: NativeHostCall['kind'] } | undefined
    const exchange = async (request: Parameters<HostSend>[0], close = false) => {
        // The answer of an open Lua question can arrive while the next call is held.
        if (request.answer?.last && request.answer.id === pending?.id) pending = undefined
        const response = await invoke<NativeHostExchange>('native_generation_preview_host_exchange', {
            operation, ...request, holding: request.holding ?? null, answer: request.answer ?? null, close,
        }).catch(error => {
            refusal = error
            throw error
        })
        if (response.state === 'call') {
            served = true
            pending = { id: response.id, kind: response.call.kind }
        }
        // Normal completion closes the observer after the last answer. Earlier closure loses the call.
        if (response.state === 'cancelled' || (pending && response.state === 'closed')) lost.abort()
        return response
    }
    const finish = async (result: NativeGenerationPreview, processEmotions: string[] | undefined, signal: AbortSignal) => {
        if (!('unsupported' in result) && processEmotions?.length) {
            const assertLive = () => {
                signal.throwIfAborted()
                preview.assertCurrent()
            }
            assertLive()
            await waitWhileLive(preview.recordProcessEmotions(processEmotions, assertLive), signal)
        }
        // The successful Body is already escaped. Keep it on the page for the normal afterRequest chain.
        if (preview.afterRequest && 'body' in result) {
            for (const replacer of preview.afterRequest) {
                if (!pluginV2.replacerafterRequest.has(replacer)) continue
                signal.throwIfAborted()
                preview.assertCurrent()
                const closeRequestPhase = openGenerationRequestPhase(preview.target)
                try {
                    result.body = await waitWhileLive(Promise.resolve(replacer(result.body, 'model')), signal, preview.assertTarget)
                } finally { await closeRequestPhase() }
                preview.afterHook()
            }
        }
    }
    let accepted: { body: string } | undefined
    const checkBody = async ({ body, processEmotions }: PreviewBodyCall, signal: AbortSignal) => {
        const result = { body }
        await finish(result, processEmotions, signal)
        const blank = result.body.trim() === ''
        if (!blank) accepted = result
        return blank
    }
    const host = startPump(JSON.stringify(['preview', operation]), exchange, lost.signal, undefined, {
        preview: { ...preview, checkBody },
        target: preview.target,
        avatarTarget: { characterId: preview.target.characterId, assertCurrent: preview.assertTarget },
    })
    const losePage = () => lost.abort()
    window.addEventListener('pagehide', losePage, { once: true })
    // An afterRequest handler that throws ends the host too, with its own error.
    void host.finished.catch(error => lost.abort(error === refusal ? new Error(lostExchangeMessage(error)) : error))
    try {
        const { processEmotions, scripts, ...result } = await waitWhileLive(reply, lost.signal, preview.assertTarget)
        lost.signal.throwIfAborted()
        for (const msg of scripts?.errors ?? []) alertStore.set({ type: 'error', msg })
        if (scripts?.timedOut) noticeScriptTimeout(false)
        // The size of a preview is known only once it is prepared.
        if (served && 'unsupported' in result && result.unsupported !== 'preview-limit') throw new Error('Native preview refused after preparation started')
        // The preview result can arrive before the observer sees that Lua dropped its search.
        if (pending?.kind === 'embed' && preview.localMiniLM) pending = undefined
        if (pending) throw new Error('Native preview ended before the host answered')
        host.stop()
        if ('bodyHandled' in result) {
            if (!result.bodyHandled || !accepted) throw new Error('Missing edited preview body')
            return accepted
        }
        await finish(result, processEmotions, lost.signal)
        return result
    } finally {
        host.stop()
        window.removeEventListener('pagehide', losePage)
        await retryNativeEnd(() => exchange({ consumer: documentConsumer(), serve: false, waitMs: 0 }, true)).catch(() => {})
    }
}
