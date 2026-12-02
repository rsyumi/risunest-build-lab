import { get } from 'svelte/store'
import { language } from 'src/lang'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { loadedStore } from '../stores.svelte'
import {
    isUnknownNativeGenerationTicket, nativeGenerationCancel, nativeGenerationHostExchange, NATIVE_GENERATION_STATUS_WAIT_CAP_MS,
    retryNativeGenerationRead, type NativeGenerationDecimal, type NativeGenerationTicket,
    type NativeHostAnswerPart, type NativeHostCall,
} from '../storage/nativeGeneration'

const PART_UNITS = 262_144
const ANSWER_BYTES = 16 * 1024 * 1024
const DIAGNOSTIC_UNITS = 4_096

let consumer: string | undefined
const documentConsumer = () => consumer ??= crypto.randomUUID()

interface NativePluginHost {
    stop(): void
    finished: Promise<void>
}

const pumps = new Map<string, NativePluginHost>()

function safeEnd(text: string, start: number, size: number): number {
    const end = Math.min(start + size, text.length)
    const left = text.charCodeAt(end - 1)
    const right = text.charCodeAt(end)
    return left >= 0xd800 && left <= 0xdbff && right >= 0xdc00 && right <= 0xdfff ? end - 1 : end
}

function failureAnswer(message: string): string {
    return JSON.stringify({ ok: false, message: message.slice(0, safeEnd(message, 0, DIAGNOSTIC_UNITS)) })
}

function encodeAnswer(id: NativeGenerationDecimal, json: string): NativeHostAnswerPart[] {
    if (json.length <= ANSWER_BYTES) {
        const encoder = new TextEncoder()
        const parts: NativeHostAnswerPart[] = []
        let bytes = 0
        for (let start = 0; start < json.length;) {
            const end = safeEnd(json, start, PART_UNITS)
            const text = json.slice(start, end)
            bytes += encoder.encode(text).byteLength
            if (bytes > ANSWER_BYTES) break
            parts.push({ id, index: parts.length, last: end === json.length, text })
            start = end
        }
        if (parts.at(-1)?.last) return parts
    }
    return [{ id, index: 0, last: true, text: failureAnswer(language.risuNest.plugins.generationFailure) }]
}

function waitWhileLive<T>(operation: Promise<T>, signal: AbortSignal): Promise<T> {
    return new Promise((resolve, reject) => {
        const abort = () => reject(signal.reason)
        signal.addEventListener('abort', abort, { once: true })
        operation.then(resolve, reject).finally(() => signal.removeEventListener('abort', abort))
        if (signal.aborted) abort()
    })
}

function replacerAnswer(value: unknown): string {
    try {
        const json = JSON.stringify(value)
        if (json !== undefined) return `{"ok":true,"value":${json}}`
    } catch { /* The native owner rejects values that cannot cross JSON. */ }
    return '{"ok":true,"value":null}'
}

function textReplacerAnswer(value: unknown): string {
    if (typeof value === 'string') return replacerAnswer(value)
    // A failed buffered Send stores the primitive text before surfacing its invalid-result error.
    if (value === null || value === undefined || typeof value === 'boolean' || typeof value === 'number') {
        return JSON.stringify({ ok: false, fallbackText: String(value) })
    }
    return '{"ok":true,"value":null}'
}

async function runReplacers<T>(
    replacers: ReadonlySet<(input: T, mode: string) => T | Promise<T>>, value: T, mode: string, signal: AbortSignal,
    answer: (value: T) => string,
): Promise<string> {
    if (replacers.size === 0) return '{"ok":true}'
    try {
        for (const replacer of replacers) {
            signal.throwIfAborted()
            value = await replacer(value, mode)
        }
    } catch (error) {
        let message: string
        try { message = error instanceof Error ? error.message : String(error) }
        catch { message = language.risuNest.plugins.generationFailure }
        return failureAnswer(message)
    }
    signal.throwIfAborted()
    return answer(value)
}

function runHostCall(call: NativeHostCall, signal: AbortSignal): Promise<string> {
    return call.kind === 'replacerBeforeRequest'
        ? runReplacers(pluginV2.replacerbeforeRequest, call.messages, call.mode, signal, replacerAnswer)
        : runReplacers(pluginV2.replacerafterRequest, call.text, call.mode, signal, textReplacerAnswer)
}

async function pumpHost(ticket: NativeGenerationTicket, controller: AbortController): Promise<void> {
    const { signal } = controller
    let holding: NativeGenerationDecimal | undefined
    let watching = false
    let watchFailure: { error: unknown } | undefined
    const exchange = (serve: boolean, answer?: NativeHostAnswerPart) => {
        const request = { ticket, consumer: documentConsumer(), serve, holding, answer, waitMs: NATIVE_GENERATION_STATUS_WAIT_CAP_MS }
        return waitWhileLive(retryNativeGenerationRead(() => nativeGenerationHostExchange(request), signal), signal)
    }
    const watchCancellation = async () => {
        if (watching) return
        watching = true
        try {
            // A held callback may never return. This exchange can see cancellation without taking a call.
            while (holding && !signal.aborted) {
                const reply = await exchange(false)
                if (reply.state === 'closed' || reply.state === 'cancelled') {
                    controller.abort()
                    return
                }
                if (reply.state !== 'idle') throw new Error('Invalid native plugin host observation')
            }
        } catch (error) {
            if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) watchFailure = { error }
            controller.abort()
        } finally {
            watching = false
        }
    }

    try {
        let reply = await exchange(true)
        while (!signal.aborted) {
            if (reply.state === 'closed' || reply.state === 'cancelled') return
            if (reply.state !== 'call') {
                reply = await exchange(true)
                continue
            }
            holding = reply.id
            void watchCancellation()
            const json = await waitWhileLive(runHostCall(reply.call, signal), signal)
            const parts = encodeAnswer(holding, json)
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
        if (watchFailure) throw watchFailure.error
    }
}

/** Supersedes the previous document before waiting for plugin startup to serve its pending call. */
export async function handoffNativePluginHost(ticket: NativeGenerationTicket, signal: AbortSignal): Promise<void> {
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
        try { await startNativePluginHost(ticket, signal).finished }
        catch (error) {
            if (!signal.aborted) await nativeGenerationCancel(ticket, 'authority')
            throw error
        }
    } catch (error) {
        if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) throw error
    }
}

/** Starts the main-frame exchange for one live generation ticket. */
export function startNativePluginHost(ticket: NativeGenerationTicket, signal?: AbortSignal): NativePluginHost {
    const key = JSON.stringify([ticket.epoch, ticket.sequence])
    const active = pumps.get(key)
    if (active) return active
    const controller = new AbortController()
    const stop = () => controller.abort()
    if (signal?.aborted) stop()
    else signal?.addEventListener('abort', stop, { once: true })
    const finished = Promise.resolve().then(() => {
        if (!controller.signal.aborted) return pumpHost(ticket, controller)
    }).finally(() => {
        stop()
        signal?.removeEventListener('abort', stop)
        pumps.delete(key)
    })
    const host = { stop, finished }
    pumps.set(key, host)
    return host
}
