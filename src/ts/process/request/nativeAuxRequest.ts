import { Channel, invoke } from '@tauri-apps/api/core'
import isEqual from 'lodash/isEqual'
import { toStore } from 'svelte/store'
import { language } from 'src/lang'
import { getCurrentCharacter, getCurrentChat, getDatabase } from '../../storage/database.svelte'
import { peekEffectivePresetId } from '../../storage/effectiveIdentityState'
import { capturePluginParticipation } from '../../plugins/plugins.svelte'
import { pluginStartupGate } from '../../plugins/pluginStartupGate'
import { waitForPluginStart } from '../../plugins/pluginStartWait'
import { nativeGenerationHostInit, retryNativeEnd } from '../../storage/nativeGeneration'
import { prepareNativePersistenceValue } from '../../storage/nativePersistenceValue'
import { getPersistentDataStore } from '../../storage/persistentDataStoreFactory'
import { newInlayMetadata } from '../files/inlays'
import { serveNativeMcpPage } from '../mcp/nativeMcp'
import { mcpToolsEnabled } from '../mcp/toolUse'
import { getModuleMcps } from '../modules'
import { captureStartedHost, templateMonthNames } from '../nativeHostCapture'
import { startNativeAuxHost } from '../nativePluginHost'
import { bannedReplyText, lostExchangeMessage, unsupportedReplyMessage } from '../nativeRefusalMessage'
import { storeReplyImage, type ReplyImage } from '../nativeReplyImage'
import { selectRequestModel, type requestChatData, type requestDataResponse, type StreamResponseChunk } from './request'
import { getAdditionalParameters, type ModelModeExtended } from './shared'

type Buffered = Extract<requestDataResponse, { type: 'success' | 'fail' | 'multiline' }>
/** A stream the provider finished: its whole text. The text so far went to the progress channel, if there is one. */
type Finished = Buffered | { type: 'streaming', result: string }
/** `images` holds what the reply names and the page did not store during the request. */
type Reply = { unsupported: string } | { stale: true } | Finished & { images?: ReplyImage[] } | { type: 'fail', result: string, thrown: true }

const requestModes: readonly ModelModeExtended[] = ['model', 'submodel', 'memory', 'emotion', 'translate', 'otherAx']

/** How often a request is asked again after a save moved the settings on before it was read. */
const STALE_RETRIES = 3

/**
 * Hands the reply to a caller that takes a stream. It becomes a stream with the first text the provider streams, and a
 * buffered reply stays what it is.
 */
function streamReply(signal: AbortSignal | null, model: string | undefined,
    send: (signal: AbortSignal, onText: (text: string) => void) => Promise<Finished>): Promise<requestDataResponse> {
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
            if (reply.type === 'streaming') {
                if (reply.result) show(reply.result)
                open()
                if (!ended) controller.close()
            } else if (shown === undefined) resolve(reply)
            else throw new Error(String(reply.result))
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

function liveBans(): string[] {
    const bans = getDatabase().banCharacterset
    return Array.isArray(bans) ? [...bans] : []
}

/** Runs one auxiliary request natively. One that the native engine declines fails before any provider is called. */
export async function requestNativeAux(
    arg: Parameters<typeof requestChatData>[0], mode: ModelModeExtended, signal: AbortSignal | null,
    caller?: 'plugin',
): Promise<requestDataResponse> {
    const direct = caller === 'plugin'
    if (!direct && arg.nativeAux !== 'stream') {
        const reply = await sendNativeAux(arg, mode, signal, direct)
        return reply.type === 'streaming' ? finishedStream(reply) : reply
    }
    // Only a plugin provider streams to `runLLMModel`, which names the provider in its reply.
    return streamReply(signal, direct ? selectRequestModel(mode, arg.staticModel) : undefined,
        (stop, onText) => sendNativeAux(arg, mode, stop, direct, onText))
}

async function sendNativeAux(
    arg: Parameters<typeof requestChatData>[0], mode: ModelModeExtended, signal: AbortSignal | null,
    direct: boolean, onText?: (text: string) => void,
): Promise<Finished> {
    const selected = direct ? selectRequestModel(mode, arg.staticModel) : undefined
    const aborted = { type: 'fail', result: 'Aborted' } as const
    if (signal?.aborted) return aborted
    const inlayMetadata = newInlayMetadata()
    let cancelled = false
    let stopped = false
    let hostFailure: { error: unknown } | undefined
    const ended = () => hostFailure && !stopped ? { type: 'fail', result: lostExchangeMessage(hostFailure.error) } as const : aborted
    let unwatch: (() => void) | undefined
    let requestId: string | undefined
    let pluginHost: ReturnType<typeof startNativeAuxHost> | undefined
    const cancel = () => {
        if (cancelled) return
        cancelled = true
        pluginHost?.stop()
        const cancelledId = requestId
        if (cancelledId) void retryNativeEnd(() => invoke('native_generation_aux_cancel', { requestId: cancelledId })).catch(() => {})
    }
    // Ends the request as stopped, even if its exchange failed as well.
    const stop = () => {
        stopped = true
        cancel()
    }
    let sentBans: string[] = []
    let publishing = false
    const publishBans = async () => {
        if (publishing) return
        publishing = true
        try {
            for (let bans = liveBans(); requestId && !cancelled && !isEqual(bans, sentBans); bans = liveBans()) {
                // The request itself can still be on its way.
                if (await invoke<boolean>('native_generation_aux_bans', { requestId, banCharacterset: bans })) sentBans = bans
                else await new Promise(resolve => setTimeout(resolve, 25))
            }
        } catch {
            if (requestId) stop()
        } finally {
            publishing = false
        }
    }
    signal?.addEventListener('abort', stop, { once: true })
    window.addEventListener('pagehide', stop, { once: true })
    try {
        const store = getPersistentDataStore()
        await nativeGenerationHostInit(navigator.userAgent)
        // A plugin that asks for a request does not wait for itself.
        if (!direct) await waitForPluginStart(signal ?? undefined)
        // Rust checks this revision when reading settings. Never flush a queued write held by a running Send.
        const expectedRevision = await store.readRevision()
        if (cancelled) return aborted
        const { maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming } = arg
        if (pluginStartupGate.refuse()) return { type: 'fail', result: language.risuNest.pluginStartup.requestRefused }
        const db = getDatabase()
        let nOverrides: string[] | undefined
        if (direct) {
            for (const [key, value] of getAdditionalParameters(selected)) {
                if (key === 'n' && value) nOverrides = [...(nOverrides ?? []), value]
            }
        }
        // A plugin model answers in this page. `requestChatDataMain` blocks only the models plugins register by ID.
        const pluginModel = direct && (selected === 'custom' || (!arg.blockPlugins && selected.startsWith('pluginmodel:::')))
        const moduleTools = !direct && !arg.risuAccess && (!arg.toolUse || mcpToolsEnabled(db, arg.toolUse)) && getModuleMcps().length > 0
        const characterId = (arg.currentChar ?? getCurrentCharacter())?.chaId
        const conversationId = getCurrentChat()?.id
        const request = {
            // A plugin can name any mode or none. `selected` is already the model of what it named.
            requestId: '', mode: requestModes.includes(mode) ? mode : 'submodel', expectedRevision,
            messages: prepareNativePersistenceValue(arg.formated, 'model request'),
            // A caller can still ask for its character after another one was opened.
            characterId, conversationId,
            effectivePresetId: peekEffectivePresetId(db),
            options: prepareNativePersistenceValue({
                maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming,
                ...(direct && {
                    direct, staticModel: arg.staticModel || undefined, expectedModel: arg.staticModel ? undefined : selected,
                    genTime: db.genTime ?? 1, nOverrides,
                }),
                ...(onText && { acceptStream: true }),
                ...(arg.risuAccess && { risuAccess: true }),
                ...(moduleTools && { mcpTools: true }),
                ...(arg.schema && { schema: arg.schema }),
                hasCurrentChar: !!arg.currentChar, banCharacterset: sentBans,
            }, 'model request'),
            host: { ...captureStartedHost(undefined, direct ? undefined : mode, false, selected),
                ...(pluginModel && { plugins: { ...capturePluginParticipation(undefined, selected), settled: true } }), monthNames: templateMonthNames(), httpErrorPrefix: language.errors.httpError,
                ...(!direct && { bannedText: bannedReplyText(liveBans()) }) },
        }
        const plugins = request.host.plugins
        // runLLMModel calls the provider directly, bypassing requestChatData's replacers and fallback list.
        const needsRequestHooks = !direct && (plugins?.replacerBeforeRequest || plugins?.replacerAfterRequest || plugins?.auxProviders?.length)
        // The app core calls this page only for a request that says it is served.
        const pageServes = !!(arg.risuAccess || moduleTools || plugins?.bodyIntercepters || needsRequestHooks || pluginModel)
        const progress = onText && new Channel<string>(text => { if (!cancelled) onText(text) })
        // Each reply is held against the sets that are excluded when it is in.
        if (!direct) unwatch = toStore(liveBans).subscribe(() => { void publishBans() })
        if (moduleTools) serveNativeMcpPage()
        let reply: Reply
        for (let tries = 0; ; tries++) {
            requestId = request.requestId = crypto.randomUUID()
            request.options.banCharacterset = sentBans = direct ? [] : liveBans()
            if (pageServes) {
                pluginHost = startNativeAuxHost(requestId, {
                    streams: !!onText, beforePlugin: arg.pluginDispatch?.beforePlugin, risuAccess: arg.risuAccess, inlayMetadata,
                    ...(moduleTools && { moduleTools, target: characterId && conversationId ? { characterId, conversationId } : undefined }),
                })
                void pluginHost.finished.catch(error => {
                    if (cancelled) return
                    hostFailure = { error }
                    cancel()
                })
            }
            reply = await invoke<Reply>('native_generation_aux_request', { request: { ...request, pageServes }, ...(progress && { progress }) })
            requestId = undefined
            if (cancelled) return ended()
            if (tries === STALE_RETRIES || !('stale' in reply)) break
            // A save can land between reading the revision and reading the settings. Nothing was sent yet.
            const revision = await store.readRevision()
            if (cancelled) return ended()
            if (revision === request.expectedRevision) break
            pluginHost?.stop()
            request.expectedRevision = revision
        }
        if ('stale' in reply) return { type: 'fail', result: language.risuSaveRevisionConflict }
        if ('unsupported' in reply) {
            if (typeof reply.unsupported === 'string' && reply.unsupported && Object.keys(reply).length === 1) {
                return { type: 'fail', result: unsupportedReplyMessage(reply.unsupported) }
            }
            throw new Error('Invalid auxiliary model response')
        }
        if ('thrown' in reply) throw new Error(reply.result)
        const { images = [], ...answer } = reply
        for (const image of images) await storeReplyImage(image, inlayMetadata)
        if (answer.type === 'multiline' && answer.finishReasons) answer.finishReasons = answer.finishReasons.map(reason => reason ?? undefined)
        return answer
    } catch (error) {
        if (cancelled) return ended()
        if (requestId) cancel()
        throw error
    } finally {
        pluginHost?.stop()
        unwatch?.()
        signal?.removeEventListener('abort', stop)
        window.removeEventListener('pagehide', stop)
    }
}
