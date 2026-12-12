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
import { captureNativeHost } from '../nativeHostCapture'
import type { requestChatData, requestDataResponse } from './request'
import type { ModelModeExtended } from './shared'

type Buffered = Extract<requestDataResponse, { type: 'success' | 'fail' }>
type Reply = { unsupported: string } | (Buffered & { thrown?: true })

// A raw command string cannot carry isolated UTF-16 surrogates.
const isolatedSurrogate = /[\uD800-\uDFFF]/u

/** Only a pre-dispatch refusal lets the caller try the TypeScript request loop. */
export async function requestNativeAux(
    arg: Parameters<typeof requestChatData>[0], mode: ModelModeExtended, signal: AbortSignal | null,
): Promise<Buffered | undefined> {
    if (!isTauri || !getNativeOllamaGeneration()) return
    if (arg.escape || arg.biasString?.length || arg.pluginDispatch || arg.previewBody || arg.continue
        || arg.imageResponse || arg.useEmotion || arg.rememberToolUsage || arg.extractJson != null
        || arg.PresensePenalty != null || arg.frequencyPenalty != null || arg.staticModel) return
    if (arg.formated.some(message => message.multimodals?.length || isolatedSurrogate.test(message.content)
        || isolatedSurrogate.test(message.name ?? '') || isolatedSurrogate.test(message.memo ?? '')
        || message.attr?.some(value => isolatedSurrogate.test(value))
        || message.thoughts?.some(value => isolatedSurrogate.test(value)))) return

    const aborted = { type: 'fail', result: 'Aborted' } as const
    if (signal?.aborted) return aborted
    let cancelled = false
    let unwatch: (() => void) | undefined
    let requestId: string | undefined
    const cancel = () => {
        if (cancelled) return
        cancelled = true
        if (requestId) void invoke('native_generation_aux_cancel', { requestId }).catch(() => {})
    }
    signal?.addEventListener('abort', cancel, { once: true })
    window.addEventListener('pagehide', cancel, { once: true })
    try {
        const store = getPersistentDataStore()
        if (!store.readRevision) return
        await nativeGenerationHostInit(navigator.userAgent)
        // Rust checks this revision when reading settings. Never flush a queued write held by a running Send.
        const expectedRevision = await store.readRevision()
        if (cancelled) return aborted
        const characterId = getCurrentCharacter()?.chaId
        if (arg.currentChar && (!characterId || arg.currentChar.chaId !== characterId)) return
        const { maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming } = arg
        const liveBans = getDatabase().banCharacterset
        const banCharacterset = Array.isArray(liveBans) ? [...liveBans] : []
        // A script match can retry indefinitely. Stop if the user changes the rules during the request.
        unwatch = toStore(() => {
            const current = getDatabase().banCharacterset ?? []
            return current.length !== banCharacterset.length || banCharacterset.some((set, i) => set !== current[i])
        }).subscribe(changed => { if (changed) cancel() })
        if (cancelled) return aborted
        const request = {
            requestId: crypto.randomUUID(), mode, messages: arg.formated, expectedRevision,
            characterId, conversationId: getCurrentChat()?.id, effectivePresetId: peekEffectivePresetId(getDatabase()),
            options: {
                maxTokens, temperature, bias, noMultiGen, blockPlugins, useStreaming, forceStreaming,
                hasTools: !!(arg.tools?.length || Object.keys(MCPs).length || getModuleMcps().length),
                hasSchema: !!arg.schema, hasCurrentChar: !!arg.currentChar, banCharacterset,
            },
            host: { ...captureNativeHost(), httpErrorPrefix: language.errors.httpError },
        }
        requestId = request.requestId
        const reply = await invoke<Reply>('native_generation_aux_request', { request })
        if (cancelled) return aborted
        if ('unsupported' in reply) return
        if (reply.thrown) throw new Error(reply.result)
        return reply
    } catch (error) {
        if (cancelled) return aborted
        throw error
    } finally {
        unwatch?.()
        signal?.removeEventListener('abort', cancel)
        window.removeEventListener('pagehide', cancel)
    }
}
