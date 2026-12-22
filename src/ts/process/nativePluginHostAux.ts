import { invoke } from '@tauri-apps/api/core'
import type { NativeHostExchange } from '../storage/nativeGeneration'
import { documentConsumer, type HostSend } from './nativePluginHostWire'
import type { NativePluginHostOptions } from './nativePluginHostCalls'
import { type NativePluginHost, startPump } from './nativePluginHostPump'

/** A standalone request owns its own pump, even when a running Send is waiting on the same plugin. */
export function startNativeAuxHost(requestId: string, { streams, ...options }: Pick<NativePluginHostOptions, 'beforePlugin' | 'risuAccess'> & {
    /** The caller takes a provider's stream. Otherwise only its shape is reported. */
    streams?: boolean
} = {}): NativePluginHost {
    return startPump(JSON.stringify(['aux', requestId]), ({ consumer, serve, holding, answer, waitMs }) =>
        invoke<NativeHostExchange>('native_generation_aux_host_exchange', {
            requestId, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs,
        }), undefined, undefined, { ...(!streams && { bufferedProviders: true }), ...options })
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
    await inputHostExchange(operation, { consumer: documentConsumer(), serve: false, waitMs: 0 }, end)
}
