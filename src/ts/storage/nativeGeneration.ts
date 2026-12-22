import type { LocalModel } from '../process/memory/localModels'
import { invoke } from '@tauri-apps/api/core'
import { language } from '../../lang'
import { isTauri } from '../platform'
import type { OpenAIChat } from '../process/index.svelte'
import type { LLMModel } from '../model/types'
import type { PluginV2ProviderArgument } from '../plugins/plugins.svelte'
import { NativeGenerationUnknownTicketError, type NativeGenerationPort, type NativeGenerationRouteStatus } from './nativeGenerationPort'

/** An unsigned 64-bit value as decimal text, so it never passes through a JS number. */
export type NativeGenerationDecimal = string

export interface NativeGenerationTicket {
    epoch: NativeGenerationDecimal
    sequence: NativeGenerationDecimal
}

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
    }
    /** The offsets `Date`'s local getters add: each `[start, offset]` holds from its start until the next, in milliseconds, up to `end`. */
    timeZone: { transitions: [number, number][]; end: number }
    /** Localized names for Jinja's %b and %B, January first. */
    monthNames?: { short: string[]; long: string[] }
    /** Whether this start excludes regex, so a script run takes only the character's scripts. */
    regexExcluded: boolean
    displayRecovery?: boolean
    hanuraiContextLimitError?: string
    httpErrorPrefix?: string
    plugins?: NativePluginParticipation
    localMiniLM?: true
    /** The page serves media reads, and trigger calls during a Send. */
    pageCalls?: true
    lowSpec?: true
}

interface NativeProviderCapture {
    name: string
    registered: boolean
    model?: LLMModel
}

export interface NativePluginParticipation {
    settled: boolean
    editProcess: number
    editOutput: number
    editDisplay: number
    replacerBeforeRequest: number
    replacerAfterRequest: number
    chatOutput: number
    bodyIntercepters: number
    /** The `plugin:` MCP identifiers plugins registered, omitted when there are none. */
    mcpIds?: string[]
    provider?: NativeProviderCapture & {
        tokenizer?: string
        tokenizerFunction: boolean
    }
    requestProvider?: NativeProviderCapture
    auxProviders?: { name: string; registered: boolean; model?: Pick<LLMModel, 'id' | 'flags'> }[]
}

/** A summary can invoke the same request callbacks as the main response, before adoption. */
export type NativeHostCall = { preparing?: true } & (
    | { kind: 'provider'; name: string; argument: (PluginV2ProviderArgument & { bias: number[] }) | null }
    | { kind: 'igpPrimary'; messageId: string; outputHash: string }
    | { kind: 'replacerBeforeRequest'; mode: string; messages: OpenAIChat[] }
    | { kind: 'replacerAfterRequest'; mode: string; text: string }
    | { kind: 'embed'; model: LocalModel; texts: string[]; finishOnStop?: true }
    | { kind: 'script'; mode: 'editprocess' | 'editoutput' | 'editinput'; text: string; processedChoice?: string }
    | { kind: 'bodyIntercepter'; label: string; body: unknown }
    | { kind: 'toolRoundIntercepter'; label: string; body: unknown }
    | { kind: 'inlayImage' | 'inlayCaption'; key: string }
    | { kind: 'inlayPublished' }
    | { kind: 'assetImage'; path: string }
    | { kind: 'image'; prompt: string; negative: string; orientation?: 'portrait' | 'landscape'; v2: boolean
        character: { chaId: string; image?: string } }
    | { kind: 'dialog'; type: 'normal' | 'error'; msg: unknown }
    | { kind: 'dialog'; type: 'input' | 'confirm'; msg: unknown; deferred?: true }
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
    | { state: 'more' | 'idle' | 'closed' }

export type NativeGenerationReservation =
    | { ticket: NativeGenerationTicket; localEmbedding?: true; finishLocalEmbeddingOnStop?: true; pageCalls?: true; remoteMcp?: true; recordKeys?: string[];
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
    phase: NativeGenerationPhase
    messageId: string
    /** The source row of an issued Continue, before its ID is replaced. */
    continuedMessageId?: string
    /** The reserved timestamp shared by the preview and the stored reply. */
    messageTime?: number
    checkpoint: NativeGenerationDecimal
    committedRevision: number | null
    pendingCommit: boolean
    streaming: boolean
    /** An issued stream keeps the deferral setting captured at reservation. */
    deferStreamingDisplay?: boolean
    preparationReady: boolean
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
    diagnosticsAvailable: boolean
    /** A transient notice for the Send that issued the ticket. */
    luaRequestNotice?: { kind: 'error' | 'timeout' }
    /** A transient editOutput notice for the Send that processed the reply. */
    luaOutputNotice?: { kind: 'error' | 'timeout' }
    /** A transient onOutput notice for the Send that processed the reply. */
    luaOutputTriggerNotice?: { kind: 'error' | 'timeout' }
    /** A transient timeout for output rules skipped during this Send. */
    regexTimeoutNotice?: boolean
    /** The `@@emo` names the committed reply's output scripts matched, in order (at most the last five). */
    emotions?: string[]
    /** The `alertError` texts of the Send's tool rounds, in order. */
    toolAlerts?: string[]
    /** Buffered results in order, or the final first-choice snapshot of a stream, once the reply is committed. */
    speech?: { text: string; streamed: boolean }[]
}

export type NativeGenerationStatusObservation = Pick<NativeGenerationStatus,
    'phase' | 'dispatch' | 'checkpoint' | 'committedRevision' | 'pendingCommit'
    | 'preparationReady' | 'output' | 'cancelDecision' | 'diagnosticsAvailable' | 'continuedMessageId'
    | 'luaRequestNotice' | 'luaOutputNotice' | 'luaOutputTriggerNotice' | 'regexTimeoutNotice'>
    & Partial<Pick<NativeGenerationStatus, 'streaming'>> & { toolAlerts?: number }

export function observeNativeGenerationStatus(status: NativeGenerationStatus): NativeGenerationStatusObservation {
    return {
        phase: status.phase, dispatch: status.dispatch, checkpoint: status.checkpoint,
        committedRevision: status.committedRevision, pendingCommit: status.pendingCommit,
        preparationReady: status.preparationReady, output: status.output,
        cancelDecision: status.cancelDecision, diagnosticsAvailable: status.diagnosticsAvailable, streaming: status.streaming,
        ...(status.toolAlerts?.length && { toolAlerts: status.toolAlerts.length }),
        ...(status.luaRequestNotice && { luaRequestNotice: status.luaRequestNotice }),
        ...(status.luaOutputNotice && { luaOutputNotice: status.luaOutputNotice }),
        ...(status.luaOutputTriggerNotice && { luaOutputTriggerNotice: status.luaOutputTriggerNotice }),
        ...(status.regexTimeoutNotice && { regexTimeoutNotice: true }),
        ...(status.continuedMessageId !== undefined && { continuedMessageId: status.continuedMessageId }),
    }
}

export interface NativeGenerationStreamUpdate {
    sequence: NativeGenerationDecimal
    keep: number
    append: string
    closed: boolean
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
    at: 'issued' | Exclude<NativeGenerationPhase, 'reserved' | 'running'>
    /** JSON-encoded unit keys, the encoding the unit projection consumes. */
    affectedUnitKeys: string[]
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
}): Promise<NativeHostExchange> {
    requireTauri()
    const { ticket, consumer, serve, holding, answer, waitMs, preparation, releasePreparation, banCharacterset, releaseBanUpdates } = request
    return invoke<NativeHostExchange>('native_generation_host_exchange', {
        ticket, consumer, serve, holding: holding ?? null, answer: answer ?? null, waitMs: waitMs ?? null,
        ...(preparation && { preparation }),
        ...(releasePreparation && { releasePreparation }),
        ...(banCharacterset && { banCharacterset }),
        ...(releaseBanUpdates && { releaseBanUpdates }),
    })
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
    return invoke<NativeGenerationReservation>('native_generation_reserve_ollama', { request })
}

export type NativeGenerationPreviewRequest = Omit<NativeGenerationReserveRequest, 'historyWindow'> & {
    kind: 'prompt' | 'body'
    operation?: string
}

/** `prompt` is the formatted prompt, `body` the provider's preview string, which holds its key as the TS preview does. */
export type NativeGenerationPreview =
    | { prompt: OpenAIChat[] }
    | { body: string }
    | { stopped: true }
    | { failure: NativeGenerationFailure }
    | { unsupported: string }

/** Prepares the send a reservation would make, without a ticket or a store write. */
export async function nativeGenerationPreview(request: NativeGenerationPreviewRequest): Promise<NativeGenerationPreview> {
    requireTauri()
    return invoke<NativeGenerationPreview>('native_generation_preview', { request })
}

export async function nativeGenerationExecute(
    ticket: NativeGenerationTicket,
): Promise<NativeGenerationStatus> {
    requireTauri()
    return invoke<NativeGenerationStatus>('native_generation_execute', { ticket })
}

export async function nativeGenerationCancel(
    ticket: NativeGenerationTicket,
    reason: NativeGenerationCancelReason,
): Promise<NativeGenerationStatus> {
    requireTauri()
    return invoke<NativeGenerationStatus>('native_generation_cancel', { ticket, reason })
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
): Promise<NativeGenerationStreamUpdate> {
    requireTauri()
    const wait = Math.min(Math.max(Math.trunc(waitMs), 0), NATIVE_GENERATION_STATUS_WAIT_CAP_MS)
    return invoke<NativeGenerationStreamUpdate>('native_generation_stream', { ticket, waitMs: wait, ...(have === undefined ? {} : { have }) })
}

export async function nativeGenerationActive(): Promise<NativeGenerationStatus[]> {
    requireTauri()
    return invoke<NativeGenerationStatus[]>('native_generation_active')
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
    if (failure.category === 'decode' && failure.field === 'unexpected-tool-use') {
        return language.errors.unexpectedToolUse
    }
    if (failure.category === 'invalid' && failure.field === 'igp.chatML') return failure.sdkMessage
    if (failure.category === 'memory' || failure.category === 'inlay') return failure.sdkMessage
    if (!providerErrorCategories.has(failure.category) || failure.sdkMessage === null) return null
    const prefix = failure.prefix === 'httpError' ? language.errors.httpError : ''
    return `${prefix}${failure.sdkMessage}`.trim()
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
    const key = (ticket: NativeGenerationTicket) => JSON.stringify([ticket.epoch, ticket.sequence])
    const remember = (status: NativeGenerationStatus) => {
        const id = key(status.ticket)
        const value = JSON.stringify(status)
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
        handoffRestoredHost,
        reportRestoredToolAlert: reportError,
        reportRestoredHostFailure: reportError && ((status: NativeGenerationRouteStatus & { failure?: NativeGenerationFailure | null }) => {
            const failure = status.failure
            if (status.phase !== 'failed' || failure?.category !== 'plugin' || failure.field !== 'lost') return
            const message = nativeGenerationFailureMessage(failure)
            if (message) reportError(message)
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
        stream: (ticket, have, waitMs) => result(nativeGenerationStream(ticket, have, waitMs)),
        proof: (ticket) => result(nativeGenerationProof(ticket)),
        async cancel(ticket, reason) {
            const status = await result(nativeGenerationCancel(ticket, reason))
            remember(status)
            return status
        },
    }
}
