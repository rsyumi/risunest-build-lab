import type { LocalModel } from '../process/memory/localModels'
import { Channel, invoke } from '@tauri-apps/api/core'
import { jsonByteLength, MAX_NATIVE_REQUEST_BYTES, PayloadTooLargeError, prepareNativePersistenceValue } from './nativePersistenceValue'
import { RevisionConflictError, type WorkingSetCommit } from './persistentDataStore'
import { language } from '../../lang'
import { pluginRequestTooLargeMessage } from '../process/nativeRefusalMessage'
import { isTauri } from '../platform'
import { rendererDocument } from './rendererDocument'
import type { OpenAIChat } from '../process/index.svelte'
import type { NAICharacterPrompt } from '../process/naiCharacterPrompts'
import type { LLMModel } from '../model/types'
import type { MessageGenerationInfo, PromptTokenBreakdown } from './database.svelte'
import type { PluginV2ProviderArgument } from '../plugins/plugins.svelte'
import type { PluginGeneration } from '../network/generationRequests'
import {
    NativeGenerationUnknownTicketError, type NativeGenerationCancelOptions, type NativeGenerationPort, type NativeGenerationRouteStatus,
    type StalledNativeSend,
} from './nativeGenerationPort'

/** An unsigned 64-bit value as decimal text, so it never passes through a JS number. */
export type NativeGenerationDecimal = string

export interface NativeGenerationTicket {
    epoch: NativeGenerationDecimal
    sequence: NativeGenerationDecimal
}

export interface NativeGenerationFinishRerollRequest {
    ticket: NativeGenerationTicket
    action: 'commit' | 'release' | 'recover'
}

export type NativeGenerationFinishRerollResult =
    | { kind: 'pending' }
    | { kind: 'released' }
    /** The page's own answer for a send that native could not settle. The candidate stays as it is until native does. */
    | { kind: 'stalled' }
    | { kind: 'projected'; revision: number; characterId: string; conversationId: string; affectedUnitKeys: string[] }
    | { kind: 'retained'; revision: number; characterId: string; conversationId: string; affectedUnitKeys: string[] }

export type NativeGenerationPhase =
    | 'reserved' | 'running' | 'completed' | 'cancelled' | 'stale' | 'interrupted' | 'failed'

export type NativeGenerationCancelReason = 'user' | 'edit' | 'plugin' | 'authority' | 'lifecycle'

export type NativeSendIntent =
    | { kind: 'ordinary' }
    | { kind: 'continue'; usedContinueTokens?: number; parentTicket?: NativeGenerationTicket }

export interface NativeGenerationReserveRequest {
    characterId: string
    conversationId: string
    expectedRevision: number
    libraryIdentity: string
    bindingAuthority: NativeGenerationDecimal
    effectivePresetId: string
    intent: NativeSendIntent
    historyWindow?: { multiplier: number }
    /** WebView state sampled at reservation. */
    host?: NativeGenerationHost
}

export interface NativeGenerationHost {
    cbs?: {
        screenWidth: number
        screenHeight: number
        appVersion: string
        language: string
        browserLanguage: string
        triggerId?: string
        /** `toLocaleTimeString()` and `toLocaleDateString()`; a format these parts cannot express is left out. */
        localeFormats?: { time?: NativeLocaleFormat; date?: NativeLocaleFormat }
    }
    /** The offsets `Date`'s local getters add: each `[start, offset]` holds from its start until the next, in milliseconds, up to `end`. */
    timeZone: { transitions: [number, number][]; end: number }
    /** Localized names for Jinja's %b and %B, January first. */
    monthNames?: { short: string[]; long: string[] }
    /** Whether this start excludes regex, so a script run takes only the character's scripts. */
    regexExcluded: boolean
    hanuraiContextLimitError?: string
    httpErrorPrefix?: string
    plugins?: NativePluginParticipation
    /** Selected models only the running list decides. `live` is the record it holds, absent for an id it does not hold. */
    models?: { id: string; live?: Pick<LLMModel, 'name' | 'shortName' | 'internalID' | 'provider' | 'format' | 'flags' | 'parameters' | 'tokenizer'> }[]
    /** Whole conversation count only when the selected window can use summary-aware history. */
    summaryAwareTotal?: number
    /** V3 sendChat prevents recursive pluginmodel requests, including fallbacks. */
    blockPlugins?: boolean
    localMiniLM?: true
    localDistilBart?: true
    /** The page serves local embeddings for emotion classification after adoption. */
    emotionMiniLM?: true
    /** The initiating page can display the image requested for an adopted reply. */
    imageView?: true
    /** The page serves media reads, and trigger calls during a Send. */
    pageCalls?: true
    lowSpec?: true
}

type NativeLocaleNumber<Field extends string> = { [Key in Field]: { twoDigit: boolean } }

export interface NativeLocaleFormat {
    parts: ('year' | 'hour' | 'dayPeriod' | { literal: string } | NativeLocaleNumber<'month'> | NativeLocaleNumber<'day'>
        | NativeLocaleNumber<'minute'> | NativeLocaleNumber<'second'>)[]
    /** The texts of each local hour. */
    hours?: string[]
    dayPeriods?: string[]
}

interface NativeProviderReference {
    name: string
    registered: boolean
    model?: Pick<LLMModel, 'id' | 'flags'>
}

interface NativeProviderCapture extends NativeProviderReference {
    model?: LLMModel
}

export interface NativePluginParticipation {
    settled: boolean
    editProcess: number
    editOutput: number
    replacerBeforeRequest: number
    replacerAfterRequest: number
    chatOutput: number
    bodyIntercepters: number
    /** The `plugin:` MCP identifiers plugins registered, omitted when there are none. */
    mcpIds?: string[]
    provider?: NativeProviderCapture & { tokenizer?: string }
    requestProvider?: NativeProviderCapture
    fallbackProviders?: NativeProviderReference[]
    auxProviders?: NativeProviderReference[]
    scriptProviders?: NativeProviderReference[]
    viewProviders?: NativeProviderReference[]
    /** Every registered provider with a tokenizer option, omitted when there are none. */
    tokenizers?: (NativeProviderReference & { tokenizer?: string })[]
}

/**
 * Triggers and summaries can invoke the same request callbacks as the main response, before adoption (`preparing`).
 * So can the requests that follow a stored reply (`followUp`).
 */
export type NativeHostCall = { preparing?: true; followUp?: true } & (
    | { kind: 'mcp'; entry: string; action: 'initialize' | 'list'; finishOnStop?: true }
    | { kind: 'mcp'; entry: string; action: 'call'; name: string; arguments: unknown }
    | { kind: 'provider'; name: string; collectStream?: boolean
        /** The generation ID of the reply that the provider answers. */
        generationId?: string
        argument: (PluginV2ProviderArgument & { bias: number[] }) | null }
    | { kind: 'igpPrimary'; messageId: string; outputHash: string }
    | { kind: 'replacerBeforeRequest'; mainRequest?: true; mode: string; messages: OpenAIChat[] }
    | { kind: 'replacerAfterRequest'; mainRequest?: true; mode: string; text: string }
    | { kind: 'previewBody'; body: string; processEmotions?: string[] }
    | { kind: 'localSummary'; text: string; finishOnStop: true }
    | { kind: 'localSummary'; model: string; messages: { role: string; content: string }[]; finishOnStop?: undefined }
    | { kind: 'embed'; model: LocalModel; texts: string[]; finishOnStop?: true }
    | { kind: 'script'; mode: 'editprocess' | 'editoutput' | 'editinput'; text: string; processedChoice?: string; listenerCommitted?: true
        transient?: { index: number; replaceTail?: true; chatId: string; saying: string; time: number; data: string } }
    | { kind: 'bodyIntercepter'; label: string; body: unknown }
    | { kind: 'toolRoundIntercepter'; label: string; body: unknown }
    | { kind: 'inlayImage' | 'inlayCaption'; key: string }
    | { kind: 'inlayPublished' }
    | { kind: 'luaAvatar'; avatar: 'character' | 'persona'; characterId: string }
    | { kind: 'assetImage'; path: string }
    | { kind: 'storeInlay'; key: string; data: string }
    | { kind: 'image'; prompt: string; negative: string; orientation?: 'portrait' | 'landscape'; v2: boolean
        options?: { characters?: NAICharacterPrompt[]; use_coords?: boolean; name?: string }
        character: { chaId: string; image?: string } }
    | { kind: 'dialog'; type: 'normal' | 'error' | 'speak'; msg: unknown }
    | { kind: 'dialog'; type: 'input'; msg: unknown; default?: unknown; deferred?: true }
    | { kind: 'dialog'; type: 'confirm'; msg: unknown; deferred?: true }
    | { kind: 'dialog'; type: 'select'; msg: unknown[]; display?: unknown; deferred?: true }
)

export interface NativeHostAnswerPart {
    /** A stream unit ends on last, but the provider call remains held for the next unit. */
    chunk?: true
    /** A Lua question is queued. Its answer follows separately under the same id. */
    opened?: true
    /** This document can no longer answer its Lua question. */
    abandoned?: true
    id: NativeGenerationDecimal
    index: number
    last: boolean
    text: string
}

export type NativeHostExchange =
    | { state: 'call'; id: NativeGenerationDecimal; call: NativeHostCall }
    | { state: 'cancelled'; id: NativeGenerationDecimal }
    | { state: 'detached'; id: NativeGenerationDecimal }
    | { state: 'more' | 'idle' | 'closed' }

export type NativeGenerationReservation =
    | { ticket: NativeGenerationTicket; localEmbedding?: true; localSummary?: true; finishLocalEmbeddingOnStop?: true; pageCalls?: true; remoteMcp?: true; recordKeys?: string[];
        banCharacterset?: string[]; preparationOnlyBans?: true }
    | { unsupported: string }

export type NativeGenerationFailureCategory =
    | 'unsupported' | 'invalid' | 'tokenizer' | 'context-limit'
    | 'limit' | 'compat' | 'decode' | 'network' | 'type' | 'sdk' | 'http' | 'consumer'
    | 'unsupported-output' | 'stale' | 'interrupted' | 'plugin' | 'memory' | 'inlay'

export interface NativeGenerationFailure {
    category: NativeGenerationFailureCategory
    /** The unsupported setting for `unsupported`, the limit name for `limit`. */
    field: string | null
    /** The transport stage or the preparation/commit stage that failed. */
    stage: string | null
    httpStatus: number | null
    sdkMessage: string | null
    prefix?: 'httpError' | null
}

export interface NativeGenerationStatus {
    ticket: NativeGenerationTicket
    /** The target the operation was reserved for, so a reload can reinstall its guard. */
    characterId: string
    conversationId: string
    /** The active list includes preparation record keys until dispatch. */
    outputRecordKeys?: string[]
    phase: NativeGenerationPhase
    messageId: string
    /** The source row of a Continue. Streamed replies keep this ID as messageId. */
    continuedMessageId?: string
    /** The reserved timestamp shared by the preview and the stored reply. */
    messageTime?: number
    /** What a reply that is still written tells about its request. A Continue keeps what its row tells. */
    generationInfo?: MessageGenerationInfo
    checkpoint: NativeGenerationDecimal
    committedRevision: number | null
    pendingCommit: boolean
    /** Nothing runs for this send any more, and native still has to store what it left. */
    recovering?: true
    replyKept?: true
    /** The candidate decision is separate from the output commit. */
    rerollPending?: true
    /** Only the active list identifies an abandoned renderer. */
    rerollDetached?: true
    streaming: boolean
    streamed?: true
    /** Only the active list returns a running ticket's buffered retry rules. */
    banCharacterset?: string[]
    /** An issued stream keeps the deferral setting captured at reservation. */
    deferStreamingDisplay?: boolean
    preparationReady: boolean
    /** The last five editprocess matches for the initiating page, in order. */
    processEmotions?: string[]
    preparationError: { kind: string; field?: string } | null
    /** The start trigger's `stopSending` ended the send; a status without it was not stopped. */
    stopped?: boolean
    dispatch: 'none' | 'issued' | 'uncertain'
    output: 'none' | 'committed' | 'emptyChoices' | 'unavailable'
    /** A committed reply may ask the initiating Send to continue from that reply. */
    followUp?: { kind: 'continue'; usedContinueTokens: number; unfinished: boolean }
    resendChat?: boolean
    cancelDecision: NativeGenerationCancelReason | null
    failure: NativeGenerationFailure | null
    errorInfo?: {
        /** The request UUID, even when a streamed Continue keeps the original row ID. */
        generationId: string
        model: string
        inputTokens: number
        outputTokens: number
        maxContext: number
        tokenBreakdown?: PromptTokenBreakdown
        pluginProvider?: PluginGeneration
        stage1: number
        stage2?: number
        returnedFailure: boolean
    }
    diagnosticsAvailable: boolean
    /** A transient notice for the Send that issued the ticket. */
    luaRequestNotice?: NativeLuaNotice
    /** A transient editOutput notice for the Send that processed the reply. */
    luaOutputNotice?: NativeLuaNotice
    /** A transient onOutput notice for the Send that processed the reply. */
    luaOutputTriggerNotice?: NativeLuaNotice
    /** A transient timeout for output rules skipped during this Send. */
    regexTimeoutNotice?: boolean
    /** The `@@emo` names the committed reply's output scripts matched, in order (at most the last five). */
    emotions?: string[]
    streamEmotions?: NativeStreamEmotions
    /** The initiating page finishes the view after speech, output listeners and the Continue decision. */
    emotionPending?: true
    imageView?: true
    emotionLocalEmbedding?: true
    /** The `alertError` texts of the Send's tool rounds and of its failed start and named triggers, in order. */
    toolAlerts?: string[]
    /** What scripts asked to draw again: how often, and each message index once, the latest last. `null` is every message. */
    redraw?: { count: number; rows: (number | string | null)[] }
    /** Buffered results in order, or the final first-choice snapshot of a stream, once the reply is committed. */
    speech?: { text: string; streamed: boolean }[]
}

/** What the scripts of one step raised. */
export interface NativeLuaNotice {
    /** The different errors in order. `message` has the line of the error, and `script` names the card or module. */
    readonly errors?: readonly { readonly script?: string; readonly message: string }[]
    /** There were more errors than `errors` lists. */
    readonly more?: true
    /** The time limit stopped a script. */
    readonly timedOut?: true
}

type ObservedLuaNotice = Omit<NativeLuaNotice, 'errors'> & { readonly errors: number }

const observeLuaNotice = ({ errors, more, timedOut }: NativeLuaNotice): ObservedLuaNotice => ({
    errors: errors?.length ?? 0, ...(more && { more }), ...(timedOut && { timedOut }),
})

export type NativeGenerationStatusObservation = Pick<NativeGenerationStatus,
    'phase' | 'dispatch' | 'checkpoint' | 'committedRevision' | 'pendingCommit'
    | 'preparationReady' | 'output' | 'cancelDecision' | 'diagnosticsAvailable' | 'continuedMessageId' | 'regexTimeoutNotice' | 'recovering'>
    & Partial<Pick<NativeGenerationStatus, 'streaming'>> & {
        toolAlerts?: number; redraw?: number
        luaRequestNotice?: ObservedLuaNotice; luaOutputNotice?: ObservedLuaNotice; luaOutputTriggerNotice?: ObservedLuaNotice
    }

export function observeNativeGenerationStatus(status: NativeGenerationStatus): NativeGenerationStatusObservation {
    return {
        phase: status.phase, dispatch: status.dispatch, checkpoint: status.checkpoint,
        committedRevision: status.committedRevision, pendingCommit: status.pendingCommit,
        preparationReady: status.preparationReady, output: status.output,
        cancelDecision: status.cancelDecision, diagnosticsAvailable: status.diagnosticsAvailable, streaming: status.streaming,
        ...(status.toolAlerts?.length && { toolAlerts: status.toolAlerts.length }),
        ...(status.redraw && { redraw: status.redraw.count }),
        ...(status.luaRequestNotice && { luaRequestNotice: observeLuaNotice(status.luaRequestNotice) }),
        ...(status.luaOutputNotice && { luaOutputNotice: observeLuaNotice(status.luaOutputNotice) }),
        ...(status.luaOutputTriggerNotice && { luaOutputTriggerNotice: observeLuaNotice(status.luaOutputTriggerNotice) }),
        ...(status.regexTimeoutNotice && { regexTimeoutNotice: true }),
        ...(status.recovering && { recovering: true }),
        ...(status.continuedMessageId !== undefined && { continuedMessageId: status.continuedMessageId }),
    }
}

export interface NativeStreamEmotions {
    /** Total matches and the last five names, in execution order. */
    count: number
    names: string[]
}

export type NativeStreamEmotionHandler = (emotions: NativeStreamEmotions, isCurrent: () => boolean) => Promise<void>

export interface NativeGenerationStreamUpdate {
    streamEmotions?: NativeStreamEmotions
    sequence: NativeGenerationDecimal
    keep: number
    append: string
    closed: boolean
    /** More has arrived than this text covers, and the read did not wait for it. */
    behind?: boolean
}

export interface NativeGenerationLease {
    token: string
    revision: number
}

export interface NativeGenerationWitness {
    ticket: NativeGenerationTicket
    originalRevision: number
    originalCount: number
    rows: { originalIndex: number; rowHash: string; idState: 'missing' | 'null' | 'present' }[]
    [field: string]: unknown
}

export interface NativeGenerationProof {
    ticket: NativeGenerationTicket
    revision: number
    /** `preparing` before the request is sent. */
    at: 'preparing' | 'issued' | Exclude<NativeGenerationPhase, 'reserved' | 'running'>
    /** JSON-encoded unit keys, the encoding the unit projection consumes. */
    affectedUnitKeys: string[]
    outputRecordKeys?: string[]
    outputMessageId: string | null
    receipts: { normalization: unknown | null; effects: unknown[]; output: unknown | null }
    idDeltas: unknown[] | null
    mappingUnavailable: boolean
    failedWithOutput: boolean
}

export const NATIVE_GENERATION_STATUS_WAIT_CAP_MS = 25_000

function requireTauri(): void {
    if (!isTauri) throw new Error('Native generation requires Tauri')
}

/** Native-side stored once; the web build never reaches this module's commands. */
export async function nativeGenerationHostInit(userAgent: string): Promise<void> {
    requireTauri()
    await invoke('native_generation_host_init', { userAgent })
}

export async function nativeGenerationHostExchange(request: {
    ticket: NativeGenerationTicket
    consumer: string
    serve: boolean
    holding?: NativeGenerationDecimal
    answer?: NativeHostAnswerPart
    waitMs?: number
    preparation?: true
    releasePreparation?: true
    banCharacterset?: string[]
    releaseBanUpdates?: true
    emotion?: true
    /** Stops the reply from waiting for this page's plugins. `idle` says that it still could have. */
    releasePlugins?: true
}): Promise<NativeHostExchange> {
    requireTauri()
    const { ticket, consumer, serve, holding, answer, waitMs, preparation, releasePreparation, banCharacterset, releaseBanUpdates } = request
    return invoke<NativeHostExchange>('native_generation_host_exchange', {
        ticket, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs: waitMs ?? null,
        ...(preparation && { preparation }),
        ...(request.emotion && { emotion: true }),
        ...(releasePreparation && { releasePreparation }),
        ...(banCharacterset && { banCharacterset }),
        ...(releaseBanUpdates && { releaseBanUpdates }),
        ...(request.releasePlugins && { releasePlugins: true }),
    })
}

export interface NativeGenerationPatchScope {
    ticket: NativeGenerationTicket
    consumer: string
    holding: NativeGenerationDecimal
    characterId: string
    conversationId: string
    assertCurrent: () => void
}

export class NativeGenerationPatchAmbiguousError extends Error {
    constructor(cause: unknown) {
        super('Native generation patch acknowledgement unavailable', { cause })
        this.name = 'NativeGenerationPatchAmbiguousError'
    }
}

export async function nativeGenerationRequestPatch(
    scope: NativeGenerationPatchScope, input: WorkingSetCommit,
): Promise<{ revision: number }> {
    requireTauri()
    const { ticket, consumer, holding, characterId, conversationId } = scope
    const { expectedRevision, unitMutations = [], conversations = [], ...other } = input
    if (Object.values(other).some(value => value !== undefined)) throw new Error('Unexpected generation patch fields')
    const args = prepareNativePersistenceValue({
        ticket, consumer, holding,
        patch: { requestId: crypto.randomUUID(), expectedRevision, characterId, conversationId, unitMutations, conversations },
    }, 'commit')
    const bytes = jsonByteLength(args)
    if (bytes > MAX_NATIVE_REQUEST_BYTES) throw new PayloadTooLargeError('commit', bytes)

    const send = async () => {
        const revision = await invoke<number>('native_generation_request_patch', args)
        if (!Number.isSafeInteger(revision) || revision !== expectedRevision + 1) throw new Error('Invalid patch acknowledgement')
        return { revision }
    }
    scope.assertCurrent()
    try {
        return await send()
    } catch (error) {
        const { restoreStoreError } = await import('./sqlitePersistentDataStore').catch(cause => {
            throw new NativeGenerationPatchAmbiguousError(cause)
        })
        const failure = restoreStoreError(error)
        if (failure instanceof RevisionConflictError) throw failure
        if (failure && typeof failure === 'object' && 'code' in failure &&
            (failure.code === 'validation' || failure.code === 'schema-mismatch' || failure.code === 'commit-decode')) throw failure
    }

    // A lost reply can hide a durable commit. Only the same request can resolve it.
    try {
        scope.assertCurrent()
        return await send()
    } catch (error) {
        throw new NativeGenerationPatchAmbiguousError(error)
    }
}

export async function retryNativeGenerationRead<T>(read: () => Promise<T>, signal?: AbortSignal): Promise<T> {
    for (let attempt = 0; ; attempt++) {
        signal?.throwIfAborted()
        try { return await read() } catch (error) {
            if (attempt === 2 || signal?.aborted || isUnknownNativeGenerationTicket(error)) throw error
            await new Promise(resolve => setTimeout(resolve, 50))
        }
    }
}

// What stopped the earlier tries needs time to pass.
const END_RETRY_MS = 1_000

/** Repeats a call that ends native's wait for this page. When it is lost, only a reload ends the wait. */
export async function retryNativeEnd<T>(end: () => Promise<T>): Promise<T> {
    try { return await retryNativeGenerationRead(end) } catch (error) {
        if (isUnknownNativeGenerationTicket(error)) throw error
        await new Promise(resolve => setTimeout(resolve, END_RETRY_MS))
        return retryNativeGenerationRead(end)
    }
}

export async function nativeGenerationPresetChain(
    chain: string, presets: { id?: string; name?: string }[],
): Promise<{ id: string | null; missing: string | null }> {
    requireTauri()
    return invoke('native_generation_preset_chain', { chain, presets })
}

export async function nativeGenerationReserveOllama(
    request: NativeGenerationReserveRequest,
): Promise<NativeGenerationReservation> {
    requireTauri()
    return invoke<NativeGenerationReservation>('native_generation_reserve_ollama', {
        request: { ...request, document: rendererDocument() },
    })
}

export type NativeGenerationPreviewRequest = Omit<NativeGenerationReserveRequest, 'historyWindow'> & {
    kind: 'prompt' | 'body'
    operation?: string
}

/** `prompt` is the formatted prompt, `body` the provider's preview string, which holds its key as the TS preview does. */
export type NativeGenerationPreview = (
    | { prompt: OpenAIChat[] }
    | { body: string }
    | { stopped: true }
    | { failure: NativeGenerationFailure }
    | { unsupported: string }
) & { processEmotions?: string[]; scripts?: NativePreviewScripts }

/** The error texts of the scripts that failed in a preview, and whether one reached the time limit. */
export interface NativePreviewScripts { errors?: string[]; timedOut?: true }

/** A nonblank edited candidate stays on the initiating page until the command confirms it. */
export type NativeGenerationPreviewReply = NativeGenerationPreview
    | { bodyHandled: true; processEmotions?: never; scripts?: NativePreviewScripts }

/** Prepares the send a reservation would make, without a ticket or a store write. */
export async function nativeGenerationPreview(request: NativeGenerationPreviewRequest): Promise<NativeGenerationPreviewReply> {
    requireTauri()
    return invoke<NativeGenerationPreviewReply>('native_generation_preview', { request })
}

/** Queued memory work, or the revision a waiting start trigger stored. `null` closes the queue. */
export type NativeHypaProgress = { summary: number } | { similarity: number } | { stored: number } | null

export async function nativeGenerationExecute(
    ticket: NativeGenerationTicket,
    onHypaProgress?: (update: NativeHypaProgress) => void,
): Promise<NativeGenerationStatus> {
    requireTauri()
    const hypaProgress = onHypaProgress && new Channel(onHypaProgress)
    try {
        return await invoke<NativeGenerationStatus>('native_generation_execute', { ticket, ...(hypaProgress && { hypaProgress }) })
    } finally {
        // The owner may outlive preparation. Detach the route even if its execute reply was lost.
        if (hypaProgress) hypaProgress.onmessage = () => {}
    }
}

/** The requests that native still remembers for the reply with this generation ID, the oldest first. */
export async function nativeGenerationRequests(generationId: string): Promise<{ body: string; truncated: boolean; url: string; response: string }[]> {
    requireTauri()
    return invoke('native_generation_requests', { generationId })
}

/** Consumes the ticket's pending view once. A null history releases it without a request. */
export async function nativeGenerationEmotion(
    ticket: NativeGenerationTicket,
    recentEmotions: string[] | null,
): Promise<{ name?: string; image?: { prompt: string; negative: string }; images?: { key: string; data: string }[]; error?: string; thrown?: true; cancelled?: true }> {
    requireTauri()
    return invoke('native_generation_emotion', { ticket, recentEmotions })
}

export async function nativeGenerationCancel(
    ticket: NativeGenerationTicket,
    reason: NativeGenerationCancelReason,
    options?: NativeGenerationCancelOptions,
): Promise<NativeGenerationStatus> {
    requireTauri()
    return invoke<NativeGenerationStatus>('native_generation_cancel', { ticket, reason, ...options })
}

/** Cancels a send whose request has not left. One that has goes on, and the answer says `issued`. */
export async function nativeGenerationCancelUnsent(ticket: NativeGenerationTicket): Promise<NativeGenerationStatus> {
    requireTauri()
    return invoke<NativeGenerationStatus>('native_generation_cancel', { ticket, reason: 'authority', beforeDispatch: true })
}

/** Resolves after a phase or dispatch change, or once the wait (capped at 25 s) ends. */
export async function nativeGenerationStatus(
    ticket: NativeGenerationTicket,
    waitMs?: number,
    after?: NativeGenerationStatusObservation,
): Promise<NativeGenerationStatus> {
    requireTauri()
    const wait = waitMs === undefined
        ? null
        : Math.min(Math.max(Math.trunc(waitMs), 0), NATIVE_GENERATION_STATUS_WAIT_CAP_MS)
    return invoke<NativeGenerationStatus>('native_generation_status', { ticket, waitMs: wait, ...(after === undefined ? {} : { after }) })
}

export async function nativeGenerationStream(
    ticket: NativeGenerationTicket,
    have: NativeGenerationDecimal | undefined,
    waitMs: number,
    seenEmotions?: number,
): Promise<NativeGenerationStreamUpdate> {
    requireTauri()
    const wait = Math.min(Math.max(Math.trunc(waitMs), 0), NATIVE_GENERATION_STATUS_WAIT_CAP_MS)
    return invoke<NativeGenerationStreamUpdate>('native_generation_stream', {
        ticket, waitMs: wait,
        ...(have === undefined ? {} : { have }),
        ...(seenEmotions === undefined ? {} : { seenEmotions }),
    })
}

export async function nativeGenerationActive(): Promise<NativeGenerationStatus[]> {
    requireTauri()
    return invoke<NativeGenerationStatus[]>('native_generation_active')
}

export async function nativeGenerationFinishReroll(
    request: NativeGenerationFinishRerollRequest,
): Promise<NativeGenerationFinishRerollResult> {
    requireTauri()
    return invoke<NativeGenerationFinishRerollResult>('native_generation_finish_reroll', {
        request: { ...request, document: rendererDocument() },
    })
}

export async function nativeGenerationCaptureWitness(
    ticket: NativeGenerationTicket,
    original: NativeGenerationLease,
    indices: readonly number[],
): Promise<NativeGenerationWitness> {
    requireTauri()
    return invoke<NativeGenerationWitness>('native_generation_capture_witness', {
        ticket, original, indices: [...indices],
    })
}

export async function nativeGenerationProof(
    ticket: NativeGenerationTicket,
    normalization?: {
        witness: NativeGenerationWitness
        original: NativeGenerationLease
        current: NativeGenerationLease
    },
): Promise<NativeGenerationProof> {
    requireTauri()
    return invoke<NativeGenerationProof>('native_generation_proof', {
        ticket, normalization: normalization ?? null,
    })
}

const providerErrorCategories: ReadonlySet<NativeGenerationFailureCategory> =
    new Set(['http', 'sdk', 'network', 'type', 'decode', 'plugin'])

/**
 * Applies the request's localized prefix when present. Failures the TS route
 * does not word return null, so the caller chooses its own text.
 */
export function nativeGenerationFailureMessage(failure: NativeGenerationFailure): string | null {
    if (failure.category === 'plugin' && failure.field === 'limit') {
        return language.risuNest.plugins.generationTooLarge
    }
    if (failure.category === 'plugin' && failure.field === 'request-limit') return pluginRequestTooLargeMessage()
    if (failure.category === 'decode' && failure.field === 'unexpected-tool-use') {
        return language.errors.unexpectedToolUse
    }
    if (failure.category === 'decode' && failure.field === 'unknown-model') return language.errors.unknownModel
    if (failure.category === 'invalid' && failure.field === 'igp.chatML') return failure.sdkMessage
    if (failure.category === 'invalid' && failure.field === 'limit:history') return language.errors.chatTooLong
    if (failure.category === 'memory' || failure.category === 'inlay') return failure.sdkMessage
    if (!providerErrorCategories.has(failure.category) || failure.sdkMessage === null) return null
    const prefix = failure.prefix === 'httpError' ? language.errors.httpError : ''
    return `${prefix}${failure.sdkMessage}`.trim()
}

/** Tells why a conversation takes no input while its last send could not be settled. */
export function stalledRecoveryMessage(stalled: StalledNativeSend): string {
    if (stalled === 'stalled-reply') return language.risuNest.nativeGeneration.replyNotStored
    const { title, codeIntentQuarantinedHelp } = language.risuNest.dataHealth
    return `${title}: ${codeIntentQuarantinedHelp}`
}

export function isUnknownNativeGenerationTicket(error: unknown): error is { code: 'validation'; message: string } {
    return error !== null && typeof error === 'object'
        && 'code' in error && error.code === 'validation'
        && 'message' in error && (error.message === 'native-generation:unknown-ticket'
            || error.message === 'native-generation:expired-ticket')
}

/** Adapts the command facade to the storage runtime's recovery and adoption port. */
export function createNativeGenerationPort(
    handoffRestoredHost?: NativeGenerationPort['handoffRestoredHost'],
    reportError?: (message: string) => void,
): NativeGenerationPort {
    const observed = new Map<string, string>()
    // Whether the handoff of a restored ticket failed, which shows its own notice. A handoff ends once its ticket has settled.
    const lostHosts = new Map<string, Promise<boolean>>()
    const key = (ticket: NativeGenerationTicket) => JSON.stringify([ticket.epoch, ticket.sequence])
    const remember = (status: NativeGenerationStatus) => {
        const id = key(status.ticket)
        const value = JSON.stringify({ ...status, streamEmotions: undefined })
        const previous = observed.get(id)
        observed.delete(id)
        observed.set(id, value)
        // Match the native host's bound on retained operations.
        if (observed.size > 64) observed.delete(observed.keys().next().value!)
        return previous !== value
    }
    const result = async <T>(operation: Promise<T>): Promise<T> => {
        try { return await operation } catch (error) {
            if (isUnknownNativeGenerationTicket(error)) throw new NativeGenerationUnknownTicketError(error.message)
            throw error
        }
    }
    return {
        handoffRestoredHost: handoffRestoredHost && ((ticket, signal, onProviderStart) => {
            const handoff = handoffRestoredHost(ticket, signal, onProviderStart)
            lostHosts.set(key(ticket), handoff.then(() => false, () => true))
            return handoff
        }),
        reportRestoredToolAlert: reportError,
        reportRestoredHostFailure: reportError && ((status: NativeGenerationRouteStatus & { failure?: NativeGenerationFailure | null }) => {
            const failure = status.failure
            if (status.phase !== 'failed' || failure?.category !== 'plugin' || failure.field !== 'lost') return
            const message = nativeGenerationFailureMessage(failure)
            if (!message) return
            const lost = lostHosts.get(key(status.ticket))
            if (!lost) return reportError(message)
            void lost.then(reported => { if (!reported) reportError(message) })
        }),
        async active() {
            const statuses = await result(nativeGenerationActive())
            for (const status of statuses) remember(status)
            return statuses
        },
        async status(ticket, waitMs) {
            const current = await result(nativeGenerationStatus(ticket))
            const changed = remember(current)
            if (!waitMs || waitMs <= 0 || changed || (current.phase !== 'reserved' && current.phase !== 'running')) return current
            const next = await result(nativeGenerationStatus(ticket, waitMs, observeNativeGenerationStatus(current)))
            remember(next)
            return next
        },
        stream: (ticket, have, waitMs, seenEmotions) => result(nativeGenerationStream(ticket, have, waitMs, seenEmotions)),
        proof: (ticket) => result(nativeGenerationProof(ticket)),
        finishReroll: (request) => result(nativeGenerationFinishReroll(request)),
        async cancel(ticket, reason, options) {
            const status = await result(nativeGenerationCancel(ticket, reason, options))
            if (!options?.beforeReply) remember(status)
            return status
        },
    }
}
