import { get } from 'svelte/store'
import { invoke } from '@tauri-apps/api/core'
import { Buffer } from 'buffer'
import { language } from 'src/lang'
import { alertConfirm, alertError, alertInput, alertNormal, alertSelect } from '../alert'
import { capturePluginParticipation, pluginV2 } from '../plugins/plugins.svelte'
import { localModels, type LocalModel } from './memory/localModels'
import { getDatabase } from '../storage/database.svelte'
import type { GeneratingConversation } from '../storage/persistentDataStore'
import { openGenerationRequestPhase } from './generationRequestPhase'
import { bodyIntercepterStore, loadedStore } from '../stores.svelte'
import {
    isUnknownNativeGenerationTicket, nativeGenerationCancel, nativeGenerationHostExchange, nativeGenerationProof,
    NATIVE_GENERATION_STATUS_WAIT_CAP_MS,
    retryNativeGenerationRead, type NativeGenerationDecimal, type NativeGenerationTicket,
    type NativeHostAnswerPart, type NativeHostCall, type NativeHostExchange, type NativeGenerationPreview, type NativePluginParticipation,
} from '../storage/nativeGeneration'

const PART_UNITS = 262_144
const ANSWER_BYTES = 16 * 1024 * 1024
const REQUEST_ANSWER_BYTES = 64 * 1024 * 1024
const DIAGNOSTIC_UNITS = 4_096
const EMBEDDING_MAX_ROWS = 64
const EMBEDDING_MAX_DIMENSIONS = 16_384
const MAX_EMBEDDING_INPUT_UNITS = 9 * 1024 * 1024

let consumer: string | undefined
const documentConsumer = () => consumer ??= crypto.randomUUID()

interface NativePluginHost {
    stop(): void
    finished: Promise<void>
}

interface NativeEmbeddingPreparation {
    assertCurrent(): void
}

interface NativeEmbeddingHost extends NativePluginHost {
    release(): Promise<void>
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

function encodeAnswer(id: NativeGenerationDecimal, kind: NativeHostCall['kind'], json: string): NativeHostAnswerPart[] {
    // These calls can return a complete request or one of its inline images.
    const limit = kind === 'inlayImage' || kind === 'assetImage' || kind === 'replacerBeforeRequest'
        || kind === 'bodyIntercepter' || kind === 'toolRoundIntercepter'
        ? REQUEST_ANSWER_BYTES : ANSWER_BYTES
    if (json.length <= limit) {
        const encoder = new TextEncoder()
        const parts: NativeHostAnswerPart[] = []
        let bytes = 0
        for (let start = 0; start < json.length;) {
            const end = safeEnd(json, start, PART_UNITS)
            const text = json.slice(start, end)
            bytes += encoder.encode(text).byteLength
            if (bytes > limit) break
            parts.push({ id, index: parts.length, last: end === json.length, text })
            start = end
        }
        if (parts.at(-1)?.last) return parts
    }
    return [{ id, index: 0, last: true, text: failureAnswer(language.risuNest.plugins.generationTooLarge) }]
}

function waitWhileLive<T>(operation: Promise<T>, signal: AbortSignal, assertTarget?: () => void): Promise<T> {
    return new Promise((resolve, reject) => {
        const cleanup = () => {
            signal.removeEventListener('abort', abort)
            if (watch !== undefined) clearInterval(watch)
        }
        const abort = () => { cleanup(); reject(signal.reason) }
        // A preview hook can outlive its page selection and the native command. Only loss of ownership ends the wait.
        const watch = assertTarget && setInterval(() => {
            try { assertTarget() }
            catch (error) { cleanup(); reject(error) }
        }, 100)
        signal.addEventListener('abort', abort, { once: true })
        operation.then(resolve, reject).finally(cleanup)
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
    answer: (value: T) => string, captured?: typeof replacers, assertTarget?: () => void,
): Promise<string> {
    if (replacers.size === 0) return '{"ok":true}'
    try {
        for (const replacer of captured ?? replacers) {
            if (captured && !replacers.has(replacer)) continue
            signal.throwIfAborted()
            assertTarget?.()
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

// One call site's chain of script handlers, with `processScriptFull`'s nullish rule. A chain that ends with something
// other than text answers a non-text value, which the native runner rejects.
async function runScripts(call: Extract<NativeHostCall, { kind: 'script' }>, signal: AbortSignal, preview?: NativePreviewHost): Promise<string> {
    const handlers = pluginV2[call.mode]
    if (handlers.size === 0) return '{"ok":true}'
    let data: unknown = call.text
    try {
        for (const handler of preview?.editProcess ?? handlers) {
            if (preview && !handlers.has(handler)) continue
            preview?.assertTarget()
            const result = await handler(data as string)
            signal.throwIfAborted()
            if (result !== null && result !== undefined) data = result
        }
    } catch (error) {
        signal.throwIfAborted()
        let message: string
        try { message = error instanceof Error ? error.message : String(error) }
        catch { message = language.risuNest.plugins.generationFailure }
        return failureAnswer(message)
    }
    if (data === call.text) return '{"ok":true}'
    return typeof data === 'string' ? replacerAnswer(data) : '{"ok":true,"value":false}'
}

/** The interceptor loop of `globalFetch` and `fetchNative`: a falsy result keeps the body and a throw is logged. */
export async function runBodyIntercepters(label: string, body: unknown, signal?: AbortSignal, toolRound = false): Promise<string> {
    if (bodyIntercepterStore.length === 0) return '{"ok":true}'
    if (label === 'meta_gemini' || label === 'meta_gemini_stream') {
        // Gemini hands every interceptor the same response metadata, with all three fields, and ignores what they return.
        const { usageMetadata, modelStatus, promptFeedback } = body as Record<string, unknown>
        const value = label === 'meta_gemini' ? { usageMetadata, modelStatus, promptFeedback } : body
        for (const interceptor of bodyIntercepterStore) {
            signal?.throwIfAborted()
            try {
                await interceptor.callback(value, label)
            }
            catch (e) {
                console.error(e)
            }
        }
        signal?.throwIfAborted()
        return '{"ok":true}'
    }
    const original = body
    const initial = toolRound ? replacerAnswer(original) : undefined
    for (const interceptor of bodyIntercepterStore) {
        signal?.throwIfAborted()
        try {
            body = await interceptor.callback(body, label) || body
        }
        catch (e) {
            console.error(e)
        }
    }
    signal?.throwIfAborted()
    // The next tool round reuses the caller's body, including in-place edits but not a replacement.
    if (toolRound && body !== original && replacerAnswer(original) === initial) return replacerAnswer({ replacement: body })
    if (toolRound) return replacerAnswer({ body: original, ...(body !== original && { replacement: body }) })
    // An object callback can edit the body in place, so only an unchanged text keeps the native bytes.
    return typeof original === 'string' && body === original ? '{"ok":true}' : replacerAnswer(body)
}

// The `alert*` call of a native script, answered with what that function returns. A notice answers once it is queued,
// as TS goes on without waiting for it.
async function runDialog(call: Extract<NativeHostCall, { kind: 'dialog' }>): Promise<string> {
    try {
        switch (call.type) {
            case 'normal':
                alertNormal(call.msg as string)
                return '{"ok":true}'
            case 'error':
                alertError(call.msg as string)
                return '{"ok":true}'
            case 'input': return replacerAnswer(await alertInput(call.msg as string))
            case 'select': return replacerAnswer(await alertSelect(call.msg as string[], call.display as string | undefined))
            case 'confirm': return replacerAnswer(await alertConfirm(call.msg as string))
        }
    } catch (error) {
        // The trigger throws what the function threw.
        let message: string
        try { message = error instanceof Error ? error.message : String(error) }
        catch { message = language.risuNest.plugins.generationFailure }
        return failureAnswer(message)
    }
}

async function runImage(call: Extract<NativeHostCall, { kind: 'image' }>, signal: AbortSignal): Promise<string> {
    try {
        const { generateAIImage } = await import('./stableDiff')
        const { writeInlayImage, removeInlayAsset } = await import('./files/inlays')
        signal.throwIfAborted()
        const options = call.orientation ? { orientation: call.orientation } : undefined
        const generated = await generateAIImage(call.prompt, call.character, call.negative, 'inlay', options, signal)
        signal.throwIfAborted()
        if (!generated) return replacerAnswer(call.v2 ? 'null' : 'Error: Image generation failed')
        const image = new Image()
        image.src = generated
        const id = await writeInlayImage(image, { signal })
        if (signal.aborted) {
            await removeInlayAsset(id)
            signal.throwIfAborted()
        }
        return replacerAnswer(`{{inlay::${id}}}`)
    } catch (error) {
        signal.throwIfAborted()
        return failureAnswer(error instanceof Error ? error.message : String(error))
    }
}

type ProviderCall = Extract<NativeHostCall, { kind: 'provider' }>
type ProviderUnit = { kind: 'open' | 'end' } | { kind: 'success' | 'fail' | 'delta' | 'error'; value: string }

async function* providerAnswers(call: ProviderCall, signal: AbortSignal, buffered: boolean): AsyncGenerator<ProviderUnit> {
    const provider = pluginV2.providers.get(call.name)
    if (!provider || call.argument === null) {
        yield { kind: 'fail', value: language.pluginProviderNotFound }
        return
    }
    let reader: ReadableStreamDefaultReader<string>
    try {
        const result = await provider(call.argument, signal)
        if (signal.aborted) {
            if (result?.content instanceof ReadableStream) void result.content.cancel(signal.reason).catch(() => {})
            return
        }
        if (!result) {
            yield { kind: 'fail', value: language.errors.unknownModel }
            return
        }
        const { content } = result
        if (!result.success) {
            const value = content instanceof ReadableStream
                ? await new Response(content.pipeThrough(new TransformStream(), { signal })).text() : content
            yield { kind: 'fail', value }
            return
        }
        if (!(content instanceof ReadableStream)) {
            yield { kind: 'success', value: content ?? '' }
            return
        }
        if (buffered) {
            // A buffered caller rejects a stream as a response type. Keep the pump available for the next call.
            void content.cancel().catch(() => {})
            yield { kind: 'open' }
            return
        }
        reader = content.getReader()
    } catch (error) {
        signal.throwIfAborted()
        let cause: string
        try { cause = JSON.stringify(error) }
        catch { cause = '{}' }
        const message = `Plugin Error from ${getDatabase().currentPluginProvider}: ${cause}`
        yield { kind: 'fail', value: message.slice(0, safeEnd(message, 0, DIAGNOSTIC_UNITS)) }
        return
    }

    const cancel = () => { void reader.cancel(signal.reason).catch(() => {}) }
    signal.addEventListener('abort', cancel, { once: true })
    let done = false
    try {
        yield { kind: 'open' }
        while (!signal.aborted) {
            const next = await reader.read()
            if (next.done) {
                done = true
                yield { kind: 'end' }
                return
            }
            yield { kind: 'delta', value: String(next.value) }
        }
    } catch (error) {
        signal.throwIfAborted()
        yield { kind: 'error', value: error instanceof Error ? error.message : String(error) }
    } finally {
        signal.removeEventListener('abort', cancel)
        if (!done && !signal.aborted) cancel()
        reader.releaseLock()
    }
}

type Exchange = (serve: boolean, answer?: NativeHostAnswerPart, waitMs?: number, heldId?: NativeGenerationDecimal) => Promise<NativeHostExchange>

async function serveProvider(id: NativeGenerationDecimal, call: ProviderCall, signal: AbortSignal, exchange: Exchange,
    buffered: boolean, onProviderStart?: NativePluginHostOptions['onProviderStart']): Promise<NativeHostExchange> {
    const onReply = onProviderStart?.()
    let index = 0
    for await (const unit of providerAnswers(call, signal, buffered)) {
        if (index === 0 && !signal.aborted) onReply?.(unit.kind === 'open')
        signal.throwIfAborted()
        const chunk = !buffered && (unit.kind === 'open' || unit.kind === 'delta')
        const parts = encodeAnswer(id, call.kind, replacerAnswer(unit))
        for (const part of parts) {
            const answer = { ...part, index: index++, ...(chunk && { chunk: true as const }) }
            for (;;) {
                const reply = await exchange(true, answer)
                if (reply.state === 'closed' || reply.state === 'cancelled' || (!chunk && part.last)) return reply
                if (reply.state === 'more') break
                if (!chunk || !part.last || reply.state !== 'idle') throw new Error('Native plugin host did not acknowledge a provider answer part')
            }
        }
    }
    signal.throwIfAborted()
    throw new Error('Native plugin provider finished without a reply')
}

type MediaRead = Extract<NativeHostCall, { kind: 'inlayImage' | 'inlayCaption' | 'assetImage' }>

function isMediaRead(call: NativeHostCall): call is MediaRead {
    return call.kind === 'inlayImage' || call.kind === 'inlayCaption' || call.kind === 'assetImage'
}

async function runMediaRead(call: MediaRead, signal: AbortSignal): Promise<string> {
    try {
        if (call.kind === 'assetImage') {
            const { readImage } = await import('../globalApi.svelte')
            signal.throwIfAborted()
            const bytes = await readImage(call.path)
            signal.throwIfAborted()
            return replacerAnswer(`data:image/png;base64,${Buffer.from(bytes).toString('base64')}`)
        }
        const { getInlayAsset } = await import('./files/inlays')
        const { inlayImageForProvider } = await import('./files/inlayProviderImage')
        signal.throwIfAborted()
        const asset = await getInlayAsset(call.key)
        if (asset?.type !== 'image') return replacerAnswer(null)
        signal.throwIfAborted()
        const { data, width, height } = asset
        const stored = { data, width, height }
        if (call.kind === 'inlayImage') {
            // Native has already tried this image. Return only a conversion the browser could make.
            const image = await inlayImageForProvider(call.key, stored, { skipNative: true })
            signal.throwIfAborted()
            return replacerAnswer(image === stored ? 'stored' : image)
        }
        const image = await inlayImageForProvider(call.key, stored)
        const { runImageEmbedding } = await import('./transformers')
        signal.throwIfAborted()
        const caption = await runImageEmbedding(image.data)
        return replacerAnswer(String(caption[0].generated_text))
    } catch (error) {
        signal.throwIfAborted()
        return failureAnswer(error instanceof Error ? error.message : String(error))
    }
}

async function adoptInlay(ticket: NativeGenerationTicket | undefined, signal: AbortSignal): Promise<string> {
    if (!ticket) throw new Error('Unexpected native inlay publication')
    const { getPersistentDataRuntime } = await import('../storage/persistentDataRuntime.svelte')
    const runtime = getPersistentDataRuntime()
    const proof = await retryNativeGenerationRead(() => nativeGenerationProof(ticket), signal)
    signal.throwIfAborted()
    if (proof.at !== 'issued' || proof.ticket.epoch !== ticket.epoch || proof.ticket.sequence !== ticket.sequence
        || !runtime.getNativeGenerationGuards().some(entry => entry.ticket.epoch === ticket.epoch
            && entry.ticket.sequence === ticket.sequence && entry.state === 'holding' && !entry.cancelled)) {
        throw new Error('Invalid native inlay publication')
    }
    // An alias is read directly from the store, but the next plugin write needs its revision.
    if (runtime.revision < proof.revision) await runtime.adoptNativeGenerationCommit(proof)
    return '{"ok":true}'
}

function runPluginCall(call: Exclude<NativeHostCall, ProviderCall>, signal: AbortSignal, options: NativePluginHostOptions): Promise<string> {
    const { preview } = options
    if (call.kind === 'igpPrimary') {
        if (!options.igpPrimary) throw new Error('IGP reply belongs to the initiating Send')
        return options.igpPrimary(call.messageId, call.outputHash, signal).then(() => '{"ok":true}')
    }
    if (call.kind === 'inlayPublished') return adoptInlay(options.ticket, signal)
    if (isMediaRead(call)) return runMediaRead(call, signal)
    if (call.kind === 'embed') throw new Error('Unexpected embedding on the native plugin host')
    if (call.kind === 'script') return runScripts(call, signal, preview)
    if (call.kind === 'bodyIntercepter' || call.kind === 'toolRoundIntercepter') {
        return runBodyIntercepters(call.label, call.body, signal, call.kind === 'toolRoundIntercepter')
    }
    if (call.kind === 'dialog') return runDialog(call)
    if (call.kind === 'image') return runImage(call, signal)
    return call.kind === 'replacerBeforeRequest'
        ? runReplacers(pluginV2.replacerbeforeRequest, call.messages, call.mode, signal, replacerAnswer, preview?.beforeRequest, preview?.assertTarget)
        : runReplacers(pluginV2.replacerafterRequest, call.text, call.mode, signal, textReplacerAnswer)
}

function embeddingAnswer(model: LocalModel, vectors: Float32Array[], expectedRows: number): string {
    const dimensions = vectors[0]?.length
    if (vectors.length !== expectedRows || !dimensions || dimensions > EMBEDDING_MAX_DIMENSIONS) {
        throw new Error(`Invalid ${model} embedding dimensions`)
    }
    const bytes = new ArrayBuffer(expectedRows * dimensions * Float32Array.BYTES_PER_ELEMENT)
    const view = new DataView(bytes)
    let offset = 0
    for (const vector of vectors) {
        if (!(vector instanceof Float32Array) || vector.length !== dimensions) {
            throw new Error(`Invalid ${model} embedding dimensions`)
        }
        for (const value of vector) {
            if (!Number.isFinite(value)) throw new Error(`Invalid ${model} embedding value`)
            view.setFloat32(offset, value, true)
            offset += Float32Array.BYTES_PER_ELEMENT
        }
    }
    return JSON.stringify({ ok: true, value: { dimensions, data: Buffer.from(bytes).toString('base64') } })
}

async function runEmbeddingCall(call: NativeHostCall, signal: AbortSignal, preparation: NativeEmbeddingPreparation): Promise<string> {
    let units = 0
    if (call.kind !== 'embed' || typeof call.model !== 'string' || !Object.hasOwn(localModels.models, call.model) || !Array.isArray(call.texts)
        || !call.texts.length || call.texts.length > EMBEDDING_MAX_ROWS
        || !call.texts.every(text => typeof text === 'string' && (units += text.length) <= MAX_EMBEDDING_INPUT_UNITS)) {
        throw new Error('Invalid native preparation embedding call')
    }
    try {
        const { runEmbedding } = await import('./transformers')
        preparation.assertCurrent()
        signal.throwIfAborted()
        const device = localModels.gpuModels.includes(call.model) ? 'webgpu' : 'wasm'
        const vectors = await runEmbedding(call.texts, localModels.models[call.model], device, signal)
        signal.throwIfAborted()
        return embeddingAnswer(call.model, vectors, call.texts.length)
    } catch (error) {
        signal.throwIfAborted()
        preparation.assertCurrent()
        return failureAnswer(error instanceof Error ? error.message : String(error))
    }
}

export function captureNativePreviewHooks(plugins: NativePluginParticipation | undefined, kind: 'prompt' | 'body') {
    const body = kind === 'body' && plugins?.settled
    return {
        editProcess: plugins?.settled && plugins.editProcess > 0 ? new Set(pluginV2.editprocess) : undefined,
        beforeRequest: body && plugins.replacerBeforeRequest > 0 ? new Set(pluginV2.replacerbeforeRequest) : undefined,
        afterRequest: body && plugins.replacerAfterRequest > 0 ? new Set(pluginV2.replacerafterRequest) : undefined,
    }
}

type NativePreviewHost = ReturnType<typeof captureNativePreviewHooks> & {
    target: GeneratingConversation
    assertTarget(): void
    assertCurrent(): void
    afterHook(): void
}

function previewHook(preview: NativePreviewHost, call: NativeHostCall): boolean {
    if (call.kind === 'script') return !!preview.editProcess && call.mode === 'editprocess'
    return call.kind === 'replacerBeforeRequest' && !!preview.beforeRequest && call.mode === 'model'
}

interface NativePluginHostOptions {
    ticket?: NativeGenerationTicket
    /** Resolve the main provider response type before forwarding its first answer. */
    onProviderStart?(): (streaming: boolean) => void
    igpPrimary?(messageId: string, outputHash: string, signal: AbortSignal): Promise<void>
    preview?: NativePreviewHost
    /** Settles once the page has adopted the preparation commit. */
    requestPhase?: Promise<void>
    bufferedProviders?: true
    /** Adopt the preceding buffered choice and return a live ownership check for the next handler. */
    beforeNextChoice?(text: string, signal: AbortSignal): Promise<() => boolean>
    /** Stops the host during or before a call native does not mark `finishOnStop`. */
    callStop?: AbortSignal
    /** A pending input call may outlive the selection that started it. */
    inputStopped?: () => boolean
}

/** One exchange with a native host port. */
type HostSend = (request: { consumer: string; serve: boolean; holding?: NativeGenerationDecimal; answer?: NativeHostAnswerPart;
    waitMs: number }) => Promise<NativeHostExchange>

async function pumpHost(send: HostSend, controller: AbortController, preparation?: NativeEmbeddingPreparation,
    options: NativePluginHostOptions = {}): Promise<void> {
    const { signal } = controller
    const stopHost = () => controller.abort()
    let holding: NativeGenerationDecimal | undefined
    let watching = false
    let watchFailure: { error: unknown } | undefined
    const exchange: Exchange = (serve, answer, waitMs = NATIVE_GENERATION_STATUS_WAIT_CAP_MS, heldId = holding) => {
        const request = { consumer: documentConsumer(), serve, holding: heldId, answer, waitMs }
        return waitWhileLive(retryNativeGenerationRead(() => {
            if (serve) preparation?.assertCurrent()
            if (serve) options.preview?.assertCurrent()
            else options.preview?.assertTarget()
            return send(request)
        }, signal), signal)
    }
    let holdingProvider = false
    let previewId: NativeGenerationDecimal | undefined
    const watchFailed = (error: unknown) => {
        if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) watchFailure = { error }
        controller.abort()
    }
    const pendingDialogs = new Set<NativeGenerationDecimal>()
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
        const json = await waitWhileLive(answer, signal)
        for (const part of encodeAnswer(id, 'dialog', json)) {
            if (!pendingDialogs.has(id)) return
            const receipt = await exchange(false, part, 0, id)
            if (receipt.state === 'closed' || receipt.state === 'cancelled') return stopHost()
            if (receipt.state === 'idle') return // Accepted or no longer awaited.
            if (part.last || receipt.state !== 'more') throw new Error('Invalid native Lua dialog acknowledgement')
        }
    }
    // Keep watching for Stop while a preview runs editoutput, even if the provider has no new delta.
    const answerPreview = async (providerId: NativeGenerationDecimal, id: NativeGenerationDecimal,
        call: Extract<NativeHostCall, { kind: 'script' }>) => {
        const json = await runScripts(call, signal)
        signal.throwIfAborted()
        for (const script of encodeAnswer(id, call.kind, json)) {
            const receipt = await exchange(false, script, 0, providerId)
            if (receipt.state === 'closed' || receipt.state === 'cancelled') return stopHost()
            if (receipt.state !== (script.last ? 'idle' : 'more')) throw new Error('Invalid stream preview acknowledgement')
        }
    }
    const watchCancellation = async () => {
        if (watching) return
        watching = true
        try {
            // A held callback may never return. The observer also serves editoutput during a provider stream.
            while (holding && !signal.aborted) {
                const reply = await exchange(false, undefined, undefined, previewId ?? holding)
                if (reply.state === 'call' && holdingProvider && !previewId && reply.call.kind === 'script' && reply.call.mode === 'editoutput') {
                    previewId = reply.id
                    void answerPreview(holding, reply.id, reply.call).catch(watchFailed).finally(() => { previewId = undefined })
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

    try {
        let reply = await exchange(true)
        while (!signal.aborted) {
            if (reply.state === 'closed' || reply.state === 'cancelled') return
            if (reply.state !== 'call') {
                reply = await exchange(true)
                continue
            }
            if (!preparation && !options.preview && reply.call.kind === 'dialog' && 'deferred' in reply.call && reply.call.deferred) {
                // Lua may issue another call before awaiting this one. Retry only the acknowledgement.
                const { id } = reply
                if (!pendingDialogs.size) window.addEventListener('pagehide', loseDialogs, { once: true })
                pendingDialogs.add(id)
                const answer = runDialog(reply.call)
                const opened = await exchange(false, { id, opened: true, index: 0, last: true, text: '' }, 0, id)
                if (opened.state === 'closed' || opened.state === 'cancelled') return
                if (opened.state !== 'idle') throw new Error('Invalid native Lua dialog acknowledgement')
                void answerDialog(id, answer).catch(watchFailed).finally(() => {
                    pendingDialogs.delete(id)
                    if (!pendingDialogs.size) window.removeEventListener('pagehide', loseDialogs)
                })
                reply = await exchange(true)
                continue
            }
            holding = reply.id
            holdingProvider = reply.call.kind === 'provider'
            preparation?.assertCurrent()
            options.preview?.assertCurrent()
            const media = isMediaRead(reply.call)
            const hook = options.preview && previewHook(options.preview, reply.call) ? options.preview : undefined
            if (options.preview && !media && !hook) throw new Error('Unexpected native preview call')
            void watchCancellation()
            const preparing = reply.call.preparing || media || (reply.call.kind === 'script' && reply.call.mode === 'editprocess')
                || reply.call.kind === 'dialog' || reply.call.kind === 'image'
            if (options.requestPhase && !preparing) await waitWhileLive(options.requestPhase, signal)
            // A call native marks `finishOnStop` (a trigger's similarity search) finishes after Stop; any other stops the host.
            const { callStop } = options
            const stops = callStop && !(reply.call.kind === 'embed' && reply.call.finishOnStop) ? callStop : undefined
            if (stops?.aborted) stopHost()
            stops?.addEventListener('abort', stopHost, { once: true })
            let json: string
            let closeRequestPhase: (() => Promise<void>) | undefined
            try {
                signal.throwIfAborted()
                if (hook && reply.call.kind === 'replacerBeforeRequest') closeRequestPhase = openGenerationRequestPhase(hook.target)
                if (options.inputStopped?.()) json = '{"ok":true}'
                else if (preparation) json = await waitWhileLive(runEmbeddingCall(reply.call, signal, preparation), signal)
                else if (reply.call.kind === 'provider') {
                    const buffered = !!(reply.call.preparing || options.bufferedProviders)
                    const onStart = !buffered && reply.call.argument?.mode === 'model' ? options.onProviderStart : undefined
                    reply = await waitWhileLive(serveProvider(holding, reply.call, signal, exchange, buffered, onStart), signal)
                    holdingProvider = false
                    holding = undefined
                    continue
                } else {
                    const { call } = reply
                    if (call.kind === 'script' && call.mode === 'editoutput' && call.processedChoice !== undefined && options.beforeNextChoice) {
                        const ownsOutput = await waitWhileLive(options.beforeNextChoice(call.processedChoice, signal), signal)
                        signal.throwIfAborted()
                        if (!ownsOutput()) return
                    }
                    json = await waitWhileLive(runPluginCall(call, signal, options), signal, hook?.assertTarget)
                }
            } finally {
                stops?.removeEventListener('abort', stopHost)
                if (closeRequestPhase) await closeRequestPhase()
            }
            signal.throwIfAborted()
            hook?.afterHook()
            const parts = encodeAnswer(holding, reply.call.kind, json)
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
        // The new document may have loaded before the first reply was committed. Only the initiating Send owns speech.
        let ownsOutput: (() => boolean) | undefined
        try {
            await startNativePluginHost(ticket, signal, {
                async beforeNextChoice(_, live) {
                    if (ownsOutput) return ownsOutput
                    const { getPersistentDataRuntime } = await import('../storage/persistentDataRuntime.svelte')
                    const runtime = getPersistentDataRuntime()
                    ownsOutput = () => runtime.getNativeGenerationGuards().some(entry =>
                        entry.ticket.epoch === ticket.epoch && entry.ticket.sequence === ticket.sequence
                        && entry.state === 'holding' && !entry.cancelled)
                    const checkpoint = await retryNativeGenerationRead(() => nativeGenerationProof(ticket), live)
                    live.throwIfAborted()
                    if (!ownsOutput()) return ownsOutput
                    if (checkpoint.at !== 'issued' || checkpoint.outputMessageId === null) throw new Error('Missing native generation checkpoint')
                    await runtime.adoptNativeGenerationCommit(checkpoint)
                    return ownsOutput
                },
            }).finished
        }
        catch (error) {
            if (!signal.aborted) await nativeGenerationCancel(ticket, 'authority')
            throw error
        }
    } catch (error) {
        if (!signal.aborted && !isUnknownNativeGenerationTicket(error)) throw error
    }
}

/** Starts the main-frame exchange for one live generation ticket. */
export function startNativePluginHost(ticket: NativeGenerationTicket, signal?: AbortSignal, options?: NativePluginHostOptions): NativePluginHost {
    return startHost(ticket, signal, undefined, { ...options, ticket })
}

/**
 * Serves only built-in local embedding requests for the initiating Send. `signal` stops the host
 * during or before a call native does not mark `finishOnStop`.
 */
export function startNativeEmbeddingHost(
    ticket: NativeGenerationTicket,
    preparation: NativeEmbeddingPreparation,
    signal?: AbortSignal,
): NativeEmbeddingHost {
    return {
        ...startHost(ticket, undefined, preparation, { callStop: signal }),
        async release() {
            await retryNativeGenerationRead(() => nativeGenerationHostExchange({
                ticket, consumer: documentConsumer(), serve: false, waitMs: 0, preparation: true, releasePreparation: true,
            }))
        },
    }
}

function startHost(
    ticket: NativeGenerationTicket,
    signal: AbortSignal | undefined,
    preparation?: NativeEmbeddingPreparation,
    options?: NativePluginHostOptions,
): NativePluginHost {
    const send: HostSend = request => nativeGenerationHostExchange({ ticket, ...request, ...(preparation && { preparation: true as const }) })
    return startPump(JSON.stringify([ticket.epoch, ticket.sequence, !!preparation]), send, signal, preparation, options)
}

function startPump(
    key: string,
    send: HostSend,
    signal: AbortSignal | undefined,
    preparation?: NativeEmbeddingPreparation,
    options?: NativePluginHostOptions,
): NativePluginHost {
    const active = pumps.get(key)
    if (active) return active
    const controller = new AbortController()
    const stop = () => controller.abort()
    if (signal?.aborted) stop()
    else signal?.addEventListener('abort', stop, { once: true })
    const finished = Promise.resolve().then(() => {
        if (!controller.signal.aborted) return pumpHost(send, controller, preparation, options)
    }).finally(() => {
        stop()
        signal?.removeEventListener('abort', stop)
        pumps.delete(key)
    })
    const host = { stop, finished }
    pumps.set(key, host)
    return host
}

/** A preview has no generation ticket. Its port lives only as long as its initiating page and command. */
export async function serveNativePreview(operation: string, reply: Promise<NativeGenerationPreview>,
    preview: NativePreviewHost): Promise<NativeGenerationPreview> {
    const lost = new AbortController()
    let served = false
    let pending = false
    const exchange = async (request: Parameters<HostSend>[0], close = false) => {
        if (request.answer?.last) pending = false
        const response = await invoke<NativeHostExchange>('native_generation_preview_host_exchange', {
            operation, ...request, holding: request.holding ?? null, answer: request.answer ?? null, close,
        })
        if (response.state === 'call') {
            served = true
            pending = true
        }
        // Normal completion closes the observer after the last answer. Earlier closure loses the call.
        if (response.state === 'cancelled' || (pending && response.state === 'closed')) lost.abort()
        return response
    }
    const host = startPump(JSON.stringify(['preview', operation]), exchange, lost.signal, undefined, { preview })
    const losePage = () => lost.abort()
    window.addEventListener('pagehide', losePage, { once: true })
    void host.finished.catch(error => lost.abort(error))
    try {
        const result = await waitWhileLive(reply, lost.signal)
        if (served && 'unsupported' in result) throw new Error('Native preview refused after preparation started')
        if (pending) throw new Error('Native preview ended before the host answered')
        host.stop()
        // The successful Body is already escaped. Keep it on the page for the normal afterRequest chain.
        if (preview.afterRequest && 'body' in result) {
            for (const replacer of preview.afterRequest) {
                if (!pluginV2.replacerafterRequest.has(replacer)) continue
                lost.signal.throwIfAborted()
                preview.assertCurrent()
                const closeRequestPhase = openGenerationRequestPhase(preview.target)
                try {
                    result.body = await waitWhileLive(Promise.resolve(replacer(result.body, 'model')), lost.signal, preview.assertTarget)
                } finally { await closeRequestPhase() }
                preview.afterHook()
            }
        }
        return result
    } finally {
        host.stop()
        window.removeEventListener('pagehide', losePage)
        await retryNativeGenerationRead(() => exchange({ consumer: documentConsumer(), serve: false, waitMs: 0 }, true)).catch(() => {})
    }
}

/** A standalone request owns its own pump, even when a running Send is waiting on the same plugin. */
export function startNativeAuxHost(requestId: string): NativePluginHost {
    return startPump(JSON.stringify(['aux', requestId]), ({ consumer, serve, holding, answer, waitMs }) =>
        invoke<NativeHostExchange>('native_generation_aux_host_exchange', {
            requestId, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs,
        }), undefined, undefined, { bufferedProviders: true })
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

/**
 * Ends the handlers call of `operation`: `withdraw` unless a handler has received it, which then runs to its answer,
 * and `close` in any case, which ends it lost.
 */
export async function endNativeInputHost(operation: string, end: 'withdraw' | 'close'): Promise<void> {
    await inputHostExchange(operation, { consumer: documentConsumer(), serve: false, waitMs: 0 }, end)
}
