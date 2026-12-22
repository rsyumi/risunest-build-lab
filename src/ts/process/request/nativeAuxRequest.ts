import { invoke } from '@tauri-apps/api/core'
import { toStore } from 'svelte/store'
import { language } from 'src/lang'
import { isTauri } from '../../platform'
import { getCurrentCharacter, getCurrentChat, getDatabase } from '../../storage/database.svelte'
import { getNativeOllamaGeneration } from '../../storage/deviceSettings'
import { peekEffectivePresetId } from '../../storage/effectiveIdentityState'
import { nativeGenerationHostInit } from '../../storage/nativeGeneration'
import { getPersistentDataStore } from '../../storage/persistentDataStoreFactory'
import { MCPs } from '../mcp/mcp'
import { getModuleMcps } from '../modules'
import { captureNativeHost, templateMonthNames } from '../nativeHostCapture'
import type { OpenAIChat } from '../index.svelte'
import { startNativeAuxHost } from '../nativePluginHost'
import { selectRequestModel, type requestChatData, type requestDataResponse } from './request'
import { getAdditionalParameters, type ModelModeExtended } from './shared'

type Buffered = Extract<requestDataResponse, { type: 'success' | 'fail' | 'multiline' }>
type Reply = { unsupported: string } | Buffered | { type: 'fail', result: string, thrown: true }

// A raw command string cannot carry isolated UTF-16 surrogates.
const isolatedSurrogate = /[\uD800-\uDFFF]/u

// API v3 accepts arbitrary guest values. Keep messages outside the native text contract on the original path.
function directMessage(message: OpenAIChat): boolean {
    if (!message || !['system', 'user', 'assistant', 'function'].includes(message.role)
        || typeof message.content !== 'string') return false
    return Object.entries(message).every(([key, value]) => {
        switch (key) {
            case 'role': case 'content': return true
            case 'memo': case 'name': return value == null || typeof value === 'string'
            case 'cachePoint': case 'removable': return value == null || typeof value === 'boolean'
            case 'multimodals': return value == null || (Array.isArray(value) && !value.length)
            case 'attr': case 'thoughts': return value == null || (Array.isArray(value) && value.every(item => typeof item === 'string'))
            default: return false
        }
    })
}

/**
 * Answers every request the native route is on for and the native engine declines before a provider is called.
 * `undefined` sends it through the caller's TypeScript route. A `fail` reply here would show each refusal as an error.
 */
function declined(_reason: string): Buffered | undefined {
    return undefined
}

/** The arguments the native request has no field for. */
function unsentArgument(arg: Parameters<typeof requestChatData>[0], direct: boolean): string | undefined {
    if (arg.escape) return 'escape'
    if (arg.biasString?.length) return 'biasString'
    if (arg.pluginDispatch) return 'pluginDispatch'
    if (arg.previewBody) return 'previewBody'
    if (arg.continue) return 'continue'
    if (arg.imageResponse) return 'imageResponse'
    if (arg.useEmotion) return 'useEmotion'
    if (arg.rememberToolUsage) return 'rememberToolUsage'
    if (arg.PresensePenalty != null || arg.frequencyPenalty != null) return 'penalty'
    if (!direct && arg.staticModel) return 'staticModel'
}

/** Returns `undefined` when the caller's TypeScript route has to send the request. */
export async function requestNativeAux(
    arg: Parameters<typeof requestChatData>[0], mode: ModelModeExtended, signal: AbortSignal | null,
    caller?: 'plugin',
): Promise<Buffered | undefined> {
    if (!isTauri || !getNativeOllamaGeneration()) return
    const direct = caller === 'plugin'
    const unsent = unsentArgument(arg, direct)
    if (unsent) return declined(unsent)
    if (direct && !['model', 'submodel', 'memory', 'emotion', 'translate', 'otherAx'].includes(mode)) return declined('mode')
    if (direct && (!Array.isArray(arg.formated) || !arg.formated.every(directMessage))) return declined('messages')
    const selected = direct ? selectRequestModel(mode, arg.staticModel) : undefined
    if (direct && (typeof selected !== 'string' || !selected || isolatedSurrogate.test(selected))) return declined('model')
    const image = !direct && mode === 'translate' && arg.formated.length === 1 && arg.formated[0].role === 'user'
        ? arg.formated[0].multimodals : undefined
    const imageSchema = image?.length === 1 && image[0].type === 'image' && image[0].base64.startsWith('data:image/png;base64,')
        && arg.extractJson === '' ? arg.schema : undefined
    if (arg.extractJson != null && !imageSchema) return declined('extractJson')
    if (!imageSchema && arg.formated.some(message => message.multimodals?.length)) return declined('multimodals')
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
        const db = getDatabase()
        let expectedNOverrides: string[] | undefined
        if (direct) {
            for (const [key, value] of getAdditionalParameters(selected)) {
                if (key !== 'n' || !value) continue
                if (isolatedSurrogate.test(value)) return declined('isolatedSurrogate')
                (expectedNOverrides ??= []).push(value)
            }
        }
        const request = {
            requestId: crypto.randomUUID(), mode, messages: arg.formated, expectedRevision,
            characterId, conversationId: getCurrentChat()?.id, effectivePresetId: peekEffectivePresetId(db),
            options: {
                maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming,
                ...(direct && {
                    direct, staticModel: arg.staticModel || undefined, expectedModel: arg.staticModel ? undefined : selected,
                    expectedGenTime: db.genTime ?? 1, expectedNOverrides,
                }),
                hasTools: !direct && !!(arg.tools?.length || Object.keys(MCPs).length || getModuleMcps().length),
                ...(imageSchema && { schema: imageSchema }),
                hasSchema: !!arg.schema, hasCurrentChar: !!arg.currentChar, banCharacterset,
            },
            host: { ...captureNativeHost(undefined, direct ? undefined : mode), monthNames: templateMonthNames(), httpErrorPrefix: language.errors.httpError },
        }
        requestId = request.requestId
        const plugins = request.host.plugins
        // runLLMModel calls the provider directly, bypassing requestChatData's replacers and fallback list.
        const needsRequestHooks = !direct && (plugins?.replacerBeforeRequest || plugins?.replacerAfterRequest || plugins?.auxProviders?.length)
        if (plugins?.settled && (plugins.bodyIntercepters || needsRequestHooks)) {
            pluginHost = startNativeAuxHost(requestId)
            void pluginHost.finished.catch(cancel)
        }
        const reply = await invoke<Reply>('native_generation_aux_request', { request })
        requestId = undefined
        if (cancelled) return aborted
        if ('unsupported' in reply) {
            if (typeof reply.unsupported === 'string' && reply.unsupported && Object.keys(reply).length === 1) return declined(reply.unsupported)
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
