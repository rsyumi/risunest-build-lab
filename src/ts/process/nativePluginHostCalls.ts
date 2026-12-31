import { get } from 'svelte/store'
import { Buffer } from 'buffer'
import { language } from 'src/lang'
import { alertConfirm, alertError, alertInput, alertNormal, alertSelect } from '../alert'
import { pluginV2, type EditFunction } from '../plugins/plugins.svelte'
import { localModels, type LocalModel } from './memory/localModels'
import { getDatabase } from '../storage/database.svelte'
import type { GeneratingConversation } from '../storage/persistentDataStore'
import { openNativeOutputRead } from './generationRequestPhase'
import { bodyIntercepterStore, selectedCharID } from '../stores.svelte'
import { findCharacterById } from './scriptCharacterLookup'
import { runLocalChat } from './nativeLocalChat'
import { readPluginError } from './request/pluginError'
import {
    nativeGenerationProof, retryNativeGenerationRead, type NativeGenerationDecimal, type NativeGenerationTicket,
    type NativeHostCall, type NativeHostExchange,
} from '../storage/nativeGeneration'
import {
    ANSWER_BYTES, DIAGNOSTIC_UNITS, documentConsumer, safeEnd, failureAnswer, encodeAnswer, waitWhileLive,
    replacerAnswer, textReplacerAnswer, type Exchange,
} from './nativePluginHostWire'
import { storeReplyImage } from './nativeReplyImage'
import type { PluginGeneration, ProviderLogContext } from '../network/generationRequests'
import type { NativePreviewHost } from './nativePluginHostPreview'

const EMBEDDING_MAX_ROWS = 64
const EMBEDDING_MAX_DIMENSIONS = 16_384
const MAX_INFERENCE_INPUT_UNITS = 9 * 1024 * 1024

export interface NativeInferencePreparation {
    localEmbedding: true | undefined
    localSummary: true | undefined
    assertCurrent(): void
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

async function invokeOutputHandler(handler: EditFunction, text: string) {
    return handler(text)
}

// One call site's chain of script handlers, with `processScriptFull`'s nullish rule. A chain that ends with something
// other than text answers a non-text value, which the native runner rejects.
async function runScripts(call: Extract<NativeHostCall, { kind: 'script' }>, signal: AbortSignal, options: NativePluginHostOptions,
    holding: NativeGenerationDecimal): Promise<string> {
    const handlers = pluginV2[call.mode]
    if (handlers.size === 0) return '{"ok":true}'
    const { preview, ticket, requestPatch } = options
    const transient = ticket && !preview && !call.preparing && call.mode === 'editoutput' ? call.transient : undefined
    const row = transient && {
        index: transient.index,
        ...(transient.replaceTail && { replaceTail: transient.replaceTail }),
        message: { role: 'char' as const, data: transient.data, chatId: transient.chatId, time: transient.time, saying: transient.saying },
    }
    const patch = row && ticket && requestPatch ? {
        ticket, consumer: documentConsumer(), holding,
        characterId: requestPatch.characterId, conversationId: requestPatch.conversationId,
        assertCurrent() {
            signal.throwIfAborted()
            requestPatch.assertCurrent()
        },
    } : undefined
    let data: unknown = call.text
    try {
        for (const handler of preview?.editProcess ?? handlers) {
            if (preview && !handlers.has(handler)) continue
            preview?.assertTarget()
            signal.throwIfAborted()
            const { outputTarget } = options
            const close = row && openNativeOutputRead(outputTarget, handler, row, signal,
                () => !!outputTarget && options.outputTarget === outputTarget && outputTarget.isCurrent(row.message.chatId, row.replaceTail),
                patch, requestPatch?.assertProjected)
            // Stop releases this script chain, but only the guest's own settlement releases its parser scope.
            const result = close
                ? await waitWhileLive(invokeOutputHandler(handler, data as string).finally(close), signal)
                : await handler(data as string)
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

function* previewIntercepters(preview: NativePreviewHost) {
    for (const { interceptor, callback } of preview.preparing?.intercepters ?? []) {
        if (!bodyIntercepterStore.includes(interceptor) || interceptor.callback !== callback) continue
        preview.assertTarget()
        yield interceptor
    }
}

/** The interceptor loop of `globalFetch` and `fetchNative`: a falsy result keeps the body and a throw is logged. */
export async function runBodyIntercepters(label: string, body: unknown, signal?: AbortSignal, toolRound = false,
    intercepters: Iterable<(typeof bodyIntercepterStore)[number]> = bodyIntercepterStore): Promise<string> {
    if (bodyIntercepterStore.length === 0) return '{"ok":true}'
    if (label === 'meta_gemini' || label === 'meta_gemini_stream') {
        // Gemini hands every interceptor the same response metadata, with all three fields, and ignores what they return.
        const { usageMetadata, modelStatus, promptFeedback } = body as Record<string, unknown>
        const value = label === 'meta_gemini' ? { usageMetadata, modelStatus, promptFeedback } : body
        for (const interceptor of intercepters) {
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
    for (const interceptor of intercepters) {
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
export async function runDialog(call: Extract<NativeHostCall, { kind: 'dialog' }>): Promise<string> {
    try {
        switch (call.type) {
            case 'normal':
                alertNormal(call.msg as string)
                return '{"ok":true}'
            case 'error':
                alertError(call.msg as string)
                return '{"ok":true}'
            case 'speak': {
                const { sayTTS } = await import('./tts')
                await sayTTS(null, call.msg as string)
                return '{"ok":true}'
            }
            case 'input': return replacerAnswer(await alertInput(call.msg as string, undefined, call.default as string | undefined))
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

type ImageCall = Extract<NativeHostCall, { kind: 'image' }>
type AvatarCall = Extract<NativeHostCall, { kind: 'luaAvatar' }>

async function runLuaAvatar(call: AvatarCall, signal: AbortSignal, options: NativePluginHostOptions): Promise<string> {
    const target = options.avatarTarget
    if ((!options.ticket && !call.preparing) || !target || target.characterId !== call.characterId
        || (call.avatar !== 'character' && call.avatar !== 'persona')) throw new Error('Invalid native avatar request')
    const preparing = !!call.preparing
    let ownsOutput: (() => boolean) | undefined
    const assertCurrent = () => {
        signal.throwIfAborted()
        if (!preparing) options.callStop?.throwIfAborted()
        if (options.avatarTarget !== target || (ownsOutput && !ownsOutput())) throw new Error('Lost native avatar owner')
        target.assertCurrent(preparing)
    }
    assertCurrent()
    if (!preparing) {
        if (!options.beforeNextChoice) throw new Error('Missing native avatar checkpoint')
        ownsOutput = await options.beforeNextChoice(undefined, signal, true)
        assertCurrent()
    }
    try {
        const { readImage } = await import('../globalApi.svelte')
        const { writeInlayImage } = await import('./files/inlays')
        const { getUserIcon } = await import('../util')
        assertCurrent()
        // The character belongs to the invocation. The persona follows the live selection.
        const name = call.avatar === 'persona' ? getUserIcon()
            : findCharacterById(getDatabase().characters, call.characterId, get(selectedCharID))?.image
        if (!name) return replacerAnswer('')
        const data = await readImage(name)
        assertCurrent()
        const id = await writeInlayImage(new Image(), { name, id: name, data, signal, assertCurrent })
        assertCurrent()
        return replacerAnswer(`{{inlayed::${id}}}`)
    } catch {
        assertCurrent()
        return replacerAnswer('')
    }
}

export async function runImage(call: ImageCall, signal: AbortSignal, ownsOutput?: () => boolean): Promise<string | undefined> {
    try {
        const { generateAIImage } = await import('./stableDiff')
        const { newInlayMetadata, writeInlayImage, removeInlayAsset } = await import('./files/inlays')
        signal.throwIfAborted()
        if (ownsOutput && !ownsOutput()) return
        const { name, ...characterOptions } = call.options ?? {}
        const options = call.orientation || call.options
            ? { ...(call.orientation && { orientation: call.orientation }), ...characterOptions } : undefined
        const metadata = newInlayMetadata()
        const generated = await generateAIImage(call.prompt, call.character, call.negative, 'inlay', options, signal)
        signal.throwIfAborted()
        if (!generated) return replacerAnswer(call.v2 ? 'null' : 'Error: Image generation failed')
        const image = new Image()
        image.src = generated
        const id = await writeInlayImage(image, { ...(name && { name }), signal, metadata })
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

export type ProviderCall = Extract<NativeHostCall, { kind: 'provider' }>
export type ProviderUnit = ({ kind: 'open' | 'end' } | { kind: 'success' | 'delta' | 'error'; value: string }
    | { kind: 'fail'; value: string; noRetry?: true }) & { provider?: PluginGeneration }

async function* providerAnswers(call: ProviderCall, signal: AbortSignal, buffered: boolean,
    options?: NativePluginHostOptions, preview?: NativePreviewHost): AsyncGenerator<ProviderUnit> {
    if (!call.generationId) return yield* readProvider(call, signal, buffered, options, preview)
    const log: ProviderLogContext = { generationId: call.generationId }
    for await (const unit of readProvider(call, signal, buffered, options, preview, log)) {
        // The plugin is known once it answers, and it can name its model until a stream ends.
        yield log.provider && unit.kind !== 'delta' && unit.kind !== 'error' ? { ...unit, provider: { ...log.provider } } : unit
    }
}

async function* readProvider(call: ProviderCall, signal: AbortSignal, buffered: boolean,
    options?: NativePluginHostOptions, preview?: NativePreviewHost, log?: ProviderLogContext): AsyncGenerator<ProviderUnit> {
    const primary = !call.preparing && !preview ? options : undefined
    // A request after the stored reply fails like the reply's own when its provider was replaced.
    const pins = call.followUp ? primary?.preparingProviders : primary?.providerPins
    const provider = preview ? preview.preparing?.providers.get(call.name)
        : call.preparing ? options?.preparingProviders?.get(call.name) : pluginV2.providers.get(call.name)
    // A V3 permission prompt can outlive the registration or the preview that requested it.
    let admitting = false
    const checkProvider = (call.preparing || preview) && call.argument !== null ? () => {
        admitting = true
        preview?.assertTarget()
        if (!provider || pluginV2.providers.get(call.name) !== provider) {
            throw new Error(preview ? 'Native preview provider changed' : 'Native preparation provider changed')
        }
        admitting = false
    } : undefined
    checkProvider?.()
    if (!provider || call.argument === null || (pins && pins.get(call.name) !== provider)) {
        yield { kind: 'fail', value: language.pluginProviderNotFound }
        return
    }
    let replaced = false
    const admit = checkProvider ? async () => checkProvider() : primary ? async () => {
        if (pluginV2.providers.get(call.name) !== provider) {
            replaced = true
            throw new Error('Native provider changed')
        }
    } : undefined
    let reader: ReadableStreamDefaultReader<string>
    try {
        const result = await provider(call.argument, signal, admit, log)
        if (signal.aborted) {
            if (result?.content instanceof ReadableStream) void result.content.cancel(signal.reason).catch(() => {})
            return
        }
        // Permission denial or unload can end the wrapper before it asks for admission.
        if (!result?.success) checkProvider?.()
        if (!result) {
            yield { kind: 'fail', value: language.errors.unknownModel }
            return
        }
        const { content } = result
        if (!result.success) {
            const value = content instanceof ReadableStream
                ? await readPluginError(content, signal) : content
            yield result.noRetry === true ? { kind: 'fail', value, noRetry: true } : { kind: 'fail', value }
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
        if (replaced) {
            yield { kind: 'fail', value: language.pluginProviderNotFound }
            return
        }
        if (admitting) throw error
        checkProvider?.()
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

/** A preview must settle plugin saves and check its target before sending even the first unit, so it reads a stream to its end. */
export async function previewProviderAnswers(call: ProviderCall, signal: AbortSignal, preview: NativePreviewHost): Promise<ProviderUnit[]> {
    const units: ProviderUnit[] = []
    for await (const unit of providerAnswers(call, signal, !call.collectStream, undefined, preview)) units.push(unit)
    signal.throwIfAborted()
    return units
}

export async function serveProvider(id: NativeGenerationDecimal, call: ProviderCall, signal: AbortSignal, exchange: Exchange,
    buffered: boolean, options?: NativePluginHostOptions,
    units: Iterable<ProviderUnit> | AsyncIterable<ProviderUnit> = providerAnswers(call, signal, buffered, options)): Promise<NativeHostExchange> {
    const onReply = !call.preparing && !call.followUp ? options?.onProviderStart?.() : undefined
    let index = 0
    for await (const unit of units) {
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

export function isMediaRead(call: NativeHostCall): call is MediaRead {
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

async function storeInlay(call: Extract<NativeHostCall, { kind: 'storeInlay' }>, signal: AbortSignal,
    metadata: Record<string, unknown>): Promise<string> {
    try {
        await storeReplyImage(call, metadata, signal)
        return '{"ok":true}'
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

export type MCPCall = Extract<NativeHostCall, { kind: 'mcp' }>

export function runPluginCall(call: Exclude<NativeHostCall, ProviderCall | ImageCall | MCPCall>, signal: AbortSignal, options: NativePluginHostOptions,
    holding: NativeGenerationDecimal): Promise<string> {
    const { preview } = options
    const hooks = call.preparing ? preview?.preparing : preview
    if (call.kind === 'igpPrimary') {
        if (!options.igpPrimary) throw new Error('IGP reply belongs to the initiating Send')
        return options.igpPrimary(call.messageId, call.outputHash, signal).then(() => '{"ok":true}')
    }
    if (call.kind === 'inlayPublished') return adoptInlay(options.ticket, signal)
    if (call.kind === 'luaAvatar') return runLuaAvatar(call, signal, options)
    if (isMediaRead(call)) return runMediaRead(call, signal)
    if (call.kind === 'storeInlay') return storeInlay(call, signal, options.inlayMetadata)
    if (call.kind === 'embed') return runEmbeddingCall(call, signal)
    if (call.kind === 'localSummary') throw new Error('Unexpected summary on the native plugin host')
    if (call.kind === 'script') return runScripts(call, signal, options, holding)
    if (call.kind === 'bodyIntercepter' || call.kind === 'toolRoundIntercepter') {
        return runBodyIntercepters(call.label, call.body, signal, call.kind === 'toolRoundIntercepter',
            preview && previewIntercepters(preview))
    }
    if (call.kind === 'dialog') return runDialog(call)
    if (call.kind === 'previewBody') {
        if (!preview) throw new Error('Unexpected native preview call')
        return preview.checkBody(call, signal).then(replacerAnswer)
    }
    return call.kind === 'replacerBeforeRequest'
        ? runReplacers(pluginV2.replacerbeforeRequest, call.messages, call.mode, signal, replacerAnswer, hooks?.beforeRequest, preview?.assertTarget)
        : runReplacers(pluginV2.replacerafterRequest, call.text, call.mode, signal, textReplacerAnswer, hooks?.afterRequest, preview?.assertTarget)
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

function validSummaryCall(call: Extract<NativeHostCall, { kind: 'localSummary' }>): boolean {
    if (!('messages' in call)) {
        return call.finishOnStop === true && typeof call.text === 'string' && call.text.length <= MAX_INFERENCE_INPUT_UNITS
    }
    let units = 0
    return call.finishOnStop === undefined && typeof call.model === 'string' && Array.isArray(call.messages)
        && call.messages.every(({ role, content }) => typeof role === 'string' && typeof content === 'string'
            && (units += content.length) <= MAX_INFERENCE_INPUT_UNITS)
}

export async function runInferenceCall(call: NativeHostCall, signal: AbortSignal,
    preparation: NativeInferencePreparation | NativePreviewHost): Promise<string> {
    if (call.kind === 'localSummary') {
        if (!preparation.localSummary || !validSummaryCall(call)) throw new Error('Invalid native preparation summary call')
        try {
            let value: string
            if ('messages' in call) value = await runLocalChat(preparation, call.messages, call.model, signal) ?? ''
            else {
                const { runSummarizer } = await import('./transformers')
                preparation.assertCurrent()
                signal.throwIfAborted()
                value = await runSummarizer(call.text)
            }
            signal.throwIfAborted()
            preparation.assertCurrent()
            if (typeof value !== 'string' || value.length > ANSWER_BYTES) throw new Error('Invalid local summary')
            return JSON.stringify({ ok: true, value })
        } catch (error) {
            signal.throwIfAborted()
            preparation.assertCurrent()
            return failureAnswer(String(error))
        }
    }
    if ('localMiniLM' in preparation ? !preparation.localMiniLM : !preparation.localEmbedding) {
        throw new Error('Invalid native preparation embedding call')
    }
    return runEmbeddingCall(call, signal, preparation)
}

async function runEmbeddingCall(call: NativeHostCall, signal: AbortSignal, preparation?: { assertCurrent(): void }): Promise<string> {
    let units = 0
    if (call.kind !== 'embed' || typeof call.model !== 'string' || !Object.hasOwn(localModels.models, call.model) || !Array.isArray(call.texts)
        || !call.texts.length || call.texts.length > EMBEDDING_MAX_ROWS
        || !call.texts.every(text => typeof text === 'string' && (units += text.length) <= MAX_INFERENCE_INPUT_UNITS)) {
        throw new Error('Invalid native preparation embedding call')
    }
    try {
        const { runEmbedding } = await import('./transformers')
        preparation?.assertCurrent()
        signal.throwIfAborted()
        const device = localModels.gpuModels.includes(call.model) ? 'webgpu' : 'wasm'
        const vectors = await runEmbedding(call.texts, localModels.models[call.model], device, signal)
        signal.throwIfAborted()
        preparation?.assertCurrent()
        return embeddingAnswer(call.model, vectors, call.texts.length)
    } catch (error) {
        signal.throwIfAborted()
        preparation?.assertCurrent()
        return failureAnswer(error instanceof Error ? error.message : preparation ? String(error) : 'Unknown error occurred')
    }
}

export function previewHook(preview: NativePreviewHost, call: NativeHostCall): boolean {
    if (call.preparing) {
        const { preparing } = preview
        if (!preparing) return false
        if (call.kind === 'replacerBeforeRequest') return !!preparing.beforeRequest
        if (call.kind === 'replacerAfterRequest') return !!preparing.afterRequest
        if (call.kind === 'bodyIntercepter' || call.kind === 'toolRoundIntercepter') return !!preparing.intercepters
        if (call.kind !== 'provider' || !preparing.providers.has(call.name)) return false
        const provider = preparing.providers.get(call.name)
        return provider ? call.argument !== null && provider === pluginV2.providers.get(call.name) : call.argument === null
    }
    if (call.kind === 'script') return !!preview.editProcess && call.mode === 'editprocess'
    if (call.kind === 'previewBody') return !!preview.afterRequest && !call.preparing
    return call.kind === 'replacerBeforeRequest' && !!preview.beforeRequest && call.mode === 'model'
}

/** The page calls of a start trigger and the listing of page tools. The request that a preview shows never runs a tool. */
export function previewPageCall(call: NativeHostCall): boolean {
    if (call.kind === 'mcp') return call.action !== 'call' || !!call.preparing
    // Native marks no dialog as `preparing`.
    return call.kind === 'dialog'
        || !!call.preparing && (call.kind === 'image' || call.kind === 'luaAvatar' || call.kind === 'storeInlay')
}

export type PreviewBodyCall = Extract<NativeHostCall, { kind: 'previewBody' }>

export interface NativePluginHostOptions {
    ticket?: NativeGenerationTicket
    providerPins?: typeof pluginV2.providers
    /** Resolve the main provider response type before forwarding its first answer. */
    onProviderStart?(): (streaming: boolean) => void
    /** The conversation whose MCP entries this page serves. Only the page that initiated Send may serve them. */
    target?: Readonly<{ characterId: string; conversationId: string }>
    pageLost?: boolean
    igpPrimary?(messageId: string, outputHash: string, signal: AbortSignal): Promise<void>
    preview?: NativePreviewHost & { checkBody(call: PreviewBodyCall, signal: AbortSignal): Promise<boolean> }
    /** Settles once the page has adopted the preparation commit. */
    requestPhase?: Promise<void>
    requestPatch?: GeneratingConversation & { assertCurrent(): void; assertProjected(): void }
    outputTarget?: GeneratingConversation & { isCurrent(messageId: string, replaceTail?: true): boolean }
    avatarTarget?: { characterId: string; assertCurrent(preparing: boolean): void }
    /** The wrappers of `preparing` and `followUp` calls. */
    preparingProviders?: typeof pluginV2.providers
    bufferedProviders?: true
    /** Serves the tools of `internal:risuai` to a request that no conversation owns. */
    risuAccess?: boolean
    /** Serves the tools of the modules to a request of the page, whose `target` is missing without an open conversation. */
    moduleTools?: boolean
    /** Runs before each call into plugin code. A rejection ends the host. */
    beforePlugin?(): Promise<void>
    /** Adopt buffered Lua edits or a preceding choice and return a live ownership check for the handler. */
    beforeNextChoice?(text: string | undefined, signal: AbortSignal, listenerCommitted: boolean): Promise<() => boolean>
    /** Stop cancellable embeddings, initial tool discovery and output images while a tool round or Start can finish. */
    callStop?: AbortSignal
    /** A pending input call may outlive the selection that started it. */
    inputStopped?: () => boolean
    /** Files the images of replies. The default names the chat that is open when the host starts. */
    inlayMetadata?: Record<string, unknown>
}
