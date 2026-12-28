import { invoke } from '@tauri-apps/api/core'
import { retryNativeEnd, type NativeHostExchange } from '../storage/nativeGeneration'
import { documentConsumer, type HostSend } from './nativePluginHostWire'
import type { NativePluginHostOptions } from './nativePluginHostCalls'
import { type NativePluginHost, startPump } from './nativePluginHostPump'

/** A standalone request owns its own pump, even when a running Send is waiting on the same plugin. */
export function startNativeAuxHost(requestId: string, { streams, ...options }: Pick<NativePluginHostOptions, 'beforePlugin' | 'risuAccess' | 'moduleTools' | 'target' | 'inlayMetadata'> & {
    /** The caller takes a provider's stream. Otherwise only its shape is reported. */
    streams?: boolean
} = {}): NativePluginHost {
    return startPump(JSON.stringify(['aux', requestId]), ({ consumer, serve, holding, answer, waitMs }) =>
        invoke<NativeHostExchange>('native_generation_aux_host_exchange', {
            requestId, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs,
        }), undefined, undefined, { ...(!streams && { bufferedProviders: true }), ...options })
}

/**
 * Runs the local models of the embedding call `operation` in this page. Aborting `signal`, or a page that can no longer
 * serve the call, ends it cancelled.
 */
export function startNativeEmbeddingHost(operation: string, signal?: AbortSignal): { stop(): void, failure(): unknown } {
    const exchange = ({ consumer, serve, holding, answer, waitMs }: Parameters<HostSend>[0], close = false) =>
        invoke<NativeHostExchange>('native_embedding_host_exchange', {
            operation, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs, close,
        })
    const end = () => { void retryNativeEnd(() => exchange({ consumer: documentConsumer(), serve: false, waitMs: 0 }, true)).catch(() => {}) }
    const host = startPump(JSON.stringify(['embedding', operation]), request => exchange(request), undefined,
        { localEmbedding: true, localSummary: undefined, assertCurrent() {} })
    let failure: unknown
    void host.finished.catch(error => {
        failure = error
        end()
    })
    signal?.addEventListener('abort', end, { once: true })
    return {
        stop() {
            signal?.removeEventListener('abort', end)
            host.stop()
        },
        failure: () => failure,
    }
}

function inputHostExchange(operation: string, request: Parameters<HostSend>[0], end?: 'withdraw' | 'close'): Promise<NativeHostExchange> {
    const { consumer, serve, holding, answer, waitMs } = request
    return invoke<NativeHostExchange>('native_script_input_host_exchange', {
        operation, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs, ...(end && { end }),
    })
}

/** Serves the `editinput` plugin handlers for the native input submit `operation`. */
export function startNativeInputHost(operation: string, inputStopped?: () => boolean): NativePluginHost {
    return startPump(JSON.stringify(['input', operation]), request => inputHostExchange(operation, request), undefined, undefined, { inputStopped })
}

/** Serves what the scripts of the chat interaction `operation` show, ask and request, until the run ends. */
export function startNativeInteractionHost(operation: string,
    options: Required<Pick<NativePluginHostOptions, 'target' | 'avatarTarget' | 'preparingProviders'>>): NativePluginHost {
    return startPump(JSON.stringify(['interaction', operation]), request => inputHostExchange(operation, request), undefined, undefined,
        { ...options, bufferedProviders: true })
}

/**
 * Ends the handlers call of `operation`: `withdraw` unless a handler has received it, which then runs to its answer,
 * and `close` in any case, which ends it lost.
 */
export async function endNativeInputHost(operation: string, end: 'withdraw' | 'close'): Promise<void> {
    await retryNativeEnd(() => inputHostExchange(operation, { consumer: documentConsumer(), serve: false, waitMs: 0 }, end))
}
