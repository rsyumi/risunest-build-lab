import { Channel, invoke } from '@tauri-apps/api/core'
import { toStore } from 'svelte/store'
import { language } from 'src/lang'
import { isTauri } from '../../platform'
import { getCurrentCharacter, getCurrentChat, getDatabase } from '../../storage/database.svelte'
import { getNativeOllamaGeneration } from '../../storage/deviceSettings'
import { peekEffectivePresetId } from '../../storage/effectiveIdentityState'
import { capturePluginParticipation } from '../../plugins/plugins.svelte'
import { pluginStartupGate } from '../../plugins/pluginStartupGate'
import { waitForPluginStart } from '../../plugins/pluginStartWait'
import { nativeGenerationHostInit } from '../../storage/nativeGeneration'
import { getPersistentDataStore } from '../../storage/persistentDataStoreFactory'
import { captureStartedHost, selectsImageModel, templateMonthNames } from '../nativeHostCapture'
import type { MultiModal, OpenAIChat } from '../index.svelte'
import { startNativeAuxHost } from '../nativePluginHost'
import { selectRequestModel, type requestChatData, type requestDataResponse, type StreamResponseChunk } from './request'
import { getAdditionalParameters, type ModelModeExtended } from './shared'

type Buffered = Extract<requestDataResponse, { type: 'success' | 'fail' | 'multiline' }>
/** A stream the provider finished: its whole text. The text so far went to the progress channel, if there is one. */
type Finished = Buffered | { type: 'streaming', result: string }
type Reply = { unsupported: string } | { stale: true } | Finished | { type: 'fail', result: string, thrown: true }

const requestModes: readonly ModelModeExtended[] = ['model', 'submodel', 'memory', 'emotion', 'translate', 'otherAx']

/** How often a request is asked again after a save moved the settings on before it was read. */
const STALE_RETRIES = 3

// A raw command string cannot carry isolated UTF-16 surrogates.
const isolatedSurrogate = /[\uD800-\uDFFF]/u

/** Native requests carry the attachments a page already holds. They read no asset and fetch no address. */
function inlineMedia(item: MultiModal): boolean {
    return !!item && ['image', 'audio', 'video'].includes(item.type) && typeof item.base64 === 'string'
        && item.base64.startsWith('data:') && !isolatedSurrogate.test(item.base64)
}

function directMedia(item: MultiModal): boolean {
    return inlineMedia(item) && Object.entries(item).every(([key, value]) => key === 'type' || key === 'base64'
        || ((key === 'width' || key === 'height') && (value == null || Number.isFinite(value))))
}

// API v3 accepts arbitrary guest values. Keep messages outside the native text contract on the original path.
function directMessage(message: OpenAIChat): boolean {
    if (!message || !['system', 'user', 'assistant', 'function'].includes(message.role)
        || typeof message.content !== 'string') return false
    return Object.entries(message).every(([key, value]) => {
        switch (key) {
            case 'role': case 'content': return true
            case 'memo': case 'name': return value == null || typeof value === 'string'
            case 'cachePoint': case 'removable': return value == null || typeof value === 'boolean'
            case 'multimodals': return value == null || (Array.isArray(value) && value.every(directMedia))
            case 'attr': case 'thoughts': return value == null || (Array.isArray(value) && value.every(item => typeof item === 'string'))
            default: return false
        }
    })
}

/**
 * Answers every request the native route is on for and the native engine declines before a provider is called.
 * `undefined` sends it through the caller's TypeScript route. A `fail` reply here would show each refusal as an error.
 */
function declined(_reason: string): Finished | undefined {
    return undefined
}

/** The arguments the native request has no field for. */
function unsentArgument(arg: Parameters<typeof requestChatData>[0], direct: boolean): string | undefined {
    if (arg.escape) return 'escape'
    if (arg.biasString?.length) return 'biasString'
    if (arg.previewBody) return 'previewBody'
    if (arg.continue) return 'continue'
    if (arg.imageResponse) return 'imageResponse'
    if (arg.useEmotion) return 'useEmotion'
    if (arg.rememberToolUsage) return 'rememberToolUsage'
    if (arg.tools?.length && !arg.risuAccess) return 'tools'
    if (arg.PresensePenalty != null || arg.frequencyPenalty != null) return 'penalty'
    if (!direct && arg.staticModel) return 'staticModel'
}

/**
 * Hands the reply to a caller that takes a stream. It becomes a stream with the first text the provider streams, and a
 * buffered reply stays what it is. `undefined` passes through before anything was sent.
 */
function streamReply(signal: AbortSignal | null, model: string | undefined,
    send: (signal: AbortSignal, onText: (text: string) => void) => Promise<Finished | undefined>): Promise<requestDataResponse | undefined> {
    const stop = new AbortController()
    const abort = () => stop.abort(signal?.reason)
    if (signal?.aborted) abort()
    signal?.addEventListener('abort', abort, { once: true })
    let controller: ReadableStreamDefaultController<StreamResponseChunk>
    let ended = false
    const stream = new ReadableStream<StreamResponseChunk>({
        start: opened => { controller = opened },
        cancel: () => {
            ended = true
            stop.abort()
        },
    })
    return new Promise((resolve, reject) => {
        let shown: string | undefined
        const open = () => resolve({ type: 'streaming', result: stream, ...(model && { model }) })
        const show = (text: string) => {
            if (ended || text === shown) return
            open()
            shown = text
            controller.enqueue({ '0': text })
        }
        send(stop.signal, show).then(reply => {
            if (reply?.type === 'streaming') {
                if (reply.result) show(reply.result)
                open()
                if (!ended) controller.close()
            } else if (shown === undefined) resolve(reply)
            else throw new Error(String(reply?.result))
        }).catch(error => {
            if (shown === undefined) reject(error)
            else if (!ended) controller.error(error)
        }).finally(() => {
            ended = true
            signal?.removeEventListener('abort', abort)
        })
    })
}

/** What a caller that takes no stream gets in place of a finished one. Claude answers every batch with a stream. */
function finishedStream({ result, ...reply }: Extract<Finished, { type: 'streaming' }>): requestDataResponse {
    return { ...reply, result: new ReadableStream<StreamResponseChunk>({ start: controller => {
        if (result) controller.enqueue({ '0': result })
        controller.close()
    } }) }
}

/** Returns `undefined` when the caller's TypeScript route has to send the request. */
export async function requestNativeAux(
    arg: Parameters<typeof requestChatData>[0], mode: ModelModeExtended, signal: AbortSignal | null,
    caller?: 'plugin',
): Promise<requestDataResponse | undefined> {
    if (!isTauri || !getNativeOllamaGeneration()) return
    const direct = caller === 'plugin'
    if (!direct && arg.nativeAux !== 'stream') {
        const reply = await sendNativeAux(arg, mode, signal, direct)
        return reply?.type === 'streaming' ? finishedStream(reply) : reply
    }
    // Only a plugin provider streams to `runLLMModel`, which names the provider in its reply.
    return streamReply(signal, direct ? selectRequestModel(mode, arg.staticModel) : undefined,
        (stop, onText) => sendNativeAux(arg, mode, stop, direct, onText))
}

async function sendNativeAux(
    arg: Parameters<typeof requestChatData>[0], mode: ModelModeExtended, signal: AbortSignal | null,
    direct: boolean, onText?: (text: string) => void,
): Promise<Finished | undefined> {
    const unsent = unsentArgument(arg, direct)
    if (unsent) return declined(unsent)
    if (direct && (!Array.isArray(arg.formated) || !arg.formated.every(directMessage))) return declined('messages')
    const selected = direct ? selectRequestModel(mode, arg.staticModel) : undefined
    if (direct && (typeof selected !== 'string' || !selected || isolatedSurrogate.test(selected))) return declined('model')
    const image = !direct && mode === 'translate' && arg.formated.length === 1 && arg.formated[0].role === 'user'
        ? arg.formated[0].multimodals : undefined
    const imageSchema = image?.length === 1 && image[0].type === 'image' && image[0].base64.startsWith('data:image/png;base64,')
        && arg.extractJson === '' ? arg.schema : undefined
    if (arg.extractJson != null && !imageSchema) return declined('extractJson')
    if (arg.schema && !imageSchema) return declined('jsonSchema')
    if (!imageSchema && arg.formated.some(message => message.multimodals?.some(item => !inlineMedia(item)))) return declined('multimodals')
    if ((imageSchema && isolatedSurrogate.test(imageSchema)) || arg.formated.some(message => isolatedSurrogate.test(message.content)
        || isolatedSurrogate.test(message.name ?? '') || isolatedSurrogate.test(message.memo ?? '')
        || message.attr?.some(value => isolatedSurrogate.test(value))
        || message.thoughts?.some(value => isolatedSurrogate.test(value)))) return declined('isolatedSurrogate')

    const aborted = { type: 'fail', result: 'Aborted' } as const
    if (signal?.aborted) return aborted
    let cancelled = false
    let unwatch: (() => void) | undefined
    let requestId: string | undefined
    let pluginHost: ReturnType<typeof startNativeAuxHost> | undefined
    const cancel = () => {
        if (cancelled) return
        cancelled = true
        pluginHost?.stop()
        if (requestId) void invoke('native_generation_aux_cancel', { requestId }).catch(() => {})
    }
    signal?.addEventListener('abort', cancel, { once: true })
    window.addEventListener('pagehide', cancel, { once: true })
    try {
        const store = getPersistentDataStore()
        if (!store.readRevision) return declined('revision')
        await nativeGenerationHostInit(navigator.userAgent)
        // A plugin that asks for a request does not wait for itself.
        if (!direct) await waitForPluginStart(signal ?? undefined)
        // Rust checks this revision when reading settings. Never flush a queued write held by a running Send.
        const expectedRevision = await store.readRevision()
        if (cancelled) return aborted
        const characterId = getCurrentCharacter()?.chaId
        if (arg.currentChar && (!characterId || arg.currentChar.chaId !== characterId)) return declined('currentChar')
        const { maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming } = arg
        const liveBans = direct ? undefined : getDatabase().banCharacterset
        const banCharacterset = Array.isArray(liveBans) ? [...liveBans] : []
        if (!direct) {
            // A script match can retry indefinitely. Stop if the user changes the rules during the request.
            unwatch = toStore(() => {
                const current = getDatabase().banCharacterset ?? []
                return current.length !== banCharacterset.length || banCharacterset.some((set, i) => set !== current[i])
            }).subscribe(changed => { if (changed) cancel() })
        }
        if (cancelled) return aborted
        if (pluginStartupGate.refuse()) return { type: 'fail', result: language.risuNest.pluginStartup.requestRefused }
        const db = getDatabase()
        let nOverrides: string[] | undefined
        if (direct) {
            for (const [key, value] of getAdditionalParameters(selected)) {
                if (key !== 'n' || !value) continue
                if (isolatedSurrogate.test(value)) return declined('isolatedSurrogate')
                nOverrides = [...(nOverrides ?? []), value]
            }
        }
        // A plugin model answers in this page. `requestChatDataMain` blocks only the models plugins register by ID.
        const pluginModel = direct && (selected === 'custom' || (!arg.blockPlugins && selected.startsWith('pluginmodel:::')))
        const storesImages = selectsImageModel(selected, db)
        const request = {
            // A plugin can name any mode or none. `selected` is already the model of what it named.
            requestId: '', mode: requestModes.includes(mode) ? mode : 'submodel', messages: arg.formated, expectedRevision,
            characterId, conversationId: getCurrentChat()?.id, effectivePresetId: peekEffectivePresetId(db),
            options: {
                maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming,
                ...(direct && {
                    direct, staticModel: arg.staticModel || undefined, expectedModel: arg.staticModel ? undefined : selected,
                    genTime: db.genTime ?? 1, nOverrides,
                }),
                ...(onText && { acceptStream: true }),
                // A nested call is never offered the tools of the conversation's MCP modules.
                ...(arg.risuAccess && { risuAccess: true }),
                ...(storesImages && { storesImages }),
                ...(imageSchema && { schema: imageSchema }),
                hasCurrentChar: !!arg.currentChar, banCharacterset,
            },
            host: { ...captureStartedHost(undefined, direct ? undefined : mode, false, selected),
                ...(pluginModel && { plugins: { ...capturePluginParticipation(undefined, selected), settled: true } }), monthNames: templateMonthNames(), httpErrorPrefix: language.errors.httpError },
        }
        const plugins = request.host.plugins
        // runLLMModel calls the provider directly, bypassing requestChatData's replacers and fallback list.
        const needsRequestHooks = !direct && (plugins?.replacerBeforeRequest || plugins?.replacerAfterRequest || plugins?.auxProviders?.length)
        const needsHost = arg.risuAccess || storesImages || plugins?.bodyIntercepters || needsRequestHooks || pluginModel
        const progress = onText && new Channel<string>(text => { if (!cancelled) onText(text) })
        let reply: Reply
        for (let tries = 0; ; tries++) {
            requestId = request.requestId = crypto.randomUUID()
            if (needsHost) {
                pluginHost = startNativeAuxHost(requestId, {
                    streams: !!onText, beforePlugin: arg.pluginDispatch?.beforePlugin, risuAccess: arg.risuAccess,
                })
                void pluginHost.finished.catch(cancel)
            }
            reply = await invoke<Reply>('native_generation_aux_request', { request, ...(progress && { progress }) })
            requestId = undefined
            if (cancelled) return aborted
            if (tries === STALE_RETRIES || !('stale' in reply)) break
            // A save can land between reading the revision and reading the settings. Nothing was sent yet.
            const revision = await store.readRevision()
            if (cancelled) return aborted
            if (revision === request.expectedRevision) break
            pluginHost?.stop()
            request.expectedRevision = revision
        }
        if ('stale' in reply) return { type: 'fail', result: language.risuSaveRevisionConflict }
        if ('unsupported' in reply) {
            if (typeof reply.unsupported === 'string' && reply.unsupported && Object.keys(reply).length === 1) {
                // A request past the size limits ends here instead of going out on the other route.
                if (reply.unsupported.startsWith('limit:')) return { type: 'fail', result: language.risuNest.nativeGeneration.unsupported }
                return declined(reply.unsupported)
            }
            throw new Error('Invalid auxiliary model response')
        }
        if ('thrown' in reply) throw new Error(reply.result)
        return reply
    } catch (error) {
        if (cancelled) return aborted
        if (requestId) cancel()
        throw error
    } finally {
        pluginHost?.stop()
        unwatch?.()
        signal?.removeEventListener('abort', cancel)
        window.removeEventListener('pagehide', cancel)
    }
}
