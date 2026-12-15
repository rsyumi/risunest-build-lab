// @vitest-environment happy-dom
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import { readFileSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { fetch as tauriFetch } from '@tauri-apps/plugin-http'
import { bootChatInteractionApp, interactionCharacterId as characterId, interactionConversationId as conversationId } from '../../lib/ChatScreens/chatInteractionApp.testSupport'
import type { Message } from '../storage/database.svelte'
import type {
    NativeGenerationFailure, NativeGenerationPreview, NativeGenerationStatus, NativeGenerationStreamUpdate, NativeGenerationTicket,
    NativeHostAnswerPart, NativeHostCall, NativeHostExchange,
} from '../storage/nativeGeneration'
import type { PersistentRevisionLease } from '../storage/persistentDataStore'
import { deferred } from '../storage/saveCoordinator.testSupport'
import type { ConversationHistoryMapping } from '../storage/conversationJournalRebase'
import type { GenerationEndRecord } from './generationEnd'
import type { OpenAIChat } from './index.svelte'
import type { ChatOutputListener, ChatOutputListenerArg } from '../plugins/pluginChatOutputListeners'
import { nativeTokenizeAnswer } from '../tokenizer.testSupport'
import { LLMFlags, LLMFormat } from '../model/types'
import { activatePresetChain } from './presetChain'

vi.mock('@tauri-apps/plugin-fs', async () => (await import('../storage/tauriFs.testSupport')).pluginFsModule({
    readFile: vi.fn<typeof import('@tauri-apps/plugin-fs').readFile>(),
}))
const boundary = vi.hoisted(() => ({ native: false, mobile: false, invoke: vi.fn() }))
const transformer = vi.hoisted(() => ({ pipeline: vi.fn(), env: {} }))
vi.mock('@huggingface/transformers', () => transformer)
const cachesDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'caches')
function stubEmbeddingCache() {
    Object.defineProperty(globalThis, 'caches', { configurable: true, value: { open: async () => ({}) } })
}
vi.mock('../platform', async () => (await import('../platform.testSupport')).platformModule(() => ({
    runtime: boundary.native ? 'tauri' : 'web', os: boundary.mobile ? 'android' : 'windows',
})))
vi.mock('@tauri-apps/api/core', async original => ({
    ...await original<typeof import('@tauri-apps/api/core')>(), invoke: boundary.invoke,
}))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../globalApi.testSupport')).tauriHttpModule())
const diagnostics = vi.hoisted(() => ({ events: [] as Record<string, unknown>[] }))
vi.mock('../generationDiagnostics', async (importOriginal) =>
    (await import('./tests/sendChatTestHarness')).generationDiagnosticsModule(
        await importOriginal<typeof import('../generationDiagnostics')>(),
        async (_command, args) => {
            const event = args.event as Record<string, unknown>
            if (event.kind === 'document-start') return 1
            diagnostics.events.push(event)
        },
    ))

let app: Awaited<ReturnType<typeof bootChatInteractionApp>> | undefined
let mounted: Record<string, any> | undefined
let popupMounted: Record<string, any> | undefined
const removeOutputListeners: (() => void)[] = []

async function observeChatOutput(history?: 'current', onOutput?: ChatOutputListener) {
    const { pluginV2 } = await import('../plugins/plugins.svelte')
    const { registerChatOutputListener, removeChatOutputListener } = await import('../plugins/pluginChatOutputListeners')
    const events: ChatOutputListenerArg[] = []
    const listener = (event: ChatOutputListenerArg) => { events.push(event); return onOutput?.(event) }
    registerChatOutputListener(pluginV2.chatOutput, listener, { history })
    removeOutputListeners.push(() => removeChatOutputListener(pluginV2.chatOutput, listener))
    return events
}

/** Gives the selected character web speech and logs each utterance of the platform speech API as `speak <text>`. */
async function stubSpeech(h: Awaited<ReturnType<typeof fixture>>, log: string[], onSpeak?: () => void) {
    // A direct edit of the selected character saves through its complete conversation.
    const lease = await h.runtime.acquireCompleteConversation('test-web-speech')
    try {
        h.current.selected().ttsMode = 'webspeech'
        await h.runtime.flushPendingDataLocally('test-web-speech')
    } finally { lease.release() }
    vi.stubGlobal('SpeechSynthesisUtterance', class { voice: unknown; constructor(readonly text: string) {} })
    vi.stubGlobal('speechSynthesis', { getVoices: () => [], speak: (utterance: { text: string }) => { log.push(`speak ${utterance.text}`); onSpeak?.() } })
}
beforeAll(async () => {
    const warm = await bootChatInteractionApp({ realChat: true })
    await import('./index.svelte')
    await import('../../lib/ChatScreens/Chat.svelte')
    await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
    warm.restore()
}, 180_000)
beforeEach(() => {
    boundary.native = false
    boundary.mobile = false
    boundary.invoke.mockReset()
    transformer.pipeline.mockReset()
    vi.mocked(tauriFetch).mockReset()
    diagnostics.events.length = 0
})
afterEach(async () => {
    for (const remove of removeOutputListeners.splice(0)) remove()
    const generation = await import('./generationState')
    const navigationAllowed = generation.isNativeGenerationNavigationAllowed()
    const unmounts = await Promise.allSettled([
        ...(mounted && app ? [app.svelte.unmount(mounted)] : []),
        ...(popupMounted && app ? [app.svelte.unmount(popupMounted)] : []),
    ])
    try {
        app?.restore()
    } finally {
        mounted = undefined; popupMounted = undefined; app = undefined
        document.body.replaceChildren()
        boundary.native = false
        if (cachesDescriptor) Object.defineProperty(globalThis, 'caches', cachesDescriptor)
        else Reflect.deleteProperty(globalThis, 'caches')
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
    }
    expect(navigationAllowed).toBe(false)
    for (const result of unmounts) if (result.status === 'rejected') throw result.reason
})

async function fixture(seed: Parameters<typeof bootChatInteractionApp>[0] = {}) {
    app = await bootChatInteractionApp(seed)
    const current = app
    const runtime = current.runtime
    const database = current.database.getDatabase()
    database.aiModel = 'ollama-hosted'
    database.notification = false
    database.playMessage = false
    database.theme = 'cardboard'
    database.risunestChatEditPopup = false
    const device = await import('../storage/deviceSettings')
    const markers = new Map<string, string>([['risuNestNativeOllamaGeneration', 'true']])
    device.loadDeviceSettings({ getItem: key => markers.get(key) ?? null,
        setItem: (key, value) => { markers.set(key, value) }, removeItem: key => { markers.delete(key) }, flush: async () => {} })
    await runtime.flushPendingDataLocally('native-route-fixture')
    const facade = await import('../storage/nativeGeneration')
    const leases = await import('../storage/nativePersistentExport')
    const production = await import('../storage/persistentDataRuntime.svelte')
    const { SqlitePersistentDataStore } = await import('../storage/sqlitePersistentDataStore')
    Object.assign(runtime.store, { readLibraryIdentity: async () => 'synthetic-library',
        lwwBindingState: async () => ({ targetAuthority: '1' }),
        rebaseConversationHistory: SqlitePersistentDataStore.prototype.rebaseConversationHistory })
    const acquire = vi.mocked(runtime.store.acquireRevision).getMockImplementation()!
    let leaseId = 0
    const fixtureStore = current.raw
    const leaseRegistry = new Map<string, { lease: PersistentRevisionLease; revision: number; store: typeof fixtureStore }>()
    vi.spyOn(runtime.store, 'acquireRevision').mockImplementation(async revision => {
        const lease = await acquire(revision)
        const token = `synthetic-lease-${++leaseId}`
        const release = lease.release.bind(lease)
        Object.assign(lease, { [leases.nativePersistentRevisionLease]: token, release: async () => {
            leaseRegistry.delete(token)
            await release()
        } })
        leaseRegistry.set(token, { lease, revision, store: fixtureStore })
        return lease
    })
    production.configurePersistentDataRuntime({ nativeGeneration: facade.createNativeGenerationPort() })
    let ticket: NativeGenerationTicket = { epoch: '1', sequence: '1' }
    const initialStatus: NativeGenerationStatus = {
        ...{ characterId, conversationId }, ticket, phase: 'reserved', messageId: 'native-answer',
        checkpoint: '0', committedRevision: null, pendingCommit: false, streaming: false, preparationReady: false,
        preparationError: null, stopped: false, dispatch: 'none', output: 'none', cancelDecision: null,
        failure: null, diagnosticsAvailable: false,
    }
    let status = initialStatus
    let effectsCommitted = false
    let outputCommitted = false
    let rerollOutputCommitted = false
    const rerollKey = JSON.stringify(['conversation', characterId, conversationId, 'rerollRecovery'])
    const commands: string[] = []
    const cancelReasons: string[] = []
    const reserveRequests: Record<string, any>[] = []
    const previewRequests: Record<string, any>[] = []
    const previewPorts: Record<string, any>[] = []
    const wake: (() => void)[] = []
    let nextPoll = deferred<void>()
    const cancellationWaiters: (() => void)[] = []
    let executionFinished = false
    const options = { holdCancellation: false, unsupported: '', lostExecuteReply: false, proofFailure: false, rejectExecute: false, preparationFailure: false,
        triggerStop: false, cancelBeforeExecution: false, failure: undefined as NativeGenerationFailure | undefined,
        // The record units the reservation names, which the send's triggers and Lua can write.
        recordKeys: [] as string[],
        banCharacterset: undefined as string[] | undefined,
        preparationOnlyBans: false,
        onReserve: undefined as undefined | (() => void | Promise<void>), onExecute: undefined as undefined | (() => void),
        onPreview: undefined as undefined | (() => Promise<void | NativeGenerationPreview>),
        onPreviewClose: undefined as undefined | (() => void),
        chainRandom: undefined as undefined | (() => number | Promise<number>),
        onEmbeddingPreparation: undefined as undefined | (() => Promise<void>),
        // Runs while the native preparation is in progress, before its commit.
        onPreparation: undefined as undefined | (() => Promise<void>),
        finishLocalEmbeddingOnStop: false,
        pageCalls: false,
        mcpPrompt: undefined as string | undefined,
        outputLua: false,
        onIssued: undefined as undefined | (() => Promise<void>),
        luaRequestNotice: undefined as NativeGenerationStatus['luaRequestNotice'],
        /** The `@@emo` names a terminal status with a committed reply carries. */
        emotions: undefined as string[] | undefined,
        /** The `alertError` texts of the tool rounds a terminal status carries. */
        toolAlerts: undefined as string[] | undefined,
        onProof: undefined as undefined | (() => Promise<void>),
        afterProof: undefined as undefined | (() => Promise<void>),
        onStream: undefined as undefined | ((have: string | undefined) => Promise<NativeGenerationStreamUpdate>),
        onHostExchange: undefined as undefined | ((request: { serve: boolean; preparation: boolean; releasePreparation: boolean;
            ticket?: NativeGenerationTicket; banCharacterset?: string[]; releaseBanUpdates?: boolean
            answer: NativeHostAnswerPart | null }) => NativeHostExchange | Promise<NativeHostExchange>),
    }
    let reportActive = false
    const mcpAnswers: { id: number; answer: string }[] = []
    const closeMcp = deferred<void>()
    let mcpPromptSent = false
    let observedToolAlerts: number | undefined
    const publish = () => { for (const resolve of wake.splice(0)) resolve() }
    const continuing = () => reserveRequests.at(-1)?.intent?.kind === 'continue'
    const currentContinueBase = async (totalMessages?: number) => {
        const count = totalMessages ?? (await current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
        if (count === 0) return undefined
        return (await current.raw.readConversationWindow({ characterId, conversationId, startIndex: count - 1, limit: 1 }))?.value.messages[0]
    }
    boundary.invoke.mockImplementation(async (command: string, args: Record<string, any> = {}) => {
        // The tokenizer's own command, answered as the device answers it and kept out of the route's log.
        if (command === 'tokenize_batch') return nativeTokenizeAnswer(args.request)
        // The MCP registry orders the entries a TypeScript request selects.
        if (command === 'native_mcp_order') return args.selected
        commands.push(command)
        switch (command) {
            case 'desktop_notify': return undefined
            case 'native_mcp_page_next':
                if (mcpPromptSent) await closeMcp.promise
                if (!options.mcpPrompt || mcpPromptSent) return { state: 'closed' }
                mcpPromptSent = true
                return { state: 'requests', requests: [{ kind: 'prompt', id: 1, message: options.mcpPrompt }], through: 1 }
            case 'native_mcp_page_answer':
                mcpAnswers.push({ id: args.id, answer: args.answer })
                if (mcpAnswers.length <= 3) throw new Error('Synthetic lost MCP answer acknowledgement')
                return
            case 'pds_rebase_conversation_history': {
                const request = args.request
                const baseline = leaseRegistry.get(request?.baselineLease)
                const latest = leaseRegistry.get(request?.currentLease)
                const live = (entry: typeof baseline, token: string) => entry && leaseRegistry.get(token) === entry
                    && entry.store === fixtureStore && entry.lease.revision === entry.revision
                    && leases.hasNativePersistentRevisionLease(entry.lease) && entry.lease[leases.nativePersistentRevisionLease] === token
                if (!baseline || !latest || !live(baseline, request.baselineLease) || !live(latest, request.currentLease)
                    || request.characterId !== characterId || request.conversationId !== conversationId
                    || request.baselineRevision !== baseline.revision || request.currentRevision !== latest.revision
                    || baseline.revision !== latest.revision) throw new Error('Synthetic native history requires live leases at the same revision')
                const [original, currentMetadata] = await Promise.all([
                    baseline.lease.readConversationMetadata(characterId, conversationId),
                    latest.lease.readConversationMetadata(characterId, conversationId),
                ])
                if (!live(baseline, request.baselineLease) || !live(latest, request.currentLease)
                    || !original || !currentMetadata || original.revision !== baseline.revision || currentMetadata.revision !== latest.revision
                    || original.value.characterId !== characterId || original.value.conversationId !== conversationId
                    || currentMetadata.value.characterId !== characterId || currentMetadata.value.conversationId !== conversationId
                    || original.value.conversation.id !== conversationId || currentMetadata.value.conversation.id !== conversationId
                    || !Number.isSafeInteger(original.value.totalMessages) || original.value.totalMessages < 0
                    || original.value.totalMessages !== currentMetadata.value.totalMessages
                    || JSON.stringify(original.value) !== JSON.stringify(currentMetadata.value)) throw new Error('Synthetic native history metadata mismatch')
                // Equal revisions of the same retained store prove unchanged history, not just equal counts.
                const count = original.value.totalMessages
                return { kind: 'mapped', originalCount: count, currentCount: count,
                    spans: count ? [{ originalStart: 0, currentStart: 0, count }] : [] } satisfies ConversationHistoryMapping
            }
            case 'native_generation_preset_chain': {
                if (!options.chainRandom) throw new Error('Unexpected preset chain draw')
                // Answer the command with the web implementation on the projected catalog and a synthetic draw.
                const choice: { id: string | null; missing: string | null } = { id: null, missing: null }
                const draw = await options.chainRandom()
                await activatePresetChain({ presetChain: args.chain, botPresets: args.presets },
                    async id => { choice.id = id }, () => draw, name => { choice.missing = name })
                return choice
            }
            case 'native_generation_host_init': return
            case 'native_generation_active': return reportActive ? [status] : []
            case 'native_generation_host_exchange':
                if (!options.onHostExchange) throw new Error('Unexpected host exchange with no sampled hook')
                return options.onHostExchange({ serve: args.serve, preparation: args.preparation === true,
                    ticket: args.ticket, banCharacterset: args.banCharacterset, releaseBanUpdates: args.releaseBanUpdates,
                    releasePreparation: args.releasePreparation === true, answer: args.answer })
            case 'native_generation_reserve_ollama':
                reserveRequests.push(args.request)
                await options.onReserve?.()
                if (options.unsupported) return { unsupported: options.unsupported }
                if ((status.phase === 'completed' && (status.followUp || status.resendChat))
                    || (status.phase === 'cancelled' && status.dispatch === 'none')) {
                    ticket = { epoch: ticket.epoch, sequence: String(Number(ticket.sequence) + 1) }
                    status = { ...initialStatus, ticket, messageId: 'native-answer-' + ticket.sequence }
                    effectsCommitted = outputCommitted = rerollOutputCommitted = executionFinished = false
                }
                return { ticket, ...(options.onEmbeddingPreparation && { localEmbedding: true }),
                    ...(options.recordKeys.length > 0 && { recordKeys: options.recordKeys }),
                    ...(options.banCharacterset && { banCharacterset: options.banCharacterset }),
                    ...(options.preparationOnlyBans && { preparationOnlyBans: true }),
                    ...(options.finishLocalEmbeddingOnStop && { finishLocalEmbeddingOnStop: true }),
                    ...(options.mcpPrompt && { remoteMcp: true }),
                    ...(options.pageCalls && { pageCalls: true }) }
            case 'native_generation_preview_host_exchange':
                previewPorts.push(args)
                if (args.close) options.onPreviewClose?.()
                if (args.close || !options.onHostExchange) return { state: 'closed' }
                return options.onHostExchange({ serve: args.serve, preparation: false, releasePreparation: false, answer: args.answer })
            case 'native_generation_preview':
                previewRequests.push(args.request)
                const result = await options.onPreview?.()
                if (result) return result
                if (options.unsupported) return { unsupported: options.unsupported }
                return args.request.kind === 'prompt' ? { prompt: [{ role: 'user', content: 'Synthetic native prompt' }] }
                    : { body: JSON.stringify({ url: 'synthetic-native-url', body: { messages: [] } }) }
            case 'native_generation_capture_witness': {
                const original = leaseRegistry.get(args.original.token)
                if (!original || original.store !== fixtureStore || original.revision !== args.original.revision
                    || original.lease.revision !== original.revision || !leases.hasNativePersistentRevisionLease(original.lease)
                    || original.lease[leases.nativePersistentRevisionLease] !== args.original.token) {
                    throw new Error('Synthetic native witness requires its live captured lease')
                }
                const metadata = await original.lease.readConversationMetadata(characterId, conversationId)
                if (leaseRegistry.get(args.original.token) !== original || !metadata || metadata.revision !== original.revision
                    || metadata.value.characterId !== characterId || metadata.value.conversationId !== conversationId
                    || metadata.value.conversation.id !== conversationId || !Number.isSafeInteger(metadata.value.totalMessages)
                    || metadata.value.totalMessages < 0) throw new Error('Synthetic native witness metadata is inconsistent')
                return { ticket, originalRevision: original.revision, originalCount: metadata.value.totalMessages, rows: [] }
            }
            case 'native_generation_execute': {
                try {
                    options.onExecute?.()
                    if (options.rejectExecute) throw new Error('Synthetic execute not delivered')
                    if (options.onPreparation) {
                        status = { ...status, phase: 'running' }
                        await options.onPreparation()
                    }
                    if (options.onEmbeddingPreparation) {
                        status = { ...status, phase: 'running' }
                        await options.onEmbeddingPreparation()
                    }
                    const { revision } = await current.raw.commit({ expectedRevision: (await current.raw.readRoot()).revision,
                        unitMutations: [{ type: 'set', key: '["root","statics"]', value: { ...database.statics, messages: 73 } }] })
                    effectsCommitted = true
                    status = { ...status, committedRevision: revision }
                    const continuedMessageId = continuing() ? (await currentContinueBase())?.chatId : undefined
                    if ((options.finishLocalEmbeddingOnStop || options.pageCalls) && status.phase === 'running' && status.cancelDecision === 'user') {
                        return status = { ...status, phase: 'cancelled' }
                    }
                    // Preparation finishing cannot reopen a cancellation accepted while storage was pending.
                    if ((status.phase !== 'reserved' && status.phase !== 'running') || status.cancelDecision !== null) return status
                    // A start trigger's stop keeps its writes and ends the send before dispatch, with no cancel reason.
                    if (options.triggerStop) return status = { ...status, phase: 'cancelled', stopped: true }
                    status = { ...status, phase: 'running', dispatch: 'issued', preparationReady: true,
                        streaming: !!options.onStream, deferStreamingDisplay: !!options.onStream && database.streamingDeferDisplayProcessing,
                        luaRequestNotice: options.luaRequestNotice,
                        ...(continuedMessageId !== undefined && { continuedMessageId }) }
                    if (options.preparationFailure) status = { ...status, phase: 'failed', dispatch: 'none',
                        failure: options.failure ?? { category: 'sdk', stage: 'prepare', field: null, httpStatus: null, sdkMessage: 'Synthetic preparation failure' } }
                    if (status.phase === 'running' && options.onIssued) await options.onIssued()
                    if (options.lostExecuteReply) throw new Error('Synthetic lost execute response')
                    return status
                } finally {
                    executionFinished = true
                }
            }
            case 'native_generation_status':
                observedToolAlerts = args.after?.toolAlerts
                if (args.after && status.phase === 'running') await new Promise<void>(resolve => {
                    wake.push(resolve)
                    nextPoll.resolve()
                    nextPoll = deferred<void>()
                })
                return status
            case 'native_generation_stream':
                if (!options.onStream) throw new Error('Unexpected native streaming read')
                return options.onStream(args.have)
            case 'native_generation_cancel':
                cancelReasons.push(args.reason)
                if (options.holdCancellation) await new Promise<void>(resolve => { cancellationWaiters.push(resolve) })
                if (args.reason === 'user' && status.phase === 'running'
                    && (status.dispatch === 'none' ? options.finishLocalEmbeddingOnStop || options.pageCalls : options.outputLua)) {
                    status = { ...status, cancelDecision: 'user' }
                    publish()
                    return status
                }
                // Before execution the record holds no cancel reason, as a start trigger's stop holds none; only `stopped` differs.
                status = { ...status, phase: 'cancelled', cancelDecision: options.cancelBeforeExecution ? null : status.cancelDecision ?? args.reason }
                publish()
                return status
            case 'native_generation_proof': {
                await options.onProof?.()
                if (options.proofFailure) throw new Error('Synthetic unreadable proof')
                const proof = { ticket, revision: (await current.raw.readRoot()).revision,
                    at: status.phase === 'running' ? 'issued' : status.phase,
                    affectedUnitKeys: [...(effectsCommitted ? ['["root","statics"]'] : []),
                        ...(outputCommitted ? [JSON.stringify(['messages', characterId, conversationId])] : []),
                        ...(rerollOutputCommitted ? [rerollKey] : [])],
                    outputMessageId: outputCommitted ? status.messageId : null,
                    receipts: { normalization: null, effects: [], output: null },
                    idDeltas: [], mappingUnavailable: false, failedWithOutput: status.phase === 'failed' && outputCommitted }
                await options.afterProof?.()
                return proof
            }
            // The TypeScript input stage stores the submitted text in these sends.
            case 'native_script_input':
                return { kind: 'declined', name: 'synthetic' } satisfies import('../storage/nativeInput').NativeInputReply
            default: throw new Error(`Unexpected boundary command: ${command}`)
        }
    })
    boundary.native = true
    const { sendChat } = await import('./index.svelte')
    return {
        current, runtime, database, sendChat, commands, cancelReasons, reserveRequests, previewRequests, previewPorts, options, ticket,
        executionFinished: () => executionFinished,
        status: () => status,
        mcpAnswers, closeMcp,
        observedToolAlerts: () => observedToolAlerts,
        publishToolAlerts(toolAlerts: string[]) {
            status = { ...status, toolAlerts }
            publish()
        },
        publishLuaNotice(phase: 'request' | 'output' | 'outputTrigger', kind: 'error' | 'timeout') {
            const key = ({ request: 'luaRequestNotice', output: 'luaOutputNotice', outputTrigger: 'luaOutputTriggerNotice' } as const)[phase]
            status = { ...status, [key]: { kind } }
            publish()
        },
        publishRegexTimeout() {
            status = { ...status, regexTimeoutNotice: true }
            publish()
        },
        async restoreRunningTicketWithLuaNotices() {
            status = { ...status, phase: 'running', dispatch: 'issued', preparationReady: true,
                regexTimeoutNotice: true,
                luaRequestNotice: { kind: 'error' }, luaOutputNotice: { kind: 'error' }, luaOutputTriggerNotice: { kind: 'error' } }
            current.stores.selectedCharID.set(-1)
            const { alertError } = await import('../alert')
            production.configurePersistentDataRuntime({ nativeGeneration: facade.createNativeGenerationPort(undefined, alertError) })
            reportActive = true
            try { await runtime.initializeActiveWorkingSet(database) }
            finally { reportActive = false }
        },
        releaseCancellation: () => { for (const release of cancellationWaiters.splice(0)) release() },
        async pending() {
            while (!wake.length) await nextPoll.promise
            expect(wake.length).toBeGreaterThan(0)
        },
        finishEmptyChoices(resendChat?: boolean) {
            status = { ...status, phase: 'completed', output: 'emptyChoices', checkpoint: '1', resendChat }
            publish()
        },
        async finish(failed: boolean | 'stale' | 'interrupted' | 'checkpoint' | 'igp' = false, withOutput = true, content = 'Synthetic native reply', followUp?: NativeGenerationStatus['followUp'],
            speech?: NativeGenerationStatus['speech'], resendChat?: boolean) {
            if (withOutput) {
                const metadata = await current.raw.readConversationMetadata(characterId, conversationId)
                const count = metadata!.value.totalMessages
                const base = continuing() ? await currentContinueBase(count) : undefined
                // Native reroll stores the same canonical row in both the message and recovery units.
                const row: Message = { ...base, chatId: status.messageId, data: content, role: 'char' }
                const recovery = metadata!.value.conversation.rerollRecovery
                const deleteCount = continuing() || outputCommitted ? 1 : 0
                const start = count - deleteCount
                const { revision } = await current.raw.commit({ expectedRevision: (await current.raw.readRoot()).revision,
                    conversations: [{ type: 'replace-range', characterId, conversationId,
                        start, deleteCount, messages: [row] }],
                    ...(recovery?.phase === 'generating' && { unitMutations: [{ type: 'set', key: rerollKey, value: {
                        ...recovery, firstOutput: { id: status.messageId, offset: start - recovery.startIndex },
                        outputs: { ...recovery.outputs, [status.messageId]: row },
                    } }] }),
                })
                outputCommitted = true
                rerollOutputCommitted = recovery?.phase === 'generating'
                status = { ...status, output: 'committed', committedRevision: revision }
                if (failed === 'checkpoint') {
                    status = { ...status, checkpoint: '1' }
                    return
                }
            }
            if (failed === 'igp') {
                status = { ...status, speech, ...(options.toolAlerts && { toolAlerts: options.toolAlerts }) }
                return
            }
            // The command reports a stale or interrupted run with the bare category.
            status = failed === 'stale' || failed === 'interrupted'
                ? { ...status, phase: failed, failure: { category: failed, stage: null, field: null, httpStatus: null, sdkMessage: null } }
                : { ...status, phase: failed ? 'failed' : 'completed', followUp, speech, resendChat,
                    ...(withOutput && options.emotions && { emotions: options.emotions }),
                    ...(options.toolAlerts && { toolAlerts: options.toolAlerts }),
                    failure: failed ? options.failure ?? { category: 'http', stage: 'body', field: null, httpStatus: 503, sdkMessage: 'Synthetic provider failure' } : null }
            publish()
        },
        async visibleReply() {
            const source = runtime.getActiveConversationViewportSource()!
            const index = source.snapshot().totalMessages - 1
            await source.ensureRange({ startIndex: index, limit: 1, reason: 'viewport' })
            const row = source.snapshot().rowAt(index)?.message
            return row?.chatId === 'native-answer' ? row.data : undefined
        },
        async storedReply() {
            return (await current.raw.readConversationWindow({ characterId, conversationId,
                anchorMessageId: 'native-answer', before: 0, after: 0, limit: 1 }))?.value.messages
                .find(row => row.chatId === 'native-answer')?.data
        },
        /** Answers a JS send with one Ollama reply. */
        stubProvider(content = 'Synthetic TS reply') {
            return vi.spyOn(globalThis, 'fetch').mockImplementation(async () => new Response(
                JSON.stringify({ model: 'synthetic-model', done: true, message: { role: 'assistant', content } }) + '\n',
                { status: 200, headers: { 'Content-Type': 'application/json' } }))
        },
        async lastStoredMessage() {
            await runtime.flushPendingDataLocally('native-route-last-message')
            const total = (await current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
            return (await current.raw.readConversationWindow({ characterId, conversationId,
                startIndex: total - 1, limit: 1 }))!.value.messages[0]
        },
    }
}

const invalidIgp = { category: 'invalid', stage: 'output', field: 'igp.chatML', httpStatus: null,
    sdkMessage: 'The IGP prompt must use ChatML after parsing.' } satisfies NativeGenerationFailure

function holdIgp(h: Awaited<ReturnType<typeof fixture>>, waitForAnswer = true) {
    const call = deferred<NativeHostExchange>()
    const watcher = deferred<NativeHostExchange>()
    let acknowledged = false
    h.options.pageCalls = true
    h.options.onHostExchange = ({ serve, answer }) => {
        if (!serve) return watcher.promise
        if (!answer) return call.promise
        acknowledged = JSON.parse(answer.text).ok === true
        watcher.resolve({ state: 'closed' })
        return { state: 'closed' }
    }
    return async (content: string, speech?: NativeGenerationStatus['speech']) => {
        await h.finish('igp', true, content, undefined, speech)
        call.resolve({ state: 'call', id: '1', call: { kind: 'igpPrimary', messageId: h.status().messageId,
            outputHash: createHash('sha256').update(content).digest('hex') } })
        if (waitForAnswer) await vi.waitFor(() => expect(acknowledged).toBe(true))
    }
}

async function clickContinue(target: HTMLElement) {
    const { language } = await import('../../lang')
    const menu = target.querySelector('.button-icon-send')!.nextElementSibling as HTMLButtonElement
    menu.click()
    const action = await vi.waitFor(() => {
        const label = [...target.querySelectorAll('span')].find(span => span.textContent === language.continueResponse)
        expect(label?.parentElement).toBeDefined()
        expect(label!.parentElement!.classList.contains('text-textcolor2')).toBe(false)
        return label!.parentElement!
    })
    action.click()
}

function countedTokenTexts(): string[] {
    return boundary.invoke.mock.calls.flatMap(([command, args]) =>
        command === 'tokenize_batch' && args.request.mode === 'count' ? args.request.texts : [])
}

async function openMessageEditor(h: Awaited<ReturnType<typeof fixture>>, popup = false, beforeOpen?: () => void, index = 4999) {
    const { current, runtime } = h
    current.database.getDatabase().risunestChatEditPopup = popup
    const { createSelectedConversationOperations } = await import('../selectedConversationOperations')
    const { default: Chat } = await import('../../lib/ChatScreens/Chat.svelte')
    const source = runtime.getActiveConversationViewportSource()!
    await source.ensureRange({ startIndex: index, limit: 1, reason: 'viewport' })
    const snapshot = source.snapshot()
    const row = snapshot.rowAt(index)!
    expect(row).toBeDefined()
    const operations = createSelectedConversationOperations({
        captureSelectedConversationTarget: () => runtime.captureSelectedConversationTarget(),
        acquireCompleteConversation: (reason, target) => runtime.acquireCompleteConversation(reason, target),
        captureWindowedMessageMutation: (target, index, evidence) => runtime.captureWindowedMessageMutation(target, index, evidence),
        getCurrentSession: () => runtime.getActiveConversationSession(),
        getCurrentViewportSource: () => runtime.getActiveConversationViewportSource(),
        captureCurrent: () => {
            const character = current.database.getDatabase().characters[get(current.stores.selectedCharID)]
            const conversation = character?.chats[character.chatPage]
            return character && conversation ? { character, conversation } : null
        },
    })
    const target = document.createElement('div')
    document.body.append(target)
    mounted = current.svelte.mount(Chat, { target, props: {
        message: row.message.data, name: 'Synthetic owner', character: current.stores.createSimpleCharacter(current.selected()), role: row.message.role,
        idx: row.absoluteIndex, totalLength: snapshot.totalMessages, isLastMemory: false,
        viewportRow: row, viewportSourceToken: snapshot.sourceToken, selectedConversationOperations: operations,
        captureViewportTarget: () => null,
    } })
    const editButton = await vi.waitFor(() => {
        const button = target.querySelector<HTMLButtonElement>('.button-icon-edit')
        expect(button).not.toBeNull()
        return button!
    })
    beforeOpen?.()
    editButton.click()
    let editorTarget = target
    let save = () => editButton.click()
    if (popup) {
        boundary.mobile = true
        const { textEditorPopup } = await import('../gui/textEditorPopup.svelte')
        const { default: Popup } = await import('../../lib/Others/TextEditorPopup.svelte')
        expect(textEditorPopup.request).not.toBeNull()
        editorTarget = document.createElement('div')
        document.body.append(editorTarget)
        popupMounted = current.svelte.mount(Popup, { target: editorTarget, props: { request: textEditorPopup.request! } })
        await current.svelte.tick()
        const { language } = await import('../../lang')
        save = () => [...editorTarget.querySelectorAll('button')].find(button => button.textContent?.trim() === language.risuNest.textEditor.save)!.click()
    }
    const editor = await vi.waitFor(() => {
        const element = editorTarget.querySelector<HTMLTextAreaElement>('textarea')
        expect(element).not.toBeNull()
        return element!
    })
    const input = (value: string) => {
        editor.value = value
        editor.dispatchEvent(new Event('input', { bubbles: true }))
    }
    return { target: editorTarget, editor, input, save }
}

function holdEditorRevision(h: Awaited<ReturnType<typeof fixture>>) {
    let enter!: () => void
    let resume!: () => void
    const entered = new Promise<void>(resolve => { enter = resolve })
    const wait = new Promise<void>(resolve => { resume = resolve })
    const hold = () => {
        const acquire = h.runtime.store.acquireRevision.bind(h.runtime.store)
        vi.spyOn(h.runtime.store, 'acquireRevision').mockImplementationOnce(async revision => {
            enter()
            await wait
            return acquire(revision)
        })
    }
    return { entered, hold, resume }
}

async function storedEditedRow(h: Awaited<ReturnType<typeof fixture>>) {
    return (await h.current.raw.readConversationWindow({ characterId, conversationId,
        startIndex: 4999, limit: 1 }))!.value.messages[0].data
}

function stubClaudeProvider(content = 'Synthetic TS reply') {
    return vi.mocked(tauriFetch).mockImplementation(async () => Response.json({
        content: [{ type: 'text', text: content }],
    }))
}

function expectedMonthNames() {
    const months = Array.from({ length: 12 }, (_, index) => new Date(2000, index, 15))
    return {
        short: months.map(date => date.toLocaleDateString(undefined, { month: 'short' })),
        long: months.map(date => date.toLocaleDateString(undefined, { month: 'long' })),
    }
}

describe('ordinary native Send', () => {
    it('finishes TypeScript Hanurai inference and caches documents after Stop without requesting a reply', async () => {
        const h = await fixture({ messageCount: 6, hypaV3: true })
        boundary.native = false
        h.database.hypaV3 = false
        h.database.hanuraiEnable = true
        const tensor = (texts: string[]) => ({ data: Float32Array.from(texts.flatMap(() => [1, 0])) })
        const transformerCache = deferred<ReturnType<typeof tensor>>()
        const extract = vi.fn(async (texts: string[]) => tensor(texts)).mockImplementationOnce(() => transformerCache.promise)
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        const provider = h.stubProvider()
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        void sending.catch(() => {})
        try {
            const documents = await vi.waitFor(() => {
                expect(extract).toHaveBeenCalledOnce()
                const texts = extract.mock.calls[0][0]
                expect(texts).not.toHaveLength(0)
                expect(texts.every(text => text.startsWith('search_document: '))).toBe(true)
                return texts
            })
            controller.abort()
            transformerCache.resolve(tensor(documents))
            await expect(sending).resolves.toBe(false)

            const queries = extract.mock.calls.slice(1).flatMap(([texts]) => texts)
            expect(queries).toHaveLength(3)
            expect(queries.every(text => text.startsWith('search_query: '))).toBe(true)
            const { hypaCacheKeys, hypaEmbeddingIdentity } = await import('./memory/hypaCacheKey')
            const { getHypaEmbeddingCache } = await import('../storage/hypaEmbeddingCache')
            const identity = hypaEmbeddingIdentity('MiniLM')
            const keys = await hypaCacheKeys(documents.map(content => ({ producer: 'hypa-v1-text', content, identity })))
            const cached = await getHypaEmbeddingCache().read(keys)
            expect(keys.map(key => Array.from(cached.get(key)?.vector ?? []))).toEqual(documents.map(() => [1, 0]))
            expect(provider).not.toHaveBeenCalled()
        } finally {
            controller.abort()
            transformerCache.resolve({ data: new Float32Array() })
            await sending.catch(() => {})
        }
    })

    it.each(['finish', 'renderer loss'] as const)('keeps the native Hanurai Stop soft until %s', async action => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const tensor = { data: new Float32Array([1, 0]) }
        const inference = deferred<typeof tensor>()
        const extract = vi.fn(async (_texts: string[]) => tensor).mockImplementationOnce(() => inference.promise)
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        h.options.onEmbeddingPreparation = () => prepared.promise
        h.options.finishLocalEmbeddingOnStop = true
        const texts = ['search_document: synthetic memory', 'search_query: synthetic question', 'search_query: earlier question']
        const request = (index: number): NativeHostExchange => ({ state: 'call', id: String(index + 1),
            call: { kind: 'embed', model: 'MiniLM', texts: [texts[index]] } })
        const answers: NativeHostAnswerPart[] = []
        let scopedRelease = false
        h.options.onHostExchange = ({ preparation, releasePreparation, releaseBanUpdates, serve, answer }) => {
            expect(preparation).toBe(true)
            if (releaseBanUpdates) return { state: 'closed' }
            if (releasePreparation) {
                scopedRelease = true
                prepared.resolve()
                watcher.resolve({ state: 'closed' })
                return { state: 'closed' }
            }
            if (!serve) return watcher.promise
            if (!answer) return request(0)
            answers.push(answer)
            if (answers.length < texts.length) return request(answers.length)
            prepared.resolve()
            return { state: 'closed' }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(extract).toHaveBeenCalledOnce())
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            expect(h.status()).toMatchObject({ phase: 'running', dispatch: 'none', cancelDecision: 'user' })
            if (action === 'renderer loss') {
                window.dispatchEvent(new Event('pagehide'))
                await vi.waitFor(() => expect(scopedRelease).toBe(true))
            }
            inference.resolve(tensor)
            if (action === 'finish') await vi.waitFor(() => expect(answers).toHaveLength(texts.length))
            await expect(sending).resolves.toBe(false)
            const { runEmbedding } = await import('./transformers')
            await runEmbedding(['synthetic mutex check'], 'Xenova/all-MiniLM-L6-v2', 'wasm')
            expect(extract.mock.calls.slice(0, -1).map(([batch]) => batch)).toEqual(
                (action === 'finish' ? texts : texts.slice(0, 1)).map(text => [text]),
            )
            expect(answers.map(answer => [answer.id, JSON.parse(answer.text).ok])).toEqual(
                action === 'finish' ? texts.map((_, index) => [String(index + 1), true]) : [],
            )
            expect(h.cancelReasons).toEqual(['user'])
            expect(h.status()).toMatchObject({ phase: 'cancelled', dispatch: 'none' })
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            controller.abort()
            inference.resolve(tensor)
            prepared.resolve()
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
        }
    })

    it('rejects an inherited model key before local inference', async () => {
        const h = await fixture({ messageCount: 2 })
        const { startNativeEmbeddingHost } = await import('./nativePluginHost')
        const watcher = deferred<NativeHostExchange>()
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (answer) return { state: 'closed' }
            return { state: 'call', id: '1', call: { kind: 'embed', model: 'constructor', texts: ['synthetic query'] } } as unknown as NativeHostExchange
        }
        const host = startNativeEmbeddingHost(h.ticket, { assertCurrent() {} })
        try {
            await expect(host.finished).rejects.toThrow('Invalid native preparation embedding call')
            expect(transformer.pipeline).not.toHaveBeenCalled()
        } finally {
            host.stop()
            watcher.resolve({ state: 'closed' })
        }
    })

    it.each([
        ['MiniLM', 'Xenova/all-MiniLM-L6-v2', 'wasm'],
        ['nomic', 'nomic-ai/nomic-embed-text-v1.5', 'wasm'],
        ['bgeM3KoGPU', 'HyperBlaze/BGE-m3-ko', 'webgpu'],
    ] as const)('serves negotiated %s before Issued and sends the tensor width and ordered values', async (model, repo, device) => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const documentTexts = ['first synthetic memory', 'middle synthetic memory', 'last synthetic memory']
        const queryTexts = ['synthetic query']
        const requests = [documentTexts, queryTexts].map((texts, index) => ({
            state: 'call', id: String(index + 1), call: { kind: 'embed', model, texts },
        }) satisfies NativeHostExchange)
        const vectors = [[0, 1, 1, 0, -1, 0], [1, 0]]
        const extract = vi.fn()
            .mockResolvedValueOnce({ data: new Float32Array(vectors[0]) })
            .mockResolvedValueOnce({ data: new Float32Array(vectors[1]) })
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        const answers: NativeHostAnswerPart[] = []
        h.options.onEmbeddingPreparation = () => prepared.promise
        h.options.onHostExchange = ({ preparation, serve, answer }) => {
            expect(preparation).toBe(true)
            if (!serve) return watcher.promise
            expect(h.status().dispatch).toBe('none')
            expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ ticket: h.ticket, characterId, conversationId, state: 'holding' }])
            if (!answer) return requests[0]
            answers.push(answer)
            if (answers.length < requests.length) return requests[answers.length]
            prepared.resolve()
            return { state: 'closed' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            expect(h.reserveRequests[0].host.localMiniLM).toBe(true)
            expect(h.commands.indexOf('native_generation_capture_witness')).toBeLessThan(h.commands.indexOf('native_generation_host_exchange'))
            expect(extract.mock.calls).toEqual(
                [documentTexts, queryTexts].map(texts => [texts, { pooling: 'mean', normalize: true }]),
            )
            expect(transformer.pipeline).toHaveBeenCalledExactlyOnceWith('feature-extraction', repo,
                expect.objectContaining({ dtype: 'q8', device }))
            expect(answers).toHaveLength(2)
            for (const [index, answer] of answers.entries()) {
                expect(answer).toMatchObject({ id: requests[index].id, index: 0, last: true })
                const buffer = Buffer.alloc(vectors[index].length * Float32Array.BYTES_PER_ELEMENT)
                vectors[index].forEach((value, offset) => buffer.writeFloatLE(value, offset * Float32Array.BYTES_PER_ELEMENT))
                expect(JSON.parse(answer.text)).toEqual({ ok: true, value: { dimensions: 2, data: buffer.toString('base64') } })
            }
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            prepared.resolve()
            watcher.resolve({ state: 'closed' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each(['Stop', 'renderer loss'] as const)('cancels held MiniLM inference on %s and drops the late answer', async action => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const inference = deferred<{ data: Float32Array }>()
        const extract = vi.fn(() => inference.promise)
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        h.options.onEmbeddingPreparation = () => prepared.promise
        const answers: NativeHostAnswerPart[] = []
        let releaseAttempts = 0
        h.options.onHostExchange = ({ preparation, releasePreparation, releaseBanUpdates, serve, answer }) => {
            expect(preparation).toBe(true)
            if (releaseBanUpdates) return { state: 'closed' }
            if (releasePreparation) {
                expect(serve).toBe(false)
                if (++releaseAttempts === 1) throw new Error('Synthetic release IPC lost before delivery')
                h.options.preparationFailure = true
                prepared.resolve()
                watcher.resolve({ state: 'closed' })
                return { state: 'closed' }
            }
            if (!serve) return watcher.promise
            if (answer) { answers.push(answer); return { state: 'closed' } }
            return { state: 'call', id: '1', call: { kind: 'embed', model: 'MiniLM', texts: ['held synthetic query'] } }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(extract).toHaveBeenCalledOnce())
            if (action === 'Stop') {
                controller.abort()
                await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
                prepared.resolve()
                await expect(sending).resolves.toBe(false)
            } else {
                const lost = expect(sending).rejects.toThrow('Synthetic preparation failure')
                window.dispatchEvent(new Event('pagehide'))
                await vi.waitFor(() => expect(releaseAttempts).toBe(2))
                await lost
                expect(h.cancelReasons).toEqual([])
            }
            inference.resolve({ data: new Float32Array([1, 0]) })
            // A second inference must leave the shared mutex before checking the late answer.
            const { runEmbedding } = await import('./transformers')
            await runEmbedding(['synthetic next query'], 'Xenova/all-MiniLM-L6-v2', 'wasm')
            expect(answers).toEqual([])
            expect(await h.storedReply()).toBeUndefined()
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        } finally {
            controller.abort()
            prepared.resolve()
            inference.resolve({ data: new Float32Array([1, 0]) })
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
        }
    })

    it('finishes the MiniLM calls native marks finishOnStop after a Stop that stops the other calls', async () => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const tensor = { data: new Float32Array([1, 0]) }
        const inference = deferred<typeof tensor>()
        const extract = vi.fn(async (_texts: string[]) => tensor).mockImplementationOnce(() => inference.promise)
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        h.options.onEmbeddingPreparation = () => prepared.promise
        // A start trigger's similarity search: its documents, then its query.
        const texts = ['synthetic trigger document', 'synthetic trigger query']
        const request = (index: number): NativeHostExchange => ({ state: 'call', id: String(index + 1),
            call: { kind: 'embed', model: 'MiniLM', texts: [texts[index]], finishOnStop: true } })
        const answers: NativeHostAnswerPart[] = []
        h.options.onHostExchange = ({ preparation, serve, answer }) => {
            expect(preparation).toBe(true)
            if (!serve) return watcher.promise
            if (!answer) return request(0)
            answers.push(answer)
            if (answers.length < texts.length) return request(answers.length)
            prepared.resolve()
            return { state: 'closed' }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(extract).toHaveBeenCalledOnce())
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            inference.resolve(tensor)
            await vi.waitFor(() => expect(answers.map(answer => [answer.id, JSON.parse(answer.text).ok])).toEqual([['1', true], ['2', true]]))
            await expect(sending).resolves.toBe(false)
            expect(extract.mock.calls.map(([batch]) => batch)).toEqual(texts.map(text => [text]))
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            controller.abort()
            inference.resolve(tensor)
            prepared.resolve()
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
        }
    })

    it('serves a Lua output MiniLM query after dispatch and navigation without changing the reply owner', async () => {
        const other = 'other-synthetic-character'
        const h = await fixture({ messageCount: 2, extraCharacters: [{ characterId: other, conversationId: 'other-synthetic-chat' }] })
        const output = deferred<NativeHostExchange>()
        const answers: NativeHostAnswerPart[] = []
        transformer.pipeline.mockResolvedValue(async () => ({ data: new Float32Array([1, 0]) }))
        stubEmbeddingCache()
        h.options.onEmbeddingPreparation = async () => {}
        h.options.onHostExchange = ({ preparation, serve, answer, releasePreparation }) => {
            expect(preparation).toBe(true)
            if (releasePreparation) return { state: 'closed' }
            if (!serve) return new Promise(() => {})
            if (!answer) return output.promise
            answers.push(answer)
            return { state: 'closed' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            const otherIndex = h.current.database.getDatabase().characters.findIndex(value => value.chaId === other)
            await expect(h.current.characters.changeChar(otherIndex)).resolves.toBe(true)
            output.resolve({ state: 'call', id: '3', call: { kind: 'embed', model: 'MiniLM', texts: ['synthetic output'], finishOnStop: true } })
            await vi.waitFor(() => expect(answers.map(answer => [answer.id, JSON.parse(answer.text)])).toEqual([
                ['3', { ok: true, value: { dimensions: 2, data: 'AACAPwAAAAA=' } }],
            ]))
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.runtime.captureSelectedConversationTarget()?.characterId).toBe(other)
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            output.resolve({ state: 'closed' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('preserves an Issued reply when the MiniLM preparation port closed before renderer loss', async () => {
        const h = await fixture({ messageCount: 2 })
        const returnIssued = deferred<void>()
        let acknowledgedRelease = false
        h.options.onEmbeddingPreparation = async () => {}
        h.options.onIssued = () => returnIssued.promise
        h.options.onHostExchange = ({ preparation, releasePreparation, serve }) => {
            expect(preparation).toBe(true)
            if (releasePreparation) {
                expect(serve).toBe(false)
                acknowledgedRelease = true
            }
            return { state: 'closed' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await vi.waitFor(() => expect(h.status().dispatch).toBe('issued'))
            expect(h.executionFinished()).toBe(false)
            window.dispatchEvent(new Event('pagehide'))
            await vi.waitFor(() => {
                expect(h.cancelReasons).toEqual([])
                expect(acknowledgedRelease).toBe(true)
            })
            returnIssued.resolve()
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(transformer.pipeline).not.toHaveBeenCalled()
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            returnIssued.resolve()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each(['inference error', 'nonfinite tensor'] as const)('returns a bounded MiniLM failure to native for %s', async scenario => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const message = scenario === 'inference error' ? 'Synthetic model unavailable' : 'Invalid MiniLM embedding value'
        const extract = vi.fn()
        if (scenario === 'inference error') extract.mockRejectedValue(new Error(message))
        else extract.mockResolvedValue({ data: new Float32Array([1, Number.NaN]) })
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        h.options.onEmbeddingPreparation = () => prepared.promise
        const answers: unknown[] = []
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (!answer) return { state: 'call', id: '1', call: { kind: 'embed', model: 'MiniLM', texts: ['synthetic query'] } }
            answers.push(JSON.parse(answer.text))
            h.options.preparationFailure = true
            prepared.resolve()
            return { state: 'closed' }
        }
        const provider = h.stubProvider()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        const failed = expect(sending).rejects.toThrow('Synthetic preparation failure')
        try {
            await failed
            expect(answers).toEqual([{ ok: false, message }])
            expect(h.status().dispatch).toBe('none')
            expect(await h.storedReply()).toBeUndefined()
            expect(provider).not.toHaveBeenCalled()
        } finally {
            prepared.resolve()
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
        }
    })

    it.each([
        { kind: 'error', delivery: 'issued' },
        { kind: 'error', delivery: 'status poll' },
        { kind: 'timeout', delivery: 'status poll' },
        { kind: 'timeout', delivery: 'terminal execute response' },
    ] as const)('shows one nonfatal Lua request notice for $kind from the $delivery', async ({ kind, delivery }) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const expected = kind === 'error'
            ? { type: 'error', msg: language.risuNest.luaRequestError }
            : { type: 'toast', msg: language.risuNest.scriptTimeout }
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: unknown[] = []
        const regexTimeout = { type: 'toast', msg: language.regexScriptTimeout }
        const combined = { type: 'toast', msg: `${language.risuNest.scriptTimeout} ${language.regexScriptTimeout}` }
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.msg === expected.msg || alert.msg === regexTimeout.msg || alert.msg === combined.msg) seen.push(alert)
        })
        const rapid = delivery === 'terminal execute response'
        if (delivery !== 'status poll') h.options.luaRequestNotice = { kind }
        if (rapid) h.options.onIssued = () => {
            h.publishRegexTimeout()
            return h.finish()
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            if (!rapid) {
                await h.pending()
                if (delivery === 'status poll') h.publishLuaNotice('request', kind)
                await vi.waitFor(() => expect(seen).toEqual([expected]))
                await h.pending()
                const polls = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_status')
                expect(polls.at(-1)?.[1]?.after?.luaRequestNotice).toEqual({ kind })
                expect(await h.storedReply()).toBeUndefined()
                alerts.set({ type: 'none', msg: '' })
                if (delivery === 'status poll') {
                    h.publishRegexTimeout()
                    await vi.waitFor(() => expect(seen).toEqual([expected, regexTimeout]))
                    await h.pending()
                    const latest = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_status').at(-1)
                    expect(latest?.[1]?.after?.regexTimeoutNotice).toBe(true)
                }
                await h.finish()
            }
            await expect(sending).resolves.toBe(true)
            if (rapid) {
                expect(get(alerts)).toEqual(combined)
                expect(seen).toEqual([combined])
            } else expect(seen).toEqual(delivery === 'issued' ? [expected] : [expected, regexTimeout])
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            unsubscribe()
            alerts.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        { kind: 'error', delivery: 'status poll' },
        { kind: 'timeout', delivery: 'terminal execute response' },
    ] as const)('shows the Lua output $kind once, independently of the request notice, from the $delivery', async ({ kind, delivery }) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const requestNotice = { type: 'error', msg: language.risuNest.luaRequestError }
        const outputNotice = kind === 'error'
            ? { type: 'error', msg: language.risuNest.luaOutputError }
            : { type: 'toast', msg: language.risuNest.scriptTimeout }
        const alerts = h.current.stores.alertStore
        const dismiss = () => alerts.set({ type: 'none', msg: '' })
        dismiss()
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.msg === requestNotice.msg || alert.msg === outputNotice.msg) seen.push(alert)
        })
        const rapid = delivery === 'terminal execute response'
        h.options.luaRequestNotice = { kind: 'error' }
        if (rapid) h.options.onIssued = async () => {
            h.publishLuaNotice('output', kind)
            await h.finish()
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            if (rapid) await expect(sending).resolves.toBe(true)
            else await h.pending()
            await vi.waitFor(() => expect(seen).toEqual([requestNotice]))
            dismiss()
            if (!rapid) h.publishLuaNotice('output', kind)
            await vi.waitFor(() => expect(seen).toEqual([requestNotice, outputNotice]))
            dismiss()
            if (!rapid) {
                await h.pending()
                const polls = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_status')
                expect(polls.at(-1)?.[1]?.after).toMatchObject({ luaRequestNotice: { kind: 'error' }, luaOutputNotice: { kind } })
                await h.finish()
                await expect(sending).resolves.toBe(true)
            }
            expect(seen).toEqual([requestNotice, outputNotice])
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            unsubscribe()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            while (alerts.hasDialogs()) {
                await vi.waitFor(() => expect(alerts.dialogVisible()).toBe(true))
                dismiss()
            }
            alerts.clearStatus()
        }
    })

    it('shows separate editOutput and onOutput errors once for the same Send', async () => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const editOutput = { type: 'error', msg: language.risuNest.luaOutputError }
        const onOutput = { type: 'error', msg: language.risuNest.luaOutputTriggerError }
        const alerts = h.current.stores.alertStore
        const dismiss = () => alerts.set({ type: 'none', msg: '' })
        dismiss()
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.msg === editOutput.msg || alert.msg === onOutput.msg) seen.push(alert)
        })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            h.publishLuaNotice('output', 'error')
            h.publishLuaNotice('outputTrigger', 'error')
            await vi.waitFor(() => expect(seen).toEqual([editOutput]))
            dismiss()
            await vi.waitFor(() => expect(seen).toEqual([editOutput, onOutput]))
            dismiss()
            await h.pending()
            const polls = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_status')
            expect(polls.at(-1)?.[1]?.after).toMatchObject({
                luaOutputNotice: { kind: 'error' }, luaOutputTriggerNotice: { kind: 'error' },
            })
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(seen).toEqual([editOutput, onOutput])
            expect(alerts.hasDialogs()).toBe(false)
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            unsubscribe()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            while (alerts.hasDialogs()) {
                await vi.waitFor(() => expect(alerts.dialogVisible()).toBe(true))
                dismiss()
            }
            alerts.clearStatus()
        }
    })

    it('adopts a restored native ticket without replaying its notices or following its reply', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type !== 'none') seen.push(alert) })
        try {
            await h.restoreRunningTicketWithLuaNotices()
            await h.pending()
            const polls = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_status')
            expect(polls.at(-1)?.[1]?.after).toMatchObject({
                luaRequestNotice: { kind: 'error' }, luaOutputNotice: { kind: 'error' }, luaOutputTriggerNotice: { kind: 'error' },
                regexTimeoutNotice: true,
            })
            await h.finish(false, true, 'Synthetic native reply', { kind: 'continue', usedContinueTokens: 8, unfinished: true })
            await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toEqual([]))
            expect(await h.storedReply()).toBe('Synthetic native reply')
            expect(h.reserveRequests).toEqual([])
            expect(seen).toEqual([])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            unsubscribe()
        }
    })

    it('queues only new tool alerts on a restored Send before adopting its partial reply', async () => {
        const h = await fixture({ messageCount: 2 })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: string[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type === 'error') seen.push(alert.msg) })
        const earlier = 'Synthetic earlier round'
        const first = 'Synthetic resumed round'
        const last = 'Synthetic failed follow-up'
        try {
            h.publishToolAlerts([earlier])
            await h.restoreRunningTicketWithLuaNotices()
            await h.pending()
            expect(seen).toEqual([])
            h.publishToolAlerts([earlier, first])
            await h.pending()
            expect(seen).toEqual([first])
            alerts.set({ type: 'none', msg: '' })
            await alerts.idle()
            let atProof: string[] = []
            h.options.onProof = async () => { atProof = [...seen] }
            h.options.toolAlerts = [earlier, first, last]
            await h.finish(false, true, 'Synthetic partial reply')
            await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toEqual([]))
            expect(atProof).toEqual([first, last])
            expect(await h.storedReply()).toBe('Synthetic partial reply')
            expect(h.reserveRequests).toEqual([])
        } finally {
            if (h.status().phase === 'running') {
                await h.finish(true, false)
                await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toEqual([]))
            }
            unsubscribe()
            alerts.set({ type: 'none', msg: '' })
        }
    })

    it('adopts the first choice before a restored plugin reads the conversation', async () => {
        const h = await fixture({ messageCount: 2 })
        const { handoffNativePluginHost } = await import('./nativePluginHost')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const { loadedStore } = h.current.stores
        const loaded = get(loadedStore)
        const handler = async (text: string) => text + await h.visibleReply()
        const answers: NativeHostAnswerPart[] = []
        const controller = new AbortController()
        let handedOff = false
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!handedOff) {
                handedOff = true
                return { state: 'idle' }
            }
            if (!serve) return new Promise(() => {})
            if (answer) { answers.push(answer); return { state: 'closed' } }
            return { state: 'call', id: '2', call: { kind: 'script', mode: 'editoutput', text: 'B', processedChoice: 'A!' } }
        }
        api.addRisuScriptHandler('editoutput', handler)
        try {
            await h.restoreRunningTicketWithLuaNotices()
            await h.pending()
            expect(await h.current.characters.changeChar(0)).toBe(true)
            await h.runtime.flushPendingDataLocally('restored-character-activation')
            expect(h.cancelReasons).toEqual([])
            await h.finish('checkpoint', true, 'A!')
            loadedStore.set(true)
            await handoffNativePluginHost(h.ticket, controller.signal)
            expect(answers.map(answer => JSON.parse(answer.text))).toEqual([{ ok: true, value: 'BA!' }])
        } finally {
            controller.abort()
            loadedStore.set(loaded)
            api.removeRisuScriptHandler('editoutput', handler)
            if (h.status().phase === 'running') await h.finish(false, false)
        }
        await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toEqual([]))
    })

    it('resumes the visible preview from the last applied cursor and keeps it until the reply projects', async () => {
        const h = await fixture({ messageCount: 2 })
        const { acknowledgeNativeLiveReply, getNativeLiveReply, watchNativeLiveReplyTarget } = await import('./nativeLiveReply.svelte')
        const { isConversationStreaming } = await import('../storage/streamingConversationRegistry')
        const { STREAMING_DISPLAY_INTERVAL_MS } = await import('./streamingDisplayScheduler')
        h.database.useStreaming = true
        h.database.streamingDisplayOptimizationMode = 'balanced'
        h.database.streamingDeferDisplayProcessing = true
        const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const show = (value: DocumentVisibilityState) => {
            visibility.mockReturnValue(value)
            document.dispatchEvent(new Event('visibilitychange'))
        }
        // The Android shell reports a page only the always-keep-running option keeps visible.
        const { PAGE_HIDDEN_EVENT } = await import('../pageVisibility')
        const shellHidden = (hidden: boolean) =>
            window.dispatchEvent(new CustomEvent(PAGE_HIDDEN_EVENT, { detail: { hidden } }))
        const reads: {
            have: string | undefined
            resolve: (update: NativeGenerationStreamUpdate) => void
            reject: (reason: Error) => void
            started: number
        }[] = []
        h.options.onStream = have => new Promise((resolve, reject) => {
            reads.push({ have, resolve, reject, started: Date.now() })
        })
        const read = async (index: number, have?: string) => vi.waitFor(() => {
            expect(reads).toHaveLength(index + 1)
            expect(reads[index].have).toBe(have)
            return reads[index]
        })
        const preview = () => getNativeLiveReply(characterId, conversationId)
        const display = async (sequence: string, text: string) => {
            await vi.waitFor(() => expect(preview()).toMatchObject({ sequence, text }))
            acknowledgeNativeLiveReply(characterId, conversationId, h.ticket, sequence)
        }
        let unwatch: (() => void) | undefined = watchNativeLiveReplyTarget(characterId, conversationId)
        let unwatchOther: (() => void) | undefined
        let unwatchReturned: (() => void) | undefined
        let releaseProof!: () => void
        const heldProof = new Promise<void>(resolve => { releaseProof = resolve })
        let terminalProof = false
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            expect(preview()).toMatchObject({ sequence: '0', messageId: 'native-answer', mode: 'balanced', deferDisplay: true })
            h.database.streamingDeferDisplayProcessing = false
            expect(isConversationStreaming(conversationId)).toBe(true)
            expect(h.current.selected().chats[0].isStreaming).not.toBe(true)
            expect(await h.storedReply()).toBeUndefined()
            expect(getNativeLiveReply('other-character', conversationId)).toBeUndefined()
            const first = await read(0)
            const firstAppliedAt = Date.now()
            first.resolve({ sequence: '1', keep: 0, append: 'A😀', closed: false })
            await vi.waitFor(() => expect(preview()?.text).toBe('A😀'))
            // Model a bounded display projection that takes longer than the pacing interval.
            const waitingForDisplay = performance.now()
            await vi.waitFor(() => {
                expect(performance.now() - waitingForDisplay).toBeGreaterThan(STREAMING_DISPLAY_INTERVAL_MS)
                expect(reads).toHaveLength(1)
            }, { timeout: 500 })
            await display('1', 'A😀')
            const second = await read(1, '1')
            expect(preview()?.text).toBe('A😀')
            expect(second.started - firstAppliedAt).toBeGreaterThanOrEqual(STREAMING_DISPLAY_INTERVAL_MS)
            show('hidden')
            second.resolve({ sequence: '2', keep: 3, append: ' stale', closed: false })
            await h.current.svelte.tick()
            unwatch()
            unwatch = undefined
            unwatchOther = watchNativeLiveReplyTarget(characterId, 'other-chat')
            show('visible')
            await h.current.svelte.tick()
            expect(reads).toHaveLength(2)
            expect(preview()).toMatchObject({ sequence: '1', text: 'A😀' })

            unwatchOther()
            unwatchOther = undefined
            unwatchReturned = watchNativeLiveReplyTarget(characterId, conversationId)
            const rejected = await read(2, '1')
            // A lost answer can advance native's delivered sequence. Retry the last applied cursor.
            rejected.reject(new Error('Synthetic lost stream reply'))
            const reset = await read(3, '1')
            reset.resolve({ sequence: '3', keep: 0, append: '', closed: false })
            await display('3', '')
            const offScreen = await read(4, '3')
            shellHidden(true)
            offScreen.resolve({ sequence: '4', keep: 0, append: ' stale', closed: false })
            await h.current.svelte.tick()
            expect(reads).toHaveLength(5)
            expect(preview()).toMatchObject({ sequence: '3', text: '' })
            shellHidden(false)
            const delta = await read(5, '3')
            delta.resolve({ sequence: '4', keep: 0, append: 'A😀', closed: false })
            await display('4', 'A😀')
            const suffix = await read(6, '4')
            suffix.resolve({ sequence: '5', keep: 3, append: ' final', closed: false })
            await display('5', 'A😀 final')
            const closing = await read(7, '5')
            closing.resolve({ sequence: '0', keep: 0, append: '', closed: true })

            h.options.onProof = async () => {
                terminalProof = true
                await heldProof
            }
            await h.finish(false, true, 'A😀 final')
            await vi.waitFor(() => expect(terminalProof).toBe(true))
            expect(await h.visibleReply()).toBeUndefined()
            expect(preview()).toMatchObject({ sequence: '5', text: 'A😀 final', deferDisplay: true })
            expect(reads).toHaveLength(8)
            releaseProof()
            await expect(sending).resolves.toBe(true)
            expect(await h.visibleReply()).toBe('A😀 final')
            expect(preview()).toBeUndefined()
            expect(isConversationStreaming(conversationId)).toBe(false)
            expect(h.cancelReasons).toEqual([])
        } finally {
            shellHidden(false)
            if (reads.length > 0) reads.at(-1)!.resolve({ sequence: '0', keep: 0, append: '', closed: true })
            unwatchReturned?.()
            unwatchOther?.()
            unwatch?.()
            releaseProof()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        { name: 'native, windowed selection', complete: false, historyLimit: false, nativeReply: true, triesNative: true, cbs: false },
        { name: 'native, complete selection', complete: true, historyLimit: false, nativeReply: true, triesNative: true, cbs: false },
        { name: 'native, CBS input from a bounded HypaV3 selection', complete: false, historyLimit: false, nativeReply: true, triesNative: true, cbs: true },
        { name: 'refusal with the history option off', complete: false, historyLimit: false, nativeReply: false, triesNative: true, cbs: false },
        { name: 'native with the history option on', complete: false, historyLimit: true, nativeReply: true, triesNative: true, cbs: false },
        { name: 'TypeScript after native declines the history option', complete: false, historyLimit: true, nativeReply: false, triesNative: true, cbs: false },
        { name: 'native, direct Claude', complete: false, historyLimit: true, nativeReply: true, triesNative: true, cbs: false, claude: true },
        { name: 'native, OpenAI-compatible Custom API', complete: false, historyLimit: false, nativeReply: true, triesNative: true, cbs: false, openAi: true },
        { name: 'native, supported binding with different root mirrors', complete: false, historyLimit: true, nativeReply: true, triesNative: true, cbs: false, boundFormat: 'openai' },
        { name: 'native, Anthropic Messages Custom API binding', complete: false, historyLimit: true, nativeReply: true, triesNative: true, cbs: false, boundFormat: 'anthropic' },
        { name: 'native, Mistral Custom API binding', complete: false, historyLimit: true, nativeReply: true, triesNative: true, cbs: false, boundFormat: 'mistral' },
        { name: 'TypeScript, unsupported binding with supported root mirrors', complete: false, historyLimit: false, nativeReply: false, triesNative: false, cbs: false, boundFormat: 'nanogpt' },
    ])('stores the user row and reply from the screen Send button ($name)', async ({ complete, historyLimit, nativeReply, triesNative, cbs, openAi, claude, boundFormat }) => {
        const messageCount = 96
        const h = await fixture({ messageCount, hypaV3: cbs })
        let bound: string | undefined
        if (claude) h.database.aiModel = 'claude-sonnet-4-6'
        if (openAi || boundFormat === 'nanogpt') {
            h.database.aiModel = 'reverse_proxy'
            h.database.customAPIFormat = LLMFormat.OpenAICompatible
        }
        if (boundFormat) {
            const selected = h.database.botPresets[h.database.botPresetsId]
            bound = await h.current.database.addPresetFrom(selected.id, preset => {
                preset.aiModel = 'reverse_proxy'
                preset.customAPIFormat = boundFormat === 'anthropic' ? LLMFormat.Anthropic
                    : boundFormat === 'openai' ? LLMFormat.OpenAICompatible
                    : boundFormat === 'mistral' ? LLMFormat.Mistral : LLMFormat.NanoGPT
                preset.forceReplaceUrl = 'https://synthetic-openai.invalid/v1/chat/completions'
                preset.customProxyRequestModel = 'synthetic-model'
            })
            if (boundFormat !== 'nanogpt') h.database.aiModel = 'gpt4o'
            h.current.selected().chats[0].promptPresetId = bound
            expect(h.current.database.getEffectivePresetId()).toBe(selected.id)
            h.database.usePlainFetch = true
        }
        const device = await import('../storage/deviceSettings')
        const { isMetadataOnlySelectedConversation } = await import('../storage/selectedConversationLifecycle')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: historyLimit, generationHistoryLimitMultiplier: 1.5 })
        if (cbs) {
            const { getSelectedBoundedGenerationFallbackReason } = await import('./index.svelte')
            expect(getSelectedBoundedGenerationFallbackReason()).toBeNull()
        }
        h.options.unsupported = nativeReply ? '' : historyLimit ? 'memory' : 'fallbackModels'
        const provider = claude ? stubClaudeProvider() : boundFormat === 'anthropic'
            ? vi.spyOn(globalThis, 'fetch').mockResolvedValue(Response.json({ content: [{ type: 'text', text: 'Unexpected TypeScript reply' }] }))
            : boundFormat
            ? vi.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json({
                choices: [{ message: { role: 'assistant', content: 'Synthetic TS reply' } }],
            })) : h.stubProvider()
        const selectedChat = () => h.current.selected().chats[0]
        const target = h.runtime.captureSelectedConversationTarget()!
        const completeLease = complete ? await h.runtime.acquireCompleteConversation('test-complete-selection', target) : null
        h.current.completeLeases.mockClear()
        h.current.fullReads.length = 0
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { doingChat } = await import('./generationState')
        const screen = document.createElement('div')
        document.body.append(screen)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target: screen })
        let windowedAtReserve: boolean | undefined
        h.options.onReserve = () => { windowedAtReserve = isMetadataOnlySelectedConversation(selectedChat()) }
        try {
            expect(isMetadataOnlySelectedConversation(selectedChat())).toBe(!complete)
            const input = screen.querySelector<HTMLTextAreaElement>('textarea.input-text')!
            input.value = cbs ? 'Hello <char>' : 'Synthetic screen question'
            const expectedInput = cbs ? 'Hello ' + h.current.selected().name : input.value
            input.dispatchEvent(new Event('input', { bubbles: true }))
            await h.current.svelte.tick()
            screen.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
            if (nativeReply) {
                await h.pending()
                const stored = await h.current.raw.readConversationWindow({ characterId, conversationId,
                    startIndex: messageCount, limit: 1 })
                expect(stored?.value.messages[0]).toMatchObject({ role: 'user', data: expectedInput })
                await h.finish()
            } else {
                await vi.waitFor(() => expect(provider).toHaveBeenCalledTimes(1))
            }
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            expect(h.reserveRequests.map(request => request.intent)).toEqual(triesNative ? [{ kind: 'ordinary' }] : [])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(nativeReply ? 1 : 0)
            expect(provider).toHaveBeenCalledTimes(nativeReply ? 0 : 1)
            expect(h.reserveRequests.map(request => request.historyWindow)).toEqual(triesNative ? [historyLimit ? { multiplier: 1.5 } : undefined] : [])
            expect(windowedAtReserve).toBe(triesNative ? !complete && !cbs : undefined)
            if (bound && triesNative) expect(h.reserveRequests[0].effectivePresetId).toBe(bound)
            if (boundFormat === 'nanogpt') expect(h.current.fullReads.length).toBeGreaterThan(0)
            if (nativeReply && !complete && !cbs) {
                expect(isMetadataOnlySelectedConversation(selectedChat())).toBe(true)
                expect(h.current.fullReads).toEqual([])
            }
            const stored = await h.current.raw.readConversationWindow({ characterId, conversationId,
                startIndex: messageCount, limit: 3 })
            expect(stored?.value.messages).toMatchObject([
                { role: 'user', data: expectedInput }, { role: 'char', data: nativeReply ? 'Synthetic native reply' : 'Synthetic TS reply' },
            ])
        } finally {
            if (get(doingChat)) screen.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')?.click()
            completeLease?.release()
        }
    }, 15_000)
    it.each(['claude-2.1', 'anthropic.claude-opus-4-6-v1', 'anthropic.claude-3-opus-20240229-v1:0'])('routes %s natively', async model => {
        const h = await fixture({ messageCount: 2 })
        h.database.aiModel = model
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const chat = h.current.selected().chats[0]

        await expect(getNativeOllamaSendRoute({ nativeIntent: 'ordinary', historyLimit: true }, chat))
            .resolves.toBe('native')
    })
    it.each([
        { model: 'anthropic.claude-unknown', format: LLMFormat.AWSBedrockClaude },
        { model: 'reverse_proxy', format: LLMFormat.AWSBedrockClaude },
        { model: 'reverse_proxy', format: LLMFormat.AnthropicLegacy },
        { model: 'reverse_proxy', format: '2' },
    ])('uses the existing input path for $model with unsupported format $format', async ({ model, format }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.aiModel = model
        h.database.customAPIFormat = format as LLMFormat
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const chat = h.current.selected().chats[0]

        await expect(getNativeOllamaSendRoute({ nativeIntent: 'ordinary', historyLimit: true }, chat))
            .resolves.toBe('unavailable')
    })
    it('saves the screen message editor during native generation started by its Send button', async () => {
        const h = await fixture({ realChat: true })
        h.options.holdCancellation = true
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const generation = await import('./generationState')
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        let stage = 'composer'
        let cancelOwnedGeneration: (() => void) | null = null
        const failures: unknown[] = []
        const failureStates: unknown[] = []
        const captureFailureState = () => {
            try {
                const status = h.status()
                const guards = h.runtime.getNativeGenerationGuards()
                return {
                    stage, phase: status.phase, dispatch: status.dispatch, pendingCommit: status.pendingCommit,
                    cancelReasons: h.cancelReasons.slice(-8), omittedCancelReasons: Math.max(0, h.cancelReasons.length - 8),
                    commands: h.commands.slice(-32), omittedCommands: Math.max(0, h.commands.length - 32),
                    busy: get(generation.doingChat), cancellationAvailable: get(generation.generationCancellation) !== null,
                    cancelButtons: target.querySelectorAll('button[aria-labelledby="cancel"]').length,
                    rows: target.querySelectorAll('[data-chat-id="interaction-4999"]').length,
                    editors: target.querySelectorAll('[data-chat-id="interaction-4999"] textarea').length,
                    guards: guards.slice(0, 8).map(guard => ({ state: guard.state, cancelled: guard.cancelled })),
                    omittedGuards: Math.max(0, guards.length - 8),
                }
            } catch {
                return { stage, diagnosticCaptureFailed: true }
            }
        }
        try {
            const input = await vi.waitFor(() => {
                const element = target.querySelector<HTMLTextAreaElement>('textarea.input-text')
                expect(element).not.toBeNull()
                return element!
            })
            input.value = 'Synthetic screen Send question'
            input.dispatchEvent(new Event('input', { bubbles: true }))
            await h.current.svelte.tick()
            stage = 'native-pending'
            target.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
            cancelOwnedGeneration = get(generation.generationCancellation)
            await vi.waitFor(() => expect(h.executionFinished()).toBe(true), { timeout: 10_000 })
            await h.pending()
            stage = 'message-row'
            const row = await vi.waitFor(() => {
                const element = target.querySelector<HTMLElement>('[data-chat-id="interaction-4999"]')
                expect(element).not.toBeNull()
                return element!
            })
            stage = 'open-editor'
            row.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
            const editor = await vi.waitFor(() => {
                const element = row.querySelector<HTMLTextAreaElement>('textarea')
                expect(element).not.toBeNull()
                return element!
            })
            stage = 'save-editor'
            editor.value = 'Edited after the screen Send action'
            editor.dispatchEvent(new Event('input', { bubbles: true }))
            row.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['edit']))
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
            stage = 'settlement'
            const flushing = h.runtime.flushPendingDataLocally('screen-native-editor-save')
            h.releaseCancellation()
            await vi.waitFor(() => expect(get(generation.doingChat)).toBe(false), { timeout: 10_000 })
            await flushing
            expect(await storedEditedRow(h)).toBe('Edited after the screen Send action')
            expect(await h.storedReply()).toBeUndefined()
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
            boundary.native = false
            const { createPersistentDataStore } = await import('../storage/persistentDataStoreFactory')
            const reopened = createPersistentDataStore()
            boundary.native = true
            await reopened.open()
            stage = 'durable-reload'
            const persisted = await reopened.readConversationWindow({ characterId, conversationId, startIndex: 4999, limit: 2 })
            expect(persisted!.value.messages.map(message => message.data)).toEqual([
                'Edited after the screen Send action', 'Synthetic screen Send question',
            ])
            expect((await reopened.readConversationMetadata(characterId, conversationId))!.value.totalMessages).toBe(5001)
        } catch (error) {
            failures.push(error)
            failureStates.push(captureFailureState())
        } finally {
            // Cleanup cancellation never contributes to the Save acceptance assertions.
            h.options.holdCancellation = false
            try {
                if (get(generation.doingChat)) {
                    target.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')?.click()
                    if (get(generation.doingChat)) cancelOwnedGeneration?.()
                }
            } catch (error) {
                failures.push(error)
                failureStates.push({ cleanup: true, ...captureFailureState() })
            } finally {
                h.releaseCancellation()
            }
            try {
                await vi.waitFor(() => expect(get(generation.doingChat)).toBe(false))
            } catch (error) {
                failures.push(error)
                failureStates.push({ cleanup: true, ...captureFailureState() })
            }
        }
        if (failures.length) throw new AggregateError([
            ...failures,
            new Error('Screen Send/editor diagnostic: ' + JSON.stringify(failureStates)),
        ], 'Screen Send/editor failed')
    }, 30_000)

    it.each([false, true])('saves the actual windowed editor through edit cancellation, held settlement, and durable reload (popup=%s)', async popup => {
        const h = await fixture({ realChat: true })
        h.options.holdCancellation = true
        h.database.risunestChatEditPopup = popup
        await h.runtime.flushPendingDataLocally('editor-mode')
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            const generation = await import('./generationState')
            expect(generation.captureNativeGenerationMessageEdit({ characterId, conversationId })).not.toBeNull()
            const editor = await openMessageEditor(h, popup)
            editor.input('Edited through the native Save action')
            editor.save()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['edit']))
            expect(generation.captureNativeGenerationMessageEdit({ characterId, conversationId })).toBeNull()
            expect(generation.isNativeGenerationNavigationAllowed()).toBe(true)
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
            const flushing = h.runtime.flushPendingDataLocally('native-editor-save')
            h.releaseCancellation()
            await expect(sending).resolves.toBe(false)
            await flushing
            expect(generation.isNativeGenerationNavigationAllowed()).toBe(false)
            expect(await storedEditedRow(h)).toBe('Edited through the native Save action')
            expect(await h.storedReply()).toBeUndefined()
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
            expect(h.current.completeLeases).not.toHaveBeenCalled()
            expect(h.runtime.getSelectedConversationMode()).toBe('windowed')
            boundary.native = false
            const { createPersistentDataStore } = await import('../storage/persistentDataStoreFactory')
            const reopened = createPersistentDataStore()
            boundary.native = true
            await reopened.open()
            expect((await reopened.readConversationWindow({ characterId, conversationId, startIndex: 4999, limit: 1 }))!.value.messages[0].data)
                .toBe('Edited through the native Save action')
            expect((await reopened.readConversationMetadata(characterId, conversationId))!.value.totalMessages).toBe(5000)
        } finally {
            // Failure cleanup also drains the old-blocker witness, whose Save never cancelled.
            h.options.holdCancellation = false
            controller.abort()
            h.releaseCancellation()
            await sending.catch(() => {})
        }
    })

    it.each([false, true])('keeps a newer draft when real storage acquisition resumes after more typing (popup=%s)', async popup => {
        const h = await fixture({ realChat: true })
        h.database.risunestChatEditPopup = popup
        await h.runtime.flushPendingDataLocally('editor-mode')
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        const acquisition = holdEditorRevision(h)
        const editor = await openMessageEditor(h, popup, acquisition.hold)
        editor.input('Earlier draft')
        editor.save()
        await acquisition.entered
        editor.input('Newer draft stays open')
        acquisition.resume()
        const { language } = await import('../../lang')
        await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.chatMessageActionFailed }))
        expect(editor.target.querySelector('textarea')?.value).toBe('Newer draft stays open')
        expect(h.cancelReasons).toEqual([])
        expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
        await h.current.svelte.tick()
        editor.save()
        await expect(sending).resolves.toBe(false)
        await h.runtime.flushPendingDataLocally('newer-native-editor-draft')
        expect(h.cancelReasons).toEqual(['edit'])
        expect(await storedEditedRow(h)).toBe('Newer draft stays open')
    })

    it.each(['cancel', 'reroll'] as const)('refuses Save when %s invalidates its admission during real storage acquisition', async invalidation => {
        const h = await fixture({ realChat: true })
        const controller = new AbortController()
        h.options.holdCancellation = true
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        await h.pending()
        const acquisition = holdEditorRevision(h)
        const editor = await openMessageEditor(h, false, acquisition.hold)
        const { activeRerollConversations } = await import('../durableReroll')
        const generation = await import('./generationState')
        const capability = generation.captureNativeGenerationMessageEdit({ characterId, conversationId })!
        expect(capability).not.toBeNull()
        editor.input('Retained draft after admission expires')
        try {
            editor.save()
            await acquisition.entered
            if (invalidation === 'cancel') {
                controller.abort()
                expect(capability.isCurrent({ characterId, conversationId })).toBe(false)
            } else {
                activeRerollConversations.set([conversationId])
                await h.current.svelte.tick()
            }
            acquisition.resume()
            const { language } = await import('../../lang')
            await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.chatMessageActionFailed }))
            expect(editor.target.querySelector('textarea')?.value).toBe('Retained draft after admission expires')
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
            expect(h.cancelReasons).toEqual(invalidation === 'cancel' ? ['user'] : [])
            expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'holding', cancelled: false }])
            if (invalidation === 'reroll') {
                h.current.stores.alertStore.set({ type: 'none', msg: '' })
                editor.save()
                await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.navigationBlockedWhileGenerating }))
                expect(h.cancelReasons).toEqual([])
            }
        } finally {
            activeRerollConversations.set([])
            acquisition.resume()
            h.options.holdCancellation = false
            controller.abort()
            h.releaseCancellation()
            await sending
        }
    })

    it('does not admit an editor while its real native guard is adopting or fenced', async () => {
        const h = await fixture({ realChat: true })
        const generation = await import('./generationState')
        const reservation = generation.reserveGeneration()!
        const sending = h.sendChat({ nativeIntent: 'ordinary' }, reservation)
        const failed = expect(sending).rejects.toThrow('requires recovery')
        let adoptingReached = false
        let releaseProof!: () => void
        const proofWait = new Promise<void>(resolve => { releaseProof = resolve })
        try {
            await h.pending()
            const preparedStatus = h.status()
            const editor = await openMessageEditor(h)
            editor.input('Draft retained during adoption')
            h.options.onProof = () => proofWait
            h.options.proofFailure = true
            await h.finish()
            await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'adopting' }]))
            adoptingReached = true
            expect(generation.isNativeGenerationNavigationAllowed()).toBe(true)
            const { language } = await import('../../lang')
            for (const state of ['adopting', 'fenced'] as const) {
                expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ state }])
                const release = generation.allowNativeGenerationMessageEdit(reservation, {
                    runtime: h.runtime, ticket: h.ticket, status: preparedStatus, target: { characterId, conversationId },
                    authorityEpoch: h.runtime.getStorageAuthorityEpoch(),
                })
                expect(generation.captureNativeGenerationMessageEdit({ characterId, conversationId })).toBeNull()
                release()
                h.current.stores.alertStore.set({ type: 'none', msg: '' })
                editor.save()
                await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.navigationBlockedWhileGenerating }))
                expect(editor.target.querySelector('textarea')?.value).toBe('Draft retained during adoption')
                expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
                expect(h.cancelReasons).toEqual([])
                if (state === 'adopting') {
                    releaseProof()
                    await failed
                }
            }
        } finally {
            releaseProof()
            if (adoptingReached) await failed.catch(() => {})
            reservation.release()
            h.options.proofFailure = false
            await h.runtime.retryCommittedWorkingSetRefresh()
        }
    })

    it('keeps the draft and stored message when JS generation owns the busy state', async () => {
        const h = await fixture({ realChat: true })
        const generation = await import('./generationState')
        const reservation = generation.reserveGeneration()!
        const editor = await openMessageEditor(h)
        try {
            editor.input('Draft during JS generation')
            editor.save()
            const { language } = await import('../../lang')
            await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.navigationBlockedWhileGenerating }))
            expect(editor.target.querySelector('textarea')?.value).toBe('Draft during JS generation')
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
            expect(h.cancelReasons).toEqual([])
        } finally { reservation.release() }
    })

    it('rejects a retained editor after selection changes away from the native owner', async () => {
        const h = await fixture({ realChat: true, extraCharacters: [{ characterId: 'other-editor-owner', conversationId: 'other-editor-chat' }] })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        const editor = await openMessageEditor(h)
        editor.input('Draft for the original owner')
        await h.current.characters.changeChar(1)
        editor.save()
        const { language } = await import('../../lang')
        await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.chatMessageActionFailed }))
        expect(editor.target.querySelector('textarea')?.value).toBe('Draft for the original owner')
        expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
        expect(h.cancelReasons).toEqual([])
        const failed = expect(sending).rejects.toThrow('without an attached output')
        await h.finish(false, false)
        await failed
    })

    it('scopes message editing to the current reservation, prepared status, live guard and authority', async () => {
        const h = await fixture()
        const generation = await import('./generationState')
        const reservation = generation.reserveGeneration()!
        const target = { characterId, conversationId }
        const capture = () => generation.captureNativeGenerationMessageEdit(target)
        const controller = new AbortController()
        h.options.onReserve = () => { expect(capture()).toBeNull() }
        h.options.onExecute = () => expect(capture()).toBeNull()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal }, reservation)
        try {
            await h.pending()
            const first = capture()!
            expect(first).not.toBeNull()
            expect(generation.captureNativeGenerationMessageEdit({ ...target, characterId: 'wrong-character' })).toBeNull()
            expect(generation.captureNativeGenerationMessageEdit({ ...target, conversationId: 'wrong-conversation' })).toBeNull()
            const options = { runtime: h.runtime, ticket: h.ticket, status: h.status(), target,
                authorityEpoch: h.runtime.getStorageAuthorityEpoch(), signal: controller.signal }
            const staleRelease = generation.allowNativeGenerationMessageEdit(reservation, options)
            const release = generation.allowNativeGenerationMessageEdit(reservation, options)
            const current = capture()!
            staleRelease()
            expect(capture()).toBe(current)
            expect(first.isCurrent(target)).toBe(false)
            release()
            expect(current.isCurrent(target)).toBe(false)
            const invalidStatuses: Partial<NativeGenerationStatus>[] = [
                { phase: 'reserved' }, { phase: 'completed' }, { phase: 'cancelled' }, { phase: 'failed' },
                { phase: 'stale' }, { phase: 'interrupted' }, { dispatch: 'none' }, { dispatch: 'uncertain' },
                { pendingCommit: true }, { preparationReady: false }, { cancelDecision: 'user' },
                { ticket: { epoch: 'wrong', sequence: '1' } }, { characterId: 'wrong' }, { conversationId: 'wrong' },
            ]
            for (const status of invalidStatuses) {
                const releaseInvalid = generation.allowNativeGenerationMessageEdit(reservation, { ...options, status: { ...options.status, ...status } })
                expect(capture()).toBeNull()
                releaseInvalid()
            }
            generation.allowNativeGenerationMessageEdit(reservation, { ...options, authorityEpoch: options.authorityEpoch + 1 })
            expect(capture()).toBeNull()
            generation.allowNativeGenerationMessageEdit({ ...reservation }, options)
            expect(capture()).toBeNull()
            const mismatchedTicket = { epoch: 'other-guard', sequence: '1' }
            generation.allowNativeGenerationMessageEdit(reservation, {
                ...options, ticket: mismatchedTicket, status: { ...options.status, ticket: mismatchedTicket },
            })
            expect(capture()).toBeNull()
            generation.allowNativeGenerationMessageEdit(reservation, options)
            const beforeAbort = capture()!
            controller.abort()
            expect(beforeAbort.isCurrent(target)).toBe(false)
            await expect(sending).resolves.toBe(false)
            expect(capture()).toBeNull()
            // A released guard cannot be recreated as a local edit permission from old status.
            generation.allowNativeGenerationMessageEdit(reservation, { ...options, signal: undefined })
            expect(capture()).toBeNull()
            reservation.release()
            const next = generation.reserveGeneration()!
            try {
                generation.allowNativeGenerationMessageEdit(reservation, { ...options, signal: undefined })
                expect(capture()).toBeNull()
                staleRelease()
            } finally { next.release() }
        } finally {
            controller.abort()
            reservation.release()
        }
    })

    it.each(['windowed', 'complete'] as const)('collects native witness rows from malformed legacy history (%s)', async mode => {
        const h = await fixture()
        // IndexedDB cannot ingest a null row. Simulate the native store's raw JSON reads at their boundary.
        const malformed: unknown[] = mode === 'complete'
            ? Array.from({ length: 128 }, (_, index) => index % 2 === 0 ? [] : 'legacy scalar')
            : [null, [], 'legacy scalar', 42, true]
        const legacyRows = [...malformed, null, { role: 'user', data: 'Missing ID' },
            { role: 'char', data: 'Null ID', chatId: null },
            { role: 'user', data: 'Existing ID stays', chatId: 'legacy-keep' },
            { role: 'char', data: 'Empty ID stays', chatId: '' }] as unknown as Message[]
        const read = h.runtime.store.readConversationWindow.bind(h.runtime.store)
        const overlayRows = (rows: Message[], start: number) => rows.map((row, index) =>
            start + index < legacyRows.length ? legacyRows[start + index] : row)
        vi.spyOn(h.runtime.store, 'readConversationWindow').mockImplementation(async query => {
            const result = await read(query)
            if (!result || result.value.conversationId !== conversationId) return result
            return { ...result, value: { ...result.value, messages: overlayRows(result.value.messages, result.value.startIndex) } }
        })
        if (mode === 'complete') {
            const readFull = h.current.raw.readConversation.bind(h.current.raw)
            vi.spyOn(h.runtime.store, 'readConversation').mockImplementation(async (owner, conversation) => {
                const result = await readFull(owner, conversation)
                return result && conversation === conversationId
                    ? { ...result, value: { ...result.value, message: overlayRows(result.value.message, 0) } } : result
            })
        }
        const complete = mode === 'complete' ? await h.runtime.acquireCompleteConversation('native-witness') : undefined
        try {
            expect(h.runtime.getSelectedConversationMode()).toBe(mode)
            const source = h.runtime.getActiveConversationViewportSource()!
            if (mode === 'windowed') {
                await source.ensureRange({ startIndex: malformed.length + 2, limit: 1, reason: 'viewport' })
                await source.ensureRange({ startIndex: 0, limit: legacyRows.length, reason: 'viewport' })
            }
            h.options.triggerStop = true
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
            const witness = boundary.invoke.mock.calls.find(([command]) => command === 'native_generation_capture_witness')
            expect(witness?.[1].indices).toEqual([malformed.length + 1, malformed.length + 2])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
            if (complete) expect(h.current.selected().chats[0].message.slice(0, legacyRows.length)).toEqual(legacyRows)
            else expect(source.snapshot().rowAt(legacyRows.length - 2)?.message).toEqual(legacyRows.at(-2))
        } finally { complete?.release() }
    })

    it.each([
        { kind: 'beforeRequest', streaming: false }, { kind: 'afterRequest', streaming: false },
        { kind: 'beforeRequest', streaming: true }, { kind: 'bodyIntercepter', streaming: true },
    ] as const)('serves a sampled $kind hook after the write pause (streaming=$streaming)', async ({ kind, streaming }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = streaming
        if (streaming) h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const events = await observeChatOutput('current')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const { bodyIntercepterStore } = await import('../stores.svelte')
        const replacer = ((messages: OpenAIChat[] | string) =>
            h.runtime.withPausedPersistentWrites('synthetic-plugin-write', async () => typeof messages === 'string'
                ? `${messages} [replacement]` : [
                { ...messages[0], content: 'synthetic replacement' },
            ])) as Parameters<typeof api.addRisuReplacer>[1]
        if (kind === 'bodyIntercepter') bodyIntercepterStore.push({ id: 'synthetic-body-intercepter', callback: async body => replacer(body, 'model') })
        else api.addRisuReplacer(kind, replacer)
        const answers: NativeHostAnswerPart[] = []
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return {
                state: 'call', id: '1',
                call: kind === 'beforeRequest'
                    ? { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'user', content: 'synthetic input' }] }
                    : kind === 'afterRequest' ? { kind: 'replacerAfterRequest', mode: 'model', text: 'synthetic reply' }
                        : { kind: 'bodyIntercepter', label: 'openai_streaming', body: 'synthetic body' },
            }
            answers.push(answer)
            return { state: 'closed' }
        }
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            const sampled = ({ beforeRequest: 'replacerBeforeRequest', afterRequest: 'replacerAfterRequest', bodyIntercepter: 'bodyIntercepters' } as const)[kind]
            expect(h.reserveRequests[0].host.plugins[sampled]).toBe(1)
            const value = kind === 'beforeRequest' ? [{ role: 'user', content: 'synthetic replacement' }]
                : kind === 'afterRequest' ? 'synthetic reply [replacement]' : 'synthetic body [replacement]'
            expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value })
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(events).toHaveLength(1)
            expect(events[0].chat.message[events[0].messageIndex]).toMatchObject({ chatId: 'native-answer', data: await h.storedReply() })
        } finally {
            if (kind === 'bodyIntercepter') bodyIntercepterStore.splice(bodyIntercepterStore.findIndex(entry => entry.id === 'synthetic-body-intercepter'), 1)
            else api.removeRisuReplacer(kind, replacer)
        }
    })

    it('adopts a Gemini inlay before the output hook writes', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.aiModel = 'gemini-2.5-pro'
        h.database.outputImageModal = true
        h.options.pageCalls = true
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const published = deferred<NativeHostExchange>()
        const key = crypto.randomUUID()
        const marker = `{{inlayeddata::${key}}}`
        const answers: NativeHostAnswerPart[] = []
        let seenRevision: number | undefined
        const replacer = (async (text: string | OpenAIChat[]) => {
            seenRevision = h.runtime.revision
            h.current.database.getDatabase().username = 'Synthetic image writer'
            h.runtime.markPersistentDataDirty(1)
            await h.runtime.flushPendingDataLocally('synthetic-image-write')
            return text
        }) as Parameters<typeof api.addRisuReplacer>[1]
        api.addRisuReplacer('afterRequest', replacer)
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return published.promise
            answers.push(answer)
            if (answer.id === '1') return { state: 'call', id: '2', call: { kind: 'replacerAfterRequest', mode: 'model', text: marker } }
            return { state: 'closed' }
        }
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            const { revision } = await h.current.raw.commitAssetAlias({
                kind: 'inlay', inlayType: 'image', key, name: key, size: 68,
                mime: 'image/png', ext: 'png', width: 1, height: 1, objectHash: 'a'.repeat(64),
            }, h.runtime.revision)
            published.resolve({ state: 'call', id: '1', call: { kind: 'inlayPublished' } })
            await vi.waitFor(() => expect(answers).toHaveLength(2))
            await h.finish(false, true, marker)
            const completed = await sending
            expect(seenRevision, 'Gemini output hook saw alias revision').toBe(revision)
            expect(completed).toBe(true)
            expect(answers.map(answer => JSON.parse(answer.text))).toEqual([{ ok: true }, { ok: true, value: marker }])
            expect((await h.current.raw.readRoot()).value.username).toBe('Synthetic image writer')
            expect(await h.storedReply()).toBe(marker)
        } finally {
            api.removeRisuReplacer('afterRequest', replacer)
        }
    })

    it.each(['base', 'override'])('serves the bound custom provider without any registered hooks (%s)', async selection => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = selection === 'base' ? 'custom' : 'ollama-hosted'
            if (selection === 'override') {
                preset.seperateModelsForAxModels = true
                const models = { memory: '', emotion: '', translate: '', otherAx: '', model: 'custom' }
                preset.seperateModels = models
            }
            preset.currentPluginProvider = 'missing'
        })
        h.current.selected().chats[0].promptPresetId = bound
        const answers: NativeHostAnswerPart[] = []
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return {
                state: 'call', id: '1',
                call: { kind: 'provider', name: 'missing', argument: null },
            }
            answers.push(answer)
            return { state: 'closed' }
        }
        h.options.failure = { category: 'decode', field: 'plugin-rejected', stage: 'buffered-json', httpStatus: null, sdkMessage: language.pluginProviderNotFound }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        try {
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            const plugins = h.reserveRequests[0].host.plugins
            if (selection === 'base') {
                expect(plugins.provider).toEqual({ name: 'missing', registered: false, tokenizerFunction: false })
            } else {
                expect(plugins.provider).toBeUndefined()
                expect(plugins.requestProvider).toEqual({ name: 'missing', registered: false })
            }
            expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: { kind: 'fail', value: language.pluginProviderNotFound } })
        } finally {
            await h.finish(true, false)
            await expect(sending).resolves.toBe(false)
        }
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: language.pluginProviderNotFound })
    })

    it.each([
        ['keeps a plugin stream waiting for its first token when script bans change', 'open'],
        ['keeps a plugin stream when script bans change before the provider returns', 'stream'],
        ['withholds a buffered plugin reply when script bans change before the provider returns', 'buffered'],
        ['honors Stop after a script ban edit without waiting for the provider to return', 'stop'],
    ] as const)('%s', async (_title, phase) => {
        const h = await fixture({ messageCount: 2 })
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const name = 'synthetic-delayed-stream'
        const selected = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selected.id, preset => {
            preset.aiModel = 'custom'
            preset.currentPluginProvider = name
        })
        h.current.selected().chats[0].promptPresetId = bound
        h.database.banCharacterset = ['Hang']
        h.options.banCharacterset = ['Hang']
        h.options.pageCalls = true
        const started = deferred<AbortSignal | undefined>()
        const release = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const reading = deferred<ReadableStreamDefaultController<string>>()
        const stream = new ReadableStream<string>({ pull(controller) { reading.resolve(controller) } }, { highWaterMark: 0 })
        const units: unknown[] = []
        const ended = deferred<void>()
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (!answer) return { state: 'call', id: '1', call: { kind: 'provider', name, argument: {
                prompt_chat: [], mode: 'model', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
                presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
            } } }
            units.push(JSON.parse(answer.text).value)
            if (answer.chunk) return { state: 'more' }
            ended.resolve()
            return { state: 'closed' }
        }
        pluginV2.providers.set(name, async (_argument, signal) => {
            started.resolve(signal)
            await release.promise
            return { success: true, content: phase === 'buffered' ? '안녕' : stream }
        })
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            const signal = await started.promise
            if (phase === 'open') {
                release.resolve()
                await reading.promise
                expect(units).toEqual([{ kind: 'open' }])
            }
            h.current.database.getDatabase().banCharacterset = []
            await h.current.svelte.tick()
            expect(h.cancelReasons, 'a ban edit must not cancel a possible stream').toEqual([])
            expect(signal?.aborted).toBe(false)
            if (phase === 'stop' || phase === 'buffered') {
                if (phase === 'stop') controller.abort()
                else release.resolve()
                await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
                watcher.resolve({ state: 'cancelled', id: '1' })
                await expect(sending).resolves.toBe(false)
                expect(signal?.aborted).toBe(true)
                expect(units).toEqual([])
                expect(await h.storedReply()).toBeUndefined()
                return
            }
            release.resolve()
            const source = await reading.promise
            source.enqueue('안녕')
            source.close()
            await ended.promise
            expect(units).toEqual([{ kind: 'open' }, { kind: 'delta', value: '안녕' }, { kind: 'end' }])
            await h.finish(false, true, '안녕')
            await expect(sending).resolves.toBe(true)
            expect(await h.storedReply()).toBe('안녕')
        } finally {
            controller.abort()
            watcher.resolve({ state: 'closed' })
            release.resolve()
            pluginV2.providers.delete(name)
            await sending.catch(() => {})
        }
    })

    it('does not open a plugin exchange solely for an afterRequest hook on a streamed reply', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const replacer = (messages: OpenAIChat[]) => messages
        api.addRisuReplacer('afterRequest', replacer)
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.reserveRequests[0].host.plugins.replacerAfterRequest).toBe(1)
            expect(h.commands).not.toContain('native_generation_host_exchange')
            expect(h.cancelReasons).toEqual([])
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally { api.removeRisuReplacer('afterRequest', replacer) }
    })

    it.each([
        ['beforeRequest', 'result'], ['beforeRequest', 'thrown'],
        ['afterRequest', 'result'], ['afterRequest', 'thrown'],
    ] as const)('surfaces a native %s %s without replaying a TypeScript request', async (kind, field) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const sdkMessage = field === 'thrown' ? `Synthetic ${kind} failure.` : null
        const replacer: Parameters<typeof api.addRisuReplacer>[1] = () => {
            if (sdkMessage) throw new Error(sdkMessage)
            return undefined!
        }
        const provider = h.stubProvider()
        const events = await observeChatOutput()
        const answers: NativeHostAnswerPart[] = []
        h.options.failure = { category: 'plugin', field,
            stage: kind === 'beforeRequest' ? 'replacer-before' : 'replacer-after', httpStatus: null, sdkMessage }
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (answer) { answers.push(answer); return { state: 'closed' } }
            return { state: 'call', id: '1', call: kind === 'beforeRequest'
                ? { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'user', content: 'synthetic' }] }
                : { kind: 'replacerAfterRequest', mode: 'model', text: 'synthetic reply' } }
        }
        api.addRisuReplacer(kind, replacer)
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            const invalidResult = kind === 'beforeRequest' ? language.risuNest.plugins.generationPromptResult : language.risuNest.plugins.generationTextResult
            const failure = expect(sending).rejects.toMatchObject({ message: sdkMessage ?? invalidResult })
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            const fallbackText = kind === 'afterRequest' && field === 'result' ? 'undefined' : undefined
            await h.finish(true, fallbackText !== undefined, fallbackText)
            await failure
            const answer = sdkMessage ? { ok: false, message: sdkMessage }
                : fallbackText ? { ok: false, fallbackText } : { ok: true, value: null }
            expect(JSON.parse(answers[0].text)).toEqual(answer)
            expect(provider).not.toHaveBeenCalled()
            expect(events).toEqual([])
            expect(await h.storedReply()).toBe(fallbackText)
            expect(await h.visibleReply()).toBe(fallbackText)
        } finally {
            api.removeRisuReplacer(kind, replacer)
        }
    })

    it('runs memory replacers during preparation and exposes the adopted effects to the main request', async () => {
        const h = await fixture({ messageCount: 2 })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const replace = (messages: OpenAIChat[], mode: string) => h.runtime.withPausedPersistentWrites('synthetic-plugin-read', async () => [
            { ...messages[0], content: `${mode}: ${h.current.database.getDatabase().statics.messages}` },
        ])
        const prepared = deferred<void>()
        const answers: NativeHostAnswerPart[] = []
        const messages = [{ role: 'user' as const, content: 'synthetic' }]
        h.options.pageCalls = true
        h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return { state: 'call', id: '1', call: { kind: 'replacerBeforeRequest', mode: 'memory', messages, preparing: true } }
            answers.push(answer)
            if (answer.id === '1') return { state: 'call', id: '2', call: { kind: 'replacerBeforeRequest', mode: 'model', messages } }
            return { state: 'closed' }
        }
        const original = h.database.statics.messages
        api.addRisuReplacer('beforeRequest', replace)
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        const replacements = () => answers.map(answer => JSON.parse(answer.text).value[0].content)
        try {
            await vi.waitFor(() => expect(replacements()).toEqual([`memory: ${original}`]))
            prepared.resolve()
            await vi.waitFor(() => expect(replacements()).toEqual([`memory: ${original}`, 'model: 73']))
        } finally {
            prepared.resolve()
            api.removeRisuReplacer('beforeRequest', replace)
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
        }
    })

    it('runs editprocess handlers while the native preparation runs, and a handler can read through the save queue', async () => {
        const h = await fixture({ messageCount: 2 })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const handler = (text: string) => h.runtime.withPausedPersistentWrites('synthetic-plugin-read', async () => `${text} [edited]`)
        api.addRisuScriptHandler('editprocess', handler)
        const answers: NativeHostAnswerPart[] = []
        const answered = deferred<void>()
        let executionFinishedAtAnswer: boolean | undefined
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return { state: 'call', id: '1', call: { kind: 'script', mode: 'editprocess', text: 'Synthetic entry.' } }
            answers.push(answer)
            executionFinishedAtAnswer = h.executionFinished()
            answered.resolve()
            return { state: 'closed' }
        }
        h.options.onPreparation = () => answered.promise
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            expect(h.reserveRequests[0].host.plugins.editProcess).toBe(1)
            expect(answers.map(answer => JSON.parse(answer.text))).toEqual([{ ok: true, value: 'Synthetic entry. [edited]' }])
            expect(executionFinishedAtAnswer).toBe(false)
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.cancelReasons).toEqual([])
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            api.removeRisuScriptHandler('editprocess', handler)
        }
    })

    it('keeps a start trigger dialog open through Stop and sends its answer, as TS keeps awaiting it', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        h.options.pageCalls = true
        const answers: NativeHostAnswerPart[] = []
        const answered = deferred<void>()
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return { state: 'call', id: '1', call: { kind: 'dialog', type: 'input', msg: 'Synthetic name?' } }
            answers.push(answer)
            answered.resolve()
            return { state: 'closed' }
        }
        h.options.onPreparation = () => answered.promise
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: 'Synthetic name?' }))
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            alertStore.set({ type: 'none', msg: 'Typed name' })
            await vi.waitFor(() => expect(answers.map(answer => JSON.parse(answer.text))).toEqual([{ ok: true, value: 'Typed name' }]))
            await expect(sending).resolves.toBe(false)
            expect(h.reserveRequests[0].host.pageCalls).toBe(true)
        } finally {
            controller.abort()
            answered.resolve()
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            await sending.catch(() => {})
        }
    })

    it('ends a pending Lua question on pagehide after Stop and drops its late answer', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const prepared = deferred<void>()
        const answers: NativeHostAnswerPart[] = []
        const controller = new AbortController()
        h.options.pageCalls = true
        h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = ({ answer }) => {
            if (answer) {
                answers.push(answer)
                return { state: 'idle' }
            }
            if (answers.length) return new Promise(() => {})
            return { state: 'call', id: '1', call: { kind: 'dialog', type: 'select', msg: ['a', 'b'], deferred: true } }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(answers).toMatchObject([{ opened: true, id: '1' }]))
            controller.abort()
            await vi.waitFor(() => expect(h.status().cancelDecision).toBe('user'))
            expect(get(alertStore)).toMatchObject({ type: 'select', msg: 'a||b' })
            window.dispatchEvent(new Event('pagehide'))
            const lost = [{ opened: true, id: '1' }, { abandoned: true, id: '1' }]
            await vi.waitFor(() => expect(answers).toMatchObject(lost))
            alertStore.set({ type: 'none', msg: '1' })
            prepared.resolve()
            await expect(sending).resolves.toBe(false)
            expect(answers).toMatchObject(lost)
            expect(h.cancelReasons).toEqual(['user'])
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            controller.abort()
            prepared.resolve()
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            await sending.catch(() => {})
        }
    })

    it.each(['dialog', 'embedding'] as const)('ends the output Lua %s when a proof failure abandons its host after Stop', async kind => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const controller = new AbortController()
        const request = deferred<NativeHostExchange>()
        const proof = deferred<void>()
        const inference = deferred<{ data: Float32Array }>()
        let waiting = false
        h.options.outputLua = true
        h.options.pageCalls = kind === 'dialog'
        if (kind === 'embedding') {
            h.options.onEmbeddingPreparation = async () => {}
            transformer.pipeline.mockResolvedValue(() => { waiting = true; return inference.promise })
            stubEmbeddingCache()
        }
        h.options.onHostExchange = ({ serve, answer }) => {
            if (answer?.opened) {
                waiting = true
                return { state: 'idle' }
            }
            if (!serve || waiting) return new Promise(() => {})
            return request.promise
        }
        h.options.onProof = async () => {
            request.resolve({ state: 'call', id: '1', call: kind === 'dialog'
                ? { kind: 'dialog', type: 'confirm', msg: 'Continue?', deferred: true }
                : { kind: 'embed', model: 'MiniLM', texts: ['synthetic output'], finishOnStop: true } })
            await proof.promise
        }
        h.options.proofFailure = true
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(waiting).toBe(true))
            controller.abort()
            await vi.waitFor(() => expect(h.status()).toMatchObject({ dispatch: 'issued', phase: 'running', cancelDecision: 'user' }))
            proof.resolve()
            await expect(sending).resolves.toBe(false)
            expect(h.status().phase).toBe('cancelled')
            expect(h.status().cancelDecision).toBe('user')
            expect(h.cancelReasons).toEqual(['user', 'authority'])
        } finally {
            controller.abort()
            proof.resolve()
            inference.resolve({ data: new Float32Array([1, 0]) })
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            await sending.catch(() => {})
            h.options.proofFailure = false
            await h.runtime.retryCommittedWorkingSetRefresh()
        }
    })

    it('orders live script bans through Stop and stops publishing after preparation', async () => {
        const h = await fixture({ messageCount: 2 })
        const controller = new AbortController()
        const prepared = deferred<void>()
        const first = deferred<NativeHostExchange>()
        const updates: string[][] = []
        h.options.finishLocalEmbeddingOnStop = true
        h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = request => {
            updates.push(request.banCharacterset!)
            return updates.length === 1 ? first.promise : { state: 'idle' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(h.status().phase).toBe('running'))
            h.database.username = 'Synthetic unrelated edit'
            h.database.banCharacterset = []
            await h.current.svelte.tick()
            expect(updates).toEqual([])
            h.database.banCharacterset.push('Latn')
            await vi.waitFor(() => expect(updates, 'first live ban update').toEqual([['Latn']]))
            expect(boundary.invoke).toHaveBeenCalledWith('native_generation_host_exchange', expect.objectContaining({
                ticket: h.ticket, preparation: true, serve: false, answer: null, holding: null, banCharacterset: ['Latn'],
            }))
            h.database.banCharacterset.push('Hani')
            await h.current.svelte.tick()
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            h.database.banCharacterset = []
            await h.current.svelte.tick()
            expect(updates).toEqual([['Latn']])
            first.resolve({ state: 'idle' })
            await vi.waitFor(() => expect(updates).toEqual([['Latn'], []]))
            prepared.resolve()
            await expect(sending).resolves.toBe(false)
            h.database.banCharacterset.push('Hang')
            await h.current.svelte.tick()
            expect(updates).toEqual([['Latn'], []])
            expect(h.status().dispatch).toBe('none')
        } finally {
            first.resolve({ state: 'closed' })
            controller.abort()
            prepared.resolve()
            await sending.catch(() => {})
        }
    })

    it.each(['update failure', 'pagehide', 'pagehide before edits'] as const)('releases live script bans on %s after Stop', async reason => {
        const h = await fixture({ messageCount: 2 })
        const controller = new AbortController()
        const prepared = deferred<void>()
        const released: NativeGenerationTicket[] = []
        h.options.finishLocalEmbeddingOnStop = true
        h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = request => {
            if (request.releaseBanUpdates) {
                released.push(request.ticket!)
                return { state: 'closed' }
            }
            if (reason === 'update failure') throw new Error('Synthetic lost update')
            return { state: 'idle' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(h.status().phase).toBe('running'))
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            if (reason === 'pagehide before edits') {
                expect(h.commands).not.toContain('native_generation_host_exchange')
            } else {
                h.database.banCharacterset.push('Hang')
                await h.current.svelte.tick()
            }
            if (reason !== 'update failure') window.dispatchEvent(new Event('pagehide'))
            await vi.waitFor(() => expect(released, 'release live ban updates').toEqual([h.ticket]))
            expect(boundary.invoke).toHaveBeenCalledWith('native_generation_host_exchange', {
                ticket: h.ticket, consumer: expect.any(String), preparation: true, releaseBanUpdates: true,
                serve: false, answer: null, holding: null, waitMs: 0,
            })
            prepared.resolve()
            await expect(sending).resolves.toBe(false)
            expect(h.status().dispatch).toBe('none')
        } finally {
            controller.abort()
            prepared.resolve()
            await sending.catch(() => {})
        }
    })

    it('keeps an issued stream when a live script ban update rejects late', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const update = deferred<NativeHostExchange>()
        const releases: NativeGenerationTicket[] = []
        h.options.onPreparation = async () => {
            h.database.banCharacterset.push('Hani')
            await h.current.svelte.tick()
        }
        h.options.onHostExchange = request => {
            if (request.releaseBanUpdates) {
                releases.push(request.ticket!)
                return { state: 'closed' }
            }
            return update.promise
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        try {
            expect(h.status().streaming).toBe(true)
            expect(boundary.invoke).toHaveBeenCalledWith('native_generation_host_exchange', expect.objectContaining({
                ticket: h.ticket, banCharacterset: ['Hani'],
            }))
            update.reject(new Error('Synthetic late failure'))
        } finally {
            update.resolve({ state: 'closed' })
            await h.finish()
        }
        await expect(sending).resolves.toBe(true)
        expect(releases, 'closed preparation ignores late failure').toEqual([])
        expect(h.cancelReasons).toEqual([])
    })

    it('stops buffered Send when a script ban is removed while awaiting the reply', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.banCharacterset = ['Hang']
        h.options.banCharacterset = ['Hang']
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            const db = h.current.database.getDatabase()
            db.banCharacterset = ['Hang']
            await h.current.svelte.tick()
            expect(h.cancelReasons).toEqual([])
            db.banCharacterset.splice(0, 1)
            await h.current.svelte.tick()
            expect(h.cancelReasons, 'expected cancellation after live ban removal').toEqual(['user'])
            await expect(sending).resolves.toBe(false)
            expect(h.status()).toMatchObject({ phase: 'cancelled', output: 'none' })
            expect(h.reserveRequests).toHaveLength(1)
        } finally {
            controller.abort()
            await sending.catch(() => {})
        }
    })

    it.each(['cleared', 'preparation only'] as const)('keeps the buffered reply when script bans are %s', async kind => {
        const h = await fixture({ messageCount: 2 })
        h.database.banCharacterset = ['Hang']
        h.options.banCharacterset = ['Hang']
        h.options.preparationOnlyBans = kind === 'preparation only'
        const updates: string[][] = []
        h.options.onHostExchange = ({ banCharacterset }) => {
            updates.push(banCharacterset!)
            return { state: 'idle' }
        }
        h.options.onReserve = () => { h.database.banCharacterset = ['Latn'] }
        h.options.onPreparation = async () => {
            if (kind === 'cleared') h.database.banCharacterset = []
            await h.current.svelte.tick()
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        try {
            h.database.banCharacterset = ['Hani']
            await h.current.svelte.tick()
            expect(updates).toEqual(kind === 'cleared' ? [['Latn'], []] : [['Latn']])
            expect(h.cancelReasons).toEqual([])
        } finally {
            await h.finish()
        }
        await expect(sending).resolves.toBe(true)
        expect(await h.storedReply()).toBe('Synthetic native reply')
    })

    it('stores an unrelated write flushed while the native preparation runs', async () => {
        const h = await fixture({ messageCount: 2 })
        // The write completes before the native commit, while the preparation still runs.
        const updates: string[][] = []
        h.options.onHostExchange = ({ banCharacterset }) => {
            updates.push(banCharacterset!)
            return { state: 'idle' }
        }
        h.options.onPreparation = async () => {
            h.current.database.getDatabase().username = 'Synthetic concurrent writer'
            h.current.database.getDatabase().banCharacterset = ['Hang']
            h.runtime.markPersistentDataDirty(1)
            await h.runtime.flushPendingDataLocally('synthetic-concurrent-write')
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish()
        expect(updates).toEqual([['Hang']])
        await expect(sending).resolves.toBe(true)
        expect(h.cancelReasons).toEqual([])
        await h.runtime.flushPendingDataLocally('synthetic-after-concurrent-write')
        const root = (await h.current.raw.readRoot()).value
        expect([root.username, root.statics.messages]).toEqual(['Synthetic concurrent writer', 73])
        expect(root.banCharacterset).toEqual(['Hang'])
        expect(h.current.database.getDatabase().statics.messages).toBe(73)
        expect(await h.storedReply()).toBe('Synthetic native reply')
    })

    it.each(['statics', 'persona prompt', 'persona selection'] as const)('cancels the native send when a write to its effects (%s) lands during preparation', async (effect) => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        let flushed: Promise<unknown> | undefined
        const preparing = deferred<void>()
        // A record unit the reservation names is guarded as the send's other effects are, and a persona prompt write the
        // persona selection too.
        const personas = h.current.database.getDatabase().personas
        if (effect === 'persona prompt') h.options.recordKeys = [JSON.stringify(['persona', personas[0].id, 'personaPrompt'])]
        if (effect === 'persona selection') {
            personas.push({ ...personas[0], id: 'synthetic-second-persona', name: 'Synthetic second persona' })
            h.runtime.markPersistentDataDirty(1)
            await h.runtime.flushPendingDataLocally('synthetic-second-persona')
            h.options.recordKeys = [JSON.stringify(['persona', personas[0].id, 'personaPrompt'])]
        }
        h.options.onPreparation = async () => {
            const database = h.current.database.getDatabase()
            if (effect === 'statics') database.statics = { ...database.statics, messages: 5 }
            else if (effect === 'persona prompt') database.personas[0].personaPrompt = 'Synthetic page persona prompt'
            else database.selectedPersona = 1
            h.runtime.markPersistentDataDirty(1)
            flushed = h.runtime.flushPendingDataLocally('synthetic-effect-write').catch((error: unknown) => error)
            await preparing.promise
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' }).catch((error: unknown) => error)
        await vi.waitFor(() => expect(h.cancelReasons).toEqual(['edit']))
        preparing.resolve()
        expect(await sending).not.toBe(true)
        // A flush that threw never reached the guard.
        expect(await flushed).toBeUndefined()
        expect(h.cancelReasons).toEqual(['edit'])
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
    })

    it.each([
        ['thrown', 'Synthetic handler failure.'], ['result', null], ['lost', 'Plugin sandbox terminated'], ['limit', null],
    ] as const)('surfaces an editprocess %s failure from the native preparation without a TypeScript send', async (field, sdkMessage) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const calls: string[] = []
        const handler = (text: string) => { calls.push(text); return undefined }
        api.addRisuScriptHandler('editprocess', handler)
        const provider = h.stubProvider()
        h.options.onHostExchange = ({ serve }) => serve ? { state: 'closed' } : new Promise(() => {})
        h.options.preparationFailure = true
        h.options.failure = { category: 'plugin', field, stage: 'preparation', httpStatus: null, sdkMessage }
        try {
            const message = sdkMessage ?? (field === 'result' ? language.risuNest.plugins.generationTextResult : language.risuNest.plugins.generationTooLarge)
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toMatchObject({ message })
            expect(calls).toEqual([])
            expect(provider).not.toHaveBeenCalled()
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            api.removeRisuScriptHandler('editprocess', handler)
        }
    })

    it('fails a send that a later stage declines after an editprocess call without calling the handler again', async () => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const calls: string[] = []
        const handler = (text: string) => { calls.push(text); return `${text} {{screenwidth}}` }
        api.addRisuScriptHandler('editprocess', handler)
        const provider = h.stubProvider()
        const answered = deferred<void>()
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return { state: 'call', id: '1', call: { kind: 'script', mode: 'editprocess', text: 'Synthetic entry.' } }
            answered.resolve()
            return { state: 'closed' }
        }
        h.options.onPreparation = () => answered.promise
        h.options.preparationFailure = true
        h.options.failure = { category: 'invalid', field: 'cbs.screenwidth-after-host', stage: 'preparation', httpStatus: null, sdkMessage: null }
        try {
            const outcome = await h.sendChat({ nativeIntent: 'ordinary' }).then(() => undefined, (error: unknown) => error)
            // The native failure ends the send: no TypeScript send follows, so the handler ran once.
            expect(calls).toEqual(['Synthetic entry.'])
            expect(provider).not.toHaveBeenCalled()
            expect(outcome).toBeInstanceOf(Error)
            expect((outcome as Error).message).toBe(language.risuNest.nativeGeneration.unsupported)
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            api.removeRisuScriptHandler('editprocess', handler)
        }
    })

    it.each([false, true])('runs editoutput handlers on a native reply while holding the conversation pin (streaming=%s)', async streaming => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = streaming
        if (streaming) h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        // A complete selection has the conversation session that TS pins.
        const completeLease = await h.runtime.acquireCompleteConversation('test-complete-selection', h.runtime.captureSelectedConversationTarget()!)
        const session = h.runtime.getActiveConversationSession()!
        // The lease holds its own pin.
        const held = session.pinCount('compatibility')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const pins: number[] = []
        const handler = (text: string) => {
            pins.push(session.pinCount('compatibility'))
            return `${text} [edited]`
        }
        api.addRisuScriptHandler('editoutput', handler)
        const answers: NativeHostAnswerPart[] = []
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (answer) { answers.push(answer); return { state: 'closed' } }
            return { state: 'call', id: '1', call: { kind: 'script', mode: 'editoutput', text: 'Synthetic native reply' } }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            expect(h.reserveRequests[0].host.plugins.editOutput).toBe(1)
            expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value: 'Synthetic native reply [edited]' })
            expect(pins).toEqual([held + 1])
            await h.finish(false, true, 'Synthetic native reply [edited]')
            await expect(sending).resolves.toBe(true)
            expect(session.pinCount('compatibility')).toBe(held)
            expect(h.cancelReasons).toEqual([])
            expect(await h.storedReply()).toBe('Synthetic native reply [edited]')
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            api.removeRisuScriptHandler('editoutput', handler)
            completeLease.release()
        }
    })

    it.each(['complete', 'stop', 'throw', 'enable', 'igp-resend', 'save-checkpoint', 'save-speech'] as const)('shows the first buffered choice during the next V3 editoutput call (%s)', async outcome => {
        const saving = outcome === 'save-checkpoint' || outcome === 'save-speech'
        const h = await fixture({ messageCount: 1, realChat: saving })
        Object.assign(h.database, { aiModel: 'gpt-5.5', useStreaming: false, genTime: 2, notification: true, ttsAutoSpeech: outcome !== 'enable' })
        const joined = outcome === 'igp-resend'
        const primary = 'Trigger edited A!'
        const appended = primary + '[night]'
        if (joined) {
            h.database.subModel = 'ollama-hosted'
            h.database.igpPrompt = '<|im_start|>user<|im_sep|>Synthetic auxiliary prompt<|im_end|>'
            h.options.pageCalls = true
        }
        const log: string[] = []
        await stubSpeech(h, log)
        await observeChatOutput('current', event => { log.push(`listener ${event.chat.message[event.messageIndex].data}`) })
        const { installEditOutputReader } = await import('../../../tests/support/editOutputPlugin')
        const controller = new AbortController()
        const resume = deferred<void>()
        const failure = 'Second choice failed'
        const { registerTTSPreprocessor, unregisterTTSPreprocessor } = await import('./ttsHooks')
        const holdSpeech = async ({ text }: { text: string }) => {
            log.push('preprocess ' + text)
            await resume.promise
            return { skip: true }
        }
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        // Observe entry before the V3 reader waits for the pending Save to flush.
        const entered = deferred<void>()
        const observeNext = (text: string) => {
            if (text === 'B') {
                log.push('plugin B')
                entered.resolve()
            }
            return text
        }
        const lease = saving ? await h.runtime.acquireCompleteConversation('choice-editor') : null
        if (saving) {
            h.options.holdCancellation = true
            api.addRisuScriptHandler('editoutput', observeNext)
            if (outcome === 'save-speech') registerTTSPreprocessor(holdSpeech)
        }
        const edit = async (text: string, latest: string) => {
            log.push(`edit ${text} after ${latest}`)
            if (text === 'A') return text + '!'
            await resume.promise
            if (outcome === 'throw') throw new Error(failure)
            return text + latest
        }
        boundary.native = false
        const unload = await installEditOutputReader({ characterId, conversationId }, edit)
            .finally(() => { boundary.native = true })
        const provider = h.stubProvider()
        const answers: { ok: boolean; value?: string; message?: string }[] = []
        h.options.onHostExchange = async ({ serve, answer }) => {
            if (h.options.triggerStop) return { state: 'closed' }
            if (!serve) return new Promise<never>(() => {})
            if (!answer) return { state: 'call', id: '1', call: { kind: 'script', mode: 'editoutput', text: 'A' } }
            const result = JSON.parse(answer.text)
            answers.push(result)
            if (joined && answers.length === 2 && result.ok) {
                await h.finish('igp', true, primary, undefined, [
                    { text: answers[0].value!, streamed: false }, { text: result.value, streamed: false },
                ])
                return { state: 'call', id: '3', call: { kind: 'igpPrimary', messageId: h.status().messageId,
                    outputHash: createHash('sha256').update(primary).digest('hex') } }
            }
            if (answers.length !== 1 || !result.ok) return { state: 'closed' }
            await h.finish('checkpoint', true, result.value)
            if (outcome === 'save-checkpoint') h.options.afterProof = async () => {
                h.options.afterProof = undefined
                log.push('checkpoint')
                await resume.promise
            }
            return { state: 'call', id: '2', call: { kind: 'script', mode: 'editoutput', text: 'B', processedChoice: result.value } }
        }
        const notices = () => boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body)
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            if (saving) {
                const held = ['edit A after Synthetic interaction row 0', outcome === 'save-checkpoint' ? 'checkpoint' : 'preprocess A!']
                await vi.waitFor(() => expect(log).toEqual(held))
                const { startNativePluginHost } = await import('./nativePluginHost')
                // Join the existing host so the cancel acknowledgement cannot end its wait early.
                const host = startNativePluginHost(h.ticket)
                const editor = await openMessageEditor(h, false, undefined, 0)
                editor.input('Edited during choice processing')
                editor.save()
                await vi.waitFor(() => expect(h.cancelReasons).toEqual(['edit']))
                resume.resolve()
                await Promise.race([host.finished, entered.promise])
                expect(log).toEqual(held)
                expect(answers).toEqual([{ ok: true, value: 'A!' }])
                h.releaseCancellation()
                await expect(sending).resolves.toBe(false)
                await h.runtime.flushPendingDataLocally('choice-editor-save')
                expect(h.cancelReasons).toEqual(['edit'])
                expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message.map(row => row.data))
                    .toEqual(['Edited during choice processing', 'A!'])
                expect(notices()).toEqual([])
                expect(provider).not.toHaveBeenCalled()
                return
            }
            const first = ['edit A after Synthetic interaction row 0', ...(outcome === 'enable' ? [] : ['speak A!']), 'edit B after A!']
            await vi.waitFor(() => expect(log).toEqual(first))
            expect(answers).toEqual([{ ok: true, value: 'A!' }])
            expect(await h.visibleReply()).toBe('A!')
            expect(h.current.database.getDatabase().statics.messages).toBe(73)
            expect(notices()).toEqual([])
            if (outcome === 'stop') {
                controller.abort()
                await expect(sending).resolves.toBe(false)
                expect(h.cancelReasons).toContain('user')
            } else {
                if (outcome === 'enable') h.database.ttsAutoSpeech = true
                resume.resolve()
                await vi.waitFor(() => expect(answers).toHaveLength(joined ? 3 : 2))
                const speech = [{ text: 'A!', streamed: false }]
                if (outcome === 'throw') {
                    expect(answers[1]).toEqual({ ok: false, message: failure })
                    h.options.failure = { category: 'plugin', field: 'thrown', stage: 'output', httpStatus: null, sdkMessage: failure }
                    await h.finish(true, true, 'B', undefined, speech)
                    await expect(sending).rejects.toThrow(failure)
                } else {
                    expect(answers[1]).toEqual({ ok: true, value: 'BA!' })
                    if (joined) {
                        expect(answers[2]).toEqual({ ok: true })
                        expect(log).toEqual([...first, 'speak BA!', 'listener ' + primary])
                        expect(await h.visibleReply()).toBe(primary)
                        h.options.pageCalls = false
                        h.options.triggerStop = true
                    }
                    await h.finish(false, true, joined ? appended : 'A!', undefined,
                        [...speech, { text: answers[1].value!, streamed: false }], joined || undefined)
                    await expect(sending).resolves.toBe(!joined)
                    if (joined) {
                        expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }, { kind: 'ordinary' }])
                        expect(h.status()).toMatchObject({ stopped: true, dispatch: 'none' })
                    }
                }
            }
            const completed = outcome === 'complete' || outcome === 'enable'
            expect(log).toEqual(completed || joined ? [...first, 'speak BA!', 'listener ' + (joined ? primary : 'A!')] : first)
            expect(notices()).toEqual(completed ? ['A!'] : [])
            expect(await h.storedReply()).toBe(joined ? appended : outcome === 'throw' ? 'B' : 'A!')
            expect((await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages).toBe(2)
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(joined ? 2 : 1)
            expect(provider).not.toHaveBeenCalled()
            expect(tauriFetch).not.toHaveBeenCalled()
        } finally {
            resume.resolve()
            h.options.holdCancellation = false
            h.releaseCancellation()
            if (h.status().phase === 'running') controller.abort()
            await sending.catch(() => {})
            if (saving) api.removeRisuScriptHandler('editoutput', observeNext)
            if (outcome === 'save-speech') unregisterTTSPreprocessor(holdSpeech)
            lease?.release()
            boundary.native = false
            await unload()
        }
    })

    it.each([
        ['thrown', 'Synthetic handler failure.'], ['result', null], ['lost', 'Plugin sandbox terminated'], ['limit', null],
    ] as const)('surfaces an editoutput %s failure after the native reply is stored, without a TypeScript send', async (field, sdkMessage) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const calls: string[] = []
        const handler = (text: string) => { calls.push(text); return undefined }
        api.addRisuScriptHandler('editoutput', handler)
        const provider = h.stubProvider()
        h.options.onHostExchange = ({ serve }) => serve ? { state: 'closed' } : new Promise(() => {})
        h.options.failure = { category: 'plugin', field, stage: 'output', httpStatus: null, sdkMessage }
        try {
            const message = sdkMessage ?? (field === 'result' ? language.risuNest.plugins.generationTextResult : language.risuNest.plugins.generationTooLarge)
            const failure = expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toMatchObject({ message })
            await h.pending()
            await h.finish(true)
            await failure
            expect(calls).toEqual([])
            expect(provider).not.toHaveBeenCalled()
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            api.removeRisuScriptHandler('editoutput', handler)
        }
    })

    it('fails a send that the output stage declines after an editoutput call without calling the handler again', async () => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const calls: string[] = []
        const handler = (text: string) => { calls.push(text); return `${text} edited` }
        api.addRisuScriptHandler('editoutput', handler)
        const provider = h.stubProvider()
        const answers: NativeHostAnswerPart[] = []
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (answer) { answers.push(answer); return { state: 'closed' } }
            return { state: 'call', id: '1', call: { kind: 'script', mode: 'editoutput', text: 'Synthetic native reply' } }
        }
        // An output trigger the native stage cannot run after the reply was committed.
        h.options.failure = { category: 'invalid', field: 'triggerEffect-after-host', stage: 'output', httpStatus: null, sdkMessage: null }
        try {
            const failure = expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toMatchObject({ message: language.risuNest.nativeGeneration.unsupported })
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            await h.finish(true)
            await failure
            // The native failure ends the send: no TypeScript send follows, so the handler ran once.
            expect(calls).toEqual(['Synthetic native reply'])
            expect(provider).not.toHaveBeenCalled()
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            api.removeRisuScriptHandler('editoutput', handler)
        }
    })

    it.each([
        { count: 2, change: 'none' },
        { count: 0, change: 'none' },
        { count: 2, change: 'replace' },
        { count: 0, change: 'append' },
        { count: 2, change: 'stop' },
    ])('resends after empty choices only while the tail is owned (count=$count, change=$change)', async ({ count, change }) => {
        const h = await fixture({ messageCount: count })
        const controller = new AbortController()
        const events = await observeChatOutput('current')
        const spoken: string[] = []
        h.database.ttsAutoSpeech = true
        await stubSpeech(h, spoken)
        const resend = change === 'none'
        h.options.onReserve = () => {
            if (h.reserveRequests.length > (resend ? 2 : 1)) throw new Error('Unexpected empty choices resend')
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            const read = h.runtime.store.readConversationWindow.bind(h.runtime.store)
            let changed = false
            vi.spyOn(h.runtime.store, 'readConversationWindow').mockImplementation(async query => {
                const result = await read(query)
                if (!resend && !changed && result && query.limit === 1 && query.startIndex === undefined && query.anchorMessageId === undefined) {
                    changed = true
                    if (change === 'stop') controller.abort()
                    else await h.current.raw.commit({ expectedRevision: result.revision, conversations: [{
                        type: 'replace-range', characterId, conversationId, start: Math.max(0, count - 1), deleteCount: count ? 1 : 0,
                        messages: [{ role: 'user', data: 'Changed.', chatId: 'changed-tail' }],
                    }] })
                }
                return result
            })
            h.finishEmptyChoices(true)
            if (resend) {
                await Promise.race([h.pending(), sending])
                expect(h.reserveRequests).toHaveLength(2)
                expect(h.reserveRequests[1].intent).toEqual({ kind: 'ordinary' })
                await h.finish(false, true, 'Real reply.')
            }
            await expect(sending).resolves.toBe(resend)
            expect(changed).toBe(!resend)
            expect(h.reserveRequests).toHaveLength(resend ? 2 : 1)
            expect(spoken).toEqual([])
            expect(events.map(event => event.chat.message[event.messageIndex].data)).toEqual(resend ? ['Real reply.'] : [])
            const saved = (await h.current.raw.readConversation(characterId, conversationId))!.value.message
            expect(saved).toHaveLength(count + Number(resend || change === 'append'))
            expect(saved.some(row => row.chatId === 'native-answer')).toBe(false)
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('adopts a completed native send with no choices without reading a generated row', async () => {
        const h = await fixture()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        h.finishEmptyChoices()
        await expect(sending).resolves.toBe(true)
        expect(h.current.database.getDatabase().statics.messages).toBe(73)
        expect(await h.storedReply()).toBeUndefined()
        expect(h.runtime.getNativeGenerationGuards()).toHaveLength(0)
    })

    it.each([false, true])('adopts effects before waiting and the committed reply without JS history loading (lost execute reply=%s)', async lost => {
        const h = await fixture()
        h.options.lostExecuteReply = lost
        const end = await import('./generationEnd')
        const run = end.beginGenerationEndRun({ characterId, conversationId })
        const locale = await import('src/lang')
        if (lost) locale.changeLanguage('ko')
        const hanuraiContextLimitError = locale.language.errors.toomuchtoken
        const httpErrorPrefix = locale.language.errors.httpError
        const sending = run.capture(() => h.sendChat({ nativeIntent: 'ordinary' }))
        try { await h.pending() } finally {
            if (lost) locale.changeLanguage('en')
        }
        expect(h.current.database.getDatabase().statics.messages).toBe(73)
        expect(h.current.completeLeases).not.toHaveBeenCalled()
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
        expect(h.commands.indexOf('native_generation_host_init')).toBeLessThan(h.commands.indexOf('native_generation_reserve_ollama'))
        const { localTimeZone } = await import('./nativeHostCapture')
        const { host } = h.reserveRequests[0]
        expect(host).toEqual({
            cbs: {
                screenWidth: window.innerWidth, screenHeight: window.innerHeight,
                appVersion: h.current.database.appVer, language: h.database.language, browserLanguage: navigator.language,
            },
            monthNames: expectedMonthNames(),
            timeZone: localTimeZone(host.timeZone.end - 30 * 86_400_000),
            regexExcluded: false,
            hanuraiContextLimitError,
            httpErrorPrefix,
            localMiniLM: true,
            pageCalls: true,
            plugins: {
                settled: true, editProcess: 0, editOutput: 0, editDisplay: 0, replacerBeforeRequest: 0,
                replacerAfterRequest: 0, chatOutput: 0, bodyIntercepters: 0,
            },
        })
        expect(host.timeZone.end).toBeGreaterThan(Date.now())
        const lateEvents = await observeChatOutput()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(lateEvents).toEqual([])
        expect(h.commands).not.toContain('native_generation_host_exchange')
        const records: GenerationEndRecord[] = []
        const stop = end.subscribeGenerationEnd(record => { records.push(record) })
        try { run.finish('completed') } finally { stop() }
        const output = await h.lastStoredMessage()
        expect(output.data).toBe('Synthetic native reply')
        expect(await h.visibleReply()).toBe('Synthetic native reply')
        expect(records).toEqual([{ characterId, conversationId, reroll: false, status: 'completed', messageIds: [output.chatId] }])
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        h.options.unsupported = 'fallbackModels'
        const provider = h.stubProvider()
        const before = h.commands.length
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(h.commands.slice(before)).toEqual(['native_generation_reserve_ollama'])
        expect(provider).toHaveBeenCalledTimes(1)
        expect((await h.lastStoredMessage()).data).toBe('Synthetic TS reply')
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    }, 30_000)

    it('uses the preset chain for preview and redraws on Send and automatic Continue', async () => {
        const h = await fixture({ messageCount: 2 })
        const { addPresetFrom, getDatabase, getEffectivePresetId } = h.current.database
        const selected = getDatabase().botPresets[getDatabase().botPresetsId]
        const first = await addPresetFrom(selected.id, preset => {
            preset.name = 'First'
            preset.aiModel = 'ollama-hosted'
            preset.mainPrompt = 'Synthetic first prompt'
        })
        const second = await addPresetFrom(selected.id, preset => {
            preset.name = 'Second'
            preset.aiModel = 'ollama-hosted'
            preset.mainPrompt = 'Synthetic second prompt'
        })
        const db = getDatabase()
        db.presetChain = ' First , Second , First '
        const catalog = db.botPresets.map(({ id, name }) => ({ id, name }))
        const draws = [0, 0.5, 0.9]
        h.options.chainRandom = () => draws.shift()!
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        await getNativeOllamaSendRoute({ nativeIntent: 'ordinary' }, h.current.selected().chats[0])
        await expect(h.sendChat({ preview: true })).resolves.toBe(true)
        expect(boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_preset_chain'))
            .toEqual([['native_generation_preset_chain', { chain: db.presetChain, presets: catalog }]])
        expect(h.previewRequests[0].effectivePresetId).toBe(first)
        expect(getEffectivePresetId()).toBe(first)
        expect(getDatabase().mainPrompt).toBe('Synthetic first prompt')
        expect(getDatabase().botPresets[getDatabase().botPresetsId].id).toBe(selected.id)

        getDatabase().autoContinueChat = true
        h.options.onIssued = () => h.reserveRequests.length === 1
            ? h.finish(false, true, 'Partial', { kind: 'continue', usedContinueTokens: 5, unfinished: true })
            : h.finish()
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(h.reserveRequests.map(request => request.effectivePresetId)).toEqual([second, first])
        expect(getDatabase().botPresets[getDatabase().botPresetsId].id).toBe(selected.id)
    }, 30_000)

    it('retains a missing preset chain choice on refusal', async () => {
        const h = await fixture({ messageCount: 2 })
        const { activatePresetOverride, addPresetFrom, getDatabase } = h.current.database
        const selected = getDatabase().botPresets[getDatabase().botPresetsId]
        const other = await addPresetFrom(selected.id, preset => {
            preset.name = 'Other'
            preset.mainPrompt = 'Synthetic other prompt'
        })
        getDatabase().mainPrompt = 'Synthetic selected prompt'
        await activatePresetOverride(other)
        expect(getDatabase().mainPrompt).toBe('Synthetic other prompt')
        getDatabase().presetChain = ' '
        h.options.chainRandom = () => 0
        h.options.unsupported = 'memory-cache'
        const provider = h.stubProvider()
        const notices: string[] = []
        const stop = h.current.stores.alertStore.subscribe(alert => {
            if (alert.type === 'toast') notices.push(alert.msg)
        })
        try {
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
            expect(h.reserveRequests[0].effectivePresetId).toBe(selected.id)
            expect(provider).toHaveBeenCalledTimes(1)
            expect(getDatabase().mainPrompt).toBe('Synthetic selected prompt')
            expect(notices).toEqual(['Cannot find preset: '])
        } finally { stop() }
    }, 30_000)

    it.each(['chain', 'selection', 'pagehide'])('drops a stale preset chain choice after a %s change', async change => {
        const h = await fixture({ messageCount: 2 })
        const { addPresetFrom, changeToPresetById, getDatabase, getEffectivePresetId } = h.current.database
        const selected = getDatabase().botPresets[getDatabase().botPresetsId]
        await addPresetFrom(selected.id, preset => { preset.name = 'Other' })
        const manual = await addPresetFrom(selected.id, preset => { preset.name = 'Manual' })
        getDatabase().presetChain = 'Other'
        h.options.chainRandom = async () => {
            if (change === 'selection') await changeToPresetById(manual)
            else if (change === 'pagehide') window.dispatchEvent(new Event('pagehide'))
            else getDatabase().presetChain = ''
            return 0
        }
        await expect(h.sendChat({ preview: true })).resolves.toBe(false)
        expect(getEffectivePresetId()).toBe(change === 'selection' ? manual : selected.id)
        expect(h.previewRequests).toEqual([])
    })

    it('preserves a queued selection before preset chain admission', async () => {
        const h = await fixture({ messageCount: 2 })
        const { PersistentMutationFencedError } = await import('../storage/saveCoordinator')
        const { addPresetFrom, changeToPresetById, getDatabase, getEffectivePresetId } = h.current.database
        const selected = getDatabase().botPresets[getDatabase().botPresetsId]
        const other = await addPresetFrom(selected.id, preset => { preset.name = 'Other' })
        const manual = await addPresetFrom(selected.id, preset => { preset.name = 'Manual' })
        getDatabase().presetChain = 'Other'
        h.options.chainRandom = () => 0
        const read = h.runtime.store.readPreset.bind(h.runtime.store)
        let selecting: Promise<void> | undefined
        vi.spyOn(h.runtime.store, 'readPreset').mockImplementationOnce(id => {
            // The selection runs behind the body read and before the preview enters the same write queue.
            if (id === other) selecting = changeToPresetById(manual)
            return read(id)
        })
        await expect(h.sendChat({ preview: true })).rejects.toBeInstanceOf(PersistentMutationFencedError)
        await selecting
        expect(getEffectivePresetId()).toBe(manual)
        expect(h.previewRequests).toEqual([])
    })

    it('restores the selected preset before sending after the preset chain is cleared', async () => {
        const h = await fixture()
        const { activatePresetOverride, addPresetFrom, getDatabase, getEffectivePresetId } = h.current.database
        const selected = getDatabase().botPresets[getDatabase().botPresetsId]
        const selectedPrompt = getDatabase().mainPrompt
        const chainName = 'Synthetic chain preset'
        const chainPreset = await addPresetFrom(selected.id, preset => {
            preset.name = chainName
            preset.mainPrompt = 'Synthetic preset chain prompt'
        })
        getDatabase().presetChain = chainName
        await activatePresetOverride(chainPreset)
        expect(getDatabase().mainPrompt).toBe('Synthetic preset chain prompt')
        getDatabase().presetChain = ''

        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        const active = { id: getEffectivePresetId(), prompt: getDatabase().mainPrompt }
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(h.reserveRequests[0].effectivePresetId).toBe(selected.id)
        expect(active).toEqual({ id: selected.id, prompt: selectedPrompt })
    }, 30_000)

    it.each([
        { name: 'default OpenAI format on the bound preset', selectedModel: 'gpt4o', selectedFormat: LLMFormat.Mistral, boundFormat: undefined, native: true },
        { name: 'Responses on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.OpenAIResponseAPI, native: true },
        { name: 'Mistral on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.Mistral, native: true },
        { name: 'NanoGPT format on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.NanoGPT, native: false },
        { name: 'the OpenAI-compatible bound preset on web', selectedModel: 'ollama-hosted', selectedFormat: LLMFormat.Mistral, boundFormat: LLMFormat.OpenAICompatible, native: false, web: true },
    ])('uses $name even when the selected preset points to a different route', async ({ selectedModel, selectedFormat, boundFormat, native, web }) => {
        const h = await fixture({ messageCount: 2 })
        if (web) boundary.native = false
        const { addPresetFrom, getEffectivePresetId } = h.current.database
        const url = 'https://synthetic-openai.invalid/v1/chat/completions'
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = 'reverse_proxy'
            preset.customAPIFormat = boundFormat
            preset.customProxyRequestModel = 'synthetic-model'
            preset.forceReplaceUrl = url
        })
        h.database.aiModel = selectedModel
        h.database.customAPIFormat = selectedFormat
        h.database.usePlainFetch = true
        h.current.selected().chats[0].promptPresetId = bound
        h.database.presetChain = 'Ignored for a bound conversation'
        const provider = vi.spyOn(globalThis, 'fetch').mockResolvedValue(Response.json({
            choices: [{ message: { role: 'assistant', content: 'Synthetic Custom API reply' } }],
        }))
        if (!native) h.options.unsupported = 'model'
        expect(getEffectivePresetId()).toBe(selectedPreset.id)

        const send = h.sendChat({ nativeIntent: 'ordinary' })
        if (native) await Promise.race([h.pending().then(() => h.finish()), send])
        await expect(send).resolves.toBe(true)
        expect(getEffectivePresetId()).toBe(bound)
        expect(h.database.customAPIFormat).toBe(boundFormat ?? LLMFormat.OpenAICompatible)
        expect(h.reserveRequests.map(request => request.effectivePresetId)).toEqual(native ? [bound] : [])
        expect(provider).toHaveBeenCalledTimes(native ? 0 : 1)
        if (!native) {
            const [destination, request] = provider.mock.calls[0]
            expect(String(destination)).toBe(url)
            expect(request?.method).toBe('POST')
        }
        expect((await h.lastStoredMessage()).data).toBe(native ? 'Synthetic native reply' : 'Synthetic Custom API reply')
    }, 30_000)

    it.each([LLMFormat.Anthropic, LLMFormat.GoogleCloud, LLMFormat.OpenAICompatible])(
        'keeps device credentials out of a custom model fallback for format %s', async format => {
            const h = await fixture({ messageCount: 2 })
            const id = 'xcustom:::empty-key'
            const url = 'https://synthetic-custom.invalid/v1'
            const model = { id, name: 'Synthetic', internalId: 'synthetic', format, flags: [6, 8], tokenizer: 1, url, key: '', params: '' }
            if (format === LLMFormat.OpenAICompatible) Reflect.deleteProperty(model, 'key')
            Object.assign(h.database, { aiModel: id, customModels: [model], usePlainFetch: true, useStreaming: false,
                openAIKey: 'unused-openai', claudeAPIKey: 'unused-claude', google: { accessToken: 'unused-google' } })
            h.options.unsupported = 'fallbackModels'
            const provider = format === LLMFormat.GoogleCloud
                ? vi.mocked(tauriFetch).mockImplementation(async () => Response.json({
                    candidates: [{ content: { role: 'model', parts: [{ text: 'Synthetic reply' }] }, finishReason: 'STOP' }],
                }))
                : vi.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json({
                    choices: [{ message: { role: 'assistant', content: 'Synthetic reply' } }],
                    content: [{ type: 'text', text: 'Synthetic reply' }],
                }))
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
            expect(h.reserveRequests).toHaveLength(1)
            const [destination, init] = provider.mock.calls.find(([input]) => String(input).startsWith(url))!
            const headers = new Headers(init?.headers)
            expect(JSON.stringify([destination, [...headers.entries()], init?.body])).not.toContain('unused-')
            if (format === LLMFormat.GoogleCloud) expect(new URL(String(destination)).searchParams.get('key')).toBe('')
            else if (format === LLMFormat.Anthropic) expect(headers.get('x-api-key')).toBe('')
            else expect(headers.get('authorization')).toBe('Bearer ')
        }, 30_000)

    it('keeps native Vertex fallback tokens in memory for the current service account only', async () => {
        const h = await fixture({ messageCount: 2 })
        const { requestChatDataMain } = await import('./request/request')
        const { getRequestLog } = await import('../globalApi.svelte')
        const expires = Date.now() + 7_200_000
        Object.assign(h.database, {
            google: { projectId: 'synthetic-project', accessToken: 'unused-google' }, vertexRegion: 'us-central1',
            vertexClientEmail: 'one@synthetic.iam.gserviceaccount.com',
            vertexPrivateKey: JSON.parse(readFileSync('tests/fixtures/rust-core/providers/google/requests.cases.json', 'utf8')).baseDb.vertexPrivateKey,
            vertexAccessToken: 'unused-stored', vertexAccessTokenExpires: expires,
        })
        const request = (previewBody = false) => requestChatDataMain({
            staticModel: 'gemini-2.5-flash-vertex', formated: [{ role: 'user', content: 'Synthetic' }], bias: {}, previewBody,
        }, 'model')
        let issued = 0
        vi.spyOn(globalThis, 'fetch').mockImplementation(async (url, init) => {
            expect(String(url)).toBe('https://oauth2.googleapis.com/token')
            expect(init?.redirect).toBe('error')
            return Response.json({ access_token: 'synthetic-mint-' + ++issued })
        })
        const wire: string[] = []
        vi.mocked(tauriFetch).mockImplementation(async (url, init) => {
            expect(new URL(String(url)).origin).toBe('https://us-central1-aiplatform.googleapis.com')
            wire.push(new Headers(init?.headers).get('authorization'))
            return Response.json({ candidates: [{ content: { role: 'model', parts: [{ text: 'Synthetic reply' }] }, finishReason: 'STOP' }] })
        })

        expect(JSON.parse(String((await request(true)).result)).headers.Authorization).toBe('Bearer [redacted]')
        expect(issued).toBe(0)
        await Promise.all([request(), request()])
        expect(wire, 'fresh service account').toEqual(['Bearer synthetic-mint-1', 'Bearer synthetic-mint-1'])
        h.database.vertexClientEmail = 'two@synthetic.iam.gserviceaccount.com'
        await request()
        h.database.google.projectId = 'different-project'
        await request()
        const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 3_600_000)
        await request()
        clock.mockRestore()
        h.database.vertexPrivateKey = 'invalid replacement'
        await expect(request()).rejects.toThrow('Invalid Vertex private key')
        h.database.vertexRegion = 'synthetic.invalid/'
        await expect(request()).resolves.toMatchObject({ type: 'fail', result: 'Invalid Vertex AI region.' })
        expect(wire).toEqual([1, 1, 2, 3, 4].map(n => 'Bearer synthetic-mint-' + n))
        expect(h.database.vertexAccessToken).toBe('unused-stored')
        expect(h.database.vertexAccessTokenExpires).toBe(expires)
        expect(getRequestLog().includes('synthetic-mint-')).toBe(false)

        const { updateNativeOllamaGeneration } = await import('../storage/deviceSettings')
        updateNativeOllamaGeneration(false)
        h.database.vertexRegion = 'global'
        expect(JSON.parse(String((await request(true)).result)).headers.Authorization).toBe('Bearer unused-stored')
    }, 30_000)

    it('uses only the custom endpoint and its key for native opt-in fallback formats', async () => {
        const h = await fixture({ messageCount: 2 })
        const { requestChatDataMain } = await import('./request/request')
        const id = 'xcustom:::fallback'
        const url = 'https://synthetic-custom.invalid/v1/generate'
        Object.assign(h.database, { usePlainFetch: true, vertexAccessToken: 'unused-vertex', vertexAccessTokenExpires: Date.now() + 60_000,
            google: { accessToken: 'unused-google' }, mancerHeader: 'unused-mancer', novellistAPI: 'unused-novellist',
            textgenWebUIBlockingURL: 'https://unused-ooba.invalid/api', textgenWebUIStreamURL: 'wss://synthetic-stream.invalid/api',
            claudeAPIKey: 'unused-claude' })
        const request = (format: LLMFormat, key: string, previewBody = true, forceStreaming = false) => {
            h.database.customModels = [{ id, name: 'Synthetic', internalId: 'synthetic', format, flags: [], tokenizer: 1, url, key, params: '' }]
            return requestChatDataMain({ staticModel: id, formated: [{ role: 'user', content: 'Synthetic' }], bias: {}, previewBody, forceStreaming }, 'model')
        }
        for (const format of [LLMFormat.VertexAIGemini, LLMFormat.NovelList, LLMFormat.OobaLegacy]) {
            const preview = await request(format, 'own-key')
            expect(preview.type).toBe('success')
            const encoded = String(preview.result)
            expect(encoded).not.toContain('unused-')
            const data = JSON.parse(encoded)
            if (format === LLMFormat.VertexAIGemini) {
                expect(data.url).toBe(url + '/models/synthetic:generateContent?key=own-key')
                const blank = JSON.parse(String((await request(format, '')).result))
                expect(blank.url).toBe(url + '/models/synthetic:generateContent?key=')
                expect(blank.headers.Authorization, 'empty Vertex model key').toBe('Bearer ')
            }
            else expect(data.url).toBe(url)
            if (format === LLMFormat.OobaLegacy) expect(data.headers['X-API-KEY']).toBe('own-key')
            else expect(data.headers.Authorization).toBe('Bearer own-key')
        }
        const socket = await request(LLMFormat.OobaLegacy, 'own-key', true, true)
        expect(JSON.parse(String(socket.result))).toMatchObject({ url: 'wss://synthetic-stream.invalid/api/v1/stream', headers: {} })
        expect(String(socket.result)).not.toContain('own-key')
        const provider = vi.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json({ output: 'Synthetic reply' }))
        const reply = await request(LLMFormat.NovelAI, 'own-key', false)
        expect(reply.type).toBe('success')
        const [destination, init] = provider.mock.calls[0]
        expect(String(destination)).toBe(url)
        expect(new Headers(init?.headers).get('authorization')).toBe('Bearer own-key')

        const { updateNativeOllamaGeneration } = await import('../storage/deviceSettings')
        updateNativeOllamaGeneration(false)
        const disabled = await request(LLMFormat.Anthropic, '')
        expect(JSON.parse(String(disabled.result)).headers['x-api-key']).toBe('unused-claude')
    }, 30_000)

    it('routes by the main model override of the selected, bound or protected settings', async () => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const active = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(active.id, preset => {
            preset.aiModel = 'ollama-hosted'
            preset.seperateModelsForAxModels = true
            const models = { memory: '', emotion: '', translate: '', otherAx: '', model: 'unwired-model' }
            preset.seperateModels = models
        })
        const chat = h.current.selected().chats[0]
        const route = (continuing = false) => getNativeOllamaSendRoute({ nativeIntent: 'ordinary', continue: continuing }, chat)
        h.database.aiModel = 'unwired-model'
        const models = { ...h.database.seperateModels, model: 'mistral-small-latest' }
        h.database.seperateModels = models
        h.database.seperateModelsForAxModels = false
        await expect(route()).resolves.toBe('unavailable')
        h.database.seperateModelsForAxModels = true
        await expect(route()).resolves.toBe('native')
        await expect(route(true)).resolves.toBe('unavailable')
        chat.promptPresetId = bound
        await expect(route()).resolves.toBe('unavailable')
        h.database.doNotChangeSeperateModels = true
        await expect(route()).resolves.toBe('native')
        Object.assign(h.database.seperateModels, { model: '' })
        await expect(route(true)).resolves.toBe('native')
    })

    it('uses the bound custom model record to choose a native request format', async () => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const id = 'xcustom:::bound'
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const chat = h.current.selected().chats[0]
        chat.promptPresetId = await h.current.database.addPresetFrom(selectedPreset.id, preset => { preset.aiModel = id })
        const route = (continuing = false) => getNativeOllamaSendRoute({ nativeIntent: 'ordinary', continue: continuing }, chat)
        await expect(route()).resolves.toBe('unavailable')
        for (const format of [LLMFormat.OpenAICompatible, LLMFormat.OpenAIResponseAPI, LLMFormat.Anthropic,
            LLMFormat.GoogleCloud, LLMFormat.Mistral, LLMFormat.Cohere, LLMFormat.AWSBedrockClaude]) {
            h.database.customModels = [{ id, format, name: 'Synthetic', internalId: 'synthetic', flags: [], tokenizer: 0,
                url: 'https://synthetic.invalid/', key: '', params: '' }]
            await expect(route()).resolves.toBe(format === LLMFormat.AWSBedrockClaude ? 'unavailable' : 'native')
            await expect(route(true)).resolves.toBe('unavailable')
        }
    })

    it.each([
        { format: LLMFormat.Ollama, continuing: false, expected: 'native' },
        { format: undefined, continuing: false, expected: 'native' },
        { format: LLMFormat.Ollama, continuing: true, expected: 'unavailable' },
        { format: LLMFormat.OpenAICompatible, continuing: false, expected: 'native' },
        { format: LLMFormat.OpenAIResponseAPI, continuing: false, expected: 'native' },
        { format: LLMFormat.Anthropic, continuing: false, expected: 'native' },
        { format: LLMFormat.Anthropic, continuing: true, expected: 'unavailable' },
        { format: LLMFormat.Mistral, continuing: false, expected: 'native' },
    ])('uses the bound Cloud preset and root format $format for Continue=$continuing', async ({ format, continuing, expected }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = 'ollama-cloud'
        })
        h.database.aiModel = 'ollama-hosted'
        Object.assign(h.database, { ollamaRequestFormat: format })
        const chat = h.current.selected().chats[0]
        chat.promptPresetId = bound

        await expect(getNativeOllamaSendRoute({ nativeIntent: 'ordinary', continue: continuing }, chat)).resolves.toBe(expected)
        expect(h.reserveRequests).toEqual([])
    })

    it.each([
        { model: 'gpt-5.5', continuing: false, expected: 'native' },
        { model: 'gpt-5-mini', continuing: false, expected: 'native' },
        { model: 'gpt41-mini', continuing: false, expected: 'native' },
        { model: 'gpt-5.5-response-api', continuing: false, expected: 'native' },
        { model: 'gpt41-mini-response-api', continuing: false, expected: 'native' },
        { model: 'gpt-unregistered-response-api', continuing: false, expected: 'unavailable' },
        { model: 'gpt-5.5-response-api', continuing: true, expected: 'unavailable' },
        { model: 'instructgpt35', continuing: false, expected: 'native' },
        { model: 'gpt-5.5', continuing: true, expected: 'unavailable' },
        { model: 'gemini-flash-latest', continuing: false, expected: 'native' },
        { model: 'gemini-flash-lite-latest', continuing: false, expected: 'native' },
        { model: 'gemini-2.5-flash-lite', continuing: false, expected: 'native' },
        { model: 'gemini-2.5-pro', continuing: false, expected: 'native' },
        { model: 'gemini-2.5-pro', continuing: true, expected: 'unavailable' },
        { model: 'gemini-flash-latest', continuing: true, expected: 'unavailable' },
        { model: 'gemini-flash-lite-latest', continuing: false, remoteCount: true, expected: 'native' },
        { model: 'gemini-flash-latest-vertex', continuing: false, remoteCount: true, expected: 'native' },
        { model: 'gemini-flash-latest-vertex', continuing: true, expected: 'unavailable' },
        { model: 'gemini-unregistered-flash-vertex', continuing: false, expected: 'unavailable' },
        { model: 'gemini-unregistered-flash', continuing: false, expected: 'unavailable' },
        { model: 'gemini-2.5-flash-image', continuing: false, expected: 'native' },
        { model: 'gemini-2.5-flash-image', continuing: true, expected: 'unavailable' },
        { model: 'instructgpt35', continuing: true, expected: 'unavailable' },
        { model: 'novelai', continuing: false, expected: 'native' },
        { model: 'novelai_kayra', continuing: false, expected: 'native' },
        { model: 'novelai_kayra', continuing: true, expected: 'unavailable' },
        { model: 'novellist', continuing: false, expected: 'native' },
        { model: 'novellist_damsel', continuing: false, expected: 'native' },
        { model: 'novellist', continuing: true, expected: 'unavailable' },
        { model: 'novellist_damsel', continuing: true, expected: 'unavailable' },
        { model: 'echo_model', continuing: false, expected: 'native' },
        { model: 'echo_model', continuing: true, expected: 'unavailable' },
        { model: 'pluginmodel:::synthetic', continuing: false, expected: 'native' },
        { model: 'pluginmodel:::synthetic', continuing: true, expected: 'unavailable' },
    ])('routes bound direct model $model for Continue=$continuing and API count=$remoteCount', async ({ model, continuing, remoteCount, expected }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = model
            preset.customAPIFormat = LLMFormat.Anthropic
        })
        h.database.googleClaudeTokenizing = remoteCount ?? false
        const chat = h.current.selected().chats[0]
        chat.promptPresetId = bound
        await expect(getNativeOllamaSendRoute({ nativeIntent: 'ordinary', continue: continuing }, chat)).resolves.toBe(expected)
        expect(h.reserveRequests).toEqual([])
    })

    it.each(['', '-vertex'])('routes exactly the Google models of the native Gemini catalog with suffix "%s"', async (suffix) => {
        const catalog = JSON.parse(readFileSync('tests/fixtures/rust-core/providers/google/catalog.expected.json', 'utf8'))
        const entries: { record: { id: string; flags: number[] } }[] = catalog.cases[0].result.entries
        const native = new Set(entries.filter(({ record }) => !suffix || !record.flags.includes(LLMFlags.hasImageOutput))
            .map(({ record }) => record.id))
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const { GoogleModels } = await import('../model/providers/google')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const chat = h.current.selected().chats[0]
        const routes: [string, string][] = []
        for (const model of GoogleModels) {
            const id = model.id + suffix
            chat.promptPresetId = await h.current.database.addPresetFrom(selectedPreset.id, preset => { preset.aiModel = id })
            routes.push([id, await getNativeOllamaSendRoute({ nativeIntent: 'ordinary' }, chat)])
        }
        expect(native.size).toBe(suffix ? 43 : 49)
        expect(routes, 'Gemini native image route').toEqual(GoogleModels.map(model => [model.id + suffix, native.has(model.id) ? 'native' : 'unavailable']))
        expect(h.reserveRequests).toEqual([])
    }, 30_000)

    it.each([
        { continuing: false, expected: 'native' },
        { continuing: true, expected: 'unavailable' },
    ])('routes the bound Custom API in the Gemini format for Continue=$continuing', async ({ continuing, expected }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = 'reverse_proxy'
            preset.customAPIFormat = LLMFormat.GoogleCloud
        })
        const chat = h.current.selected().chats[0]
        chat.promptPresetId = bound
        await expect(getNativeOllamaSendRoute({ nativeIntent: 'ordinary', continue: continuing }, chat)).resolves.toBe(expected)
        expect(h.reserveRequests).toEqual([])
    })

    it.each([
        { selectedModel: 'openrouter/auto', boundModel: 'risu/free', boundInstruct: false, continuing: false, selected: 'native', bound: 'native' },
        { selectedModel: 'risu/free', boundModel: 'openai/gpt-4o-mini', boundInstruct: true, continuing: false, selected: 'native', bound: 'unavailable' },
        { selectedModel: 'risu/free', boundModel: 'openai/gpt-4o-mini', boundInstruct: false, continuing: false, selected: 'native', bound: 'native' },
        { selectedModel: 'openrouter/auto', boundModel: 'openai/gpt-4o-mini', boundInstruct: false, continuing: true, selected: 'unavailable', bound: 'unavailable' },
    ])('routes OpenRouter using the selected or bound model for Continue=$continuing', async ({
        selectedModel, boundModel, boundInstruct, continuing, selected, bound,
    }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const activePreset = h.database.botPresets[h.database.botPresetsId]
        const boundId = await h.current.database.addPresetFrom(activePreset.id, preset => {
            preset.aiModel = 'openrouter'
            preset.openrouterRequestModel = boundModel
            preset.useInstructPrompt = boundInstruct
        })
        await h.current.database.updatePresetById(activePreset.id, preset => {
            preset.aiModel = 'openrouter'
            preset.openrouterRequestModel = selectedModel
            preset.useInstructPrompt = false
        })
        const chat = h.current.selected().chats[0]
        const intent = { nativeIntent: 'ordinary' as const, continue: continuing }
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe(selected)
        chat.promptPresetId = boundId
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe(bound)
        expect(h.reserveRequests).toEqual([])
    })

    it.each([
        { activeModel: 'echo', boundModel: 'nanogpt', boundFormat: LLMFormat.Anthropic, active: 'unavailable', bound: 'native' },
        { activeModel: 'nanogpt', boundModel: 'reverse_proxy', boundFormat: LLMFormat.NanoGPTResponses, active: 'native', bound: 'unavailable' },
        { activeModel: 'nanogpt', boundModel: 'reverse_proxy', boundFormat: LLMFormat.NanoGPTMessages, active: 'native', bound: 'unavailable' },
        { activeModel: 'nanogpt', boundModel: 'reverse_proxy', boundFormat: LLMFormat.NanoGPTLegacy, active: 'native', bound: 'unavailable' },
    ])('routes ordinary stock NanoGPT for the active or bound preset ($boundFormat)', async ({
        activeModel, boundModel, boundFormat, active, bound,
    }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const boundId = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = boundModel
            preset.customAPIFormat = boundFormat
        })
        await h.current.database.updatePresetById(selectedPreset.id, preset => {
            preset.aiModel = activeModel
        })
        const chat = h.current.selected().chats[0]
        const intent = { nativeIntent: 'ordinary' as const }
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe(active)
        await expect(getNativeOllamaSendRoute({ ...intent, continue: true }, chat)).resolves.toBe('unavailable')
        chat.promptPresetId = boundId
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe(bound)
        await expect(getNativeOllamaSendRoute({ ...intent, continue: true }, chat)).resolves.toBe('unavailable')
        expect(h.reserveRequests).toEqual([])
    })

    it.each([
        ['deepseek-v4-pro', 'deepseek-unregistered'], ['deepseek-v4-flash', 'deepseek-unregistered'],
        ['deepseek-chat', 'deepseek-unregistered'], ['deepseek-reasoner', 'deepseek-unregistered'],
        ['deepinfra_deepseek-ai/DeepSeek-V3', 'deepinfra_unregistered/model'], ['deepinfra_google/gemma-2-9b-it', 'deepinfra_unregistered/model'],
    ])(
        'routes stock %s for active and bound ordinary Send',
        async (model, unregistered) => {
            const h = await fixture({ messageCount: 2 })
            const { getNativeOllamaSendRoute } = await import('./index.svelte')
            const selectedPreset = h.database.botPresets[h.database.botPresetsId]
            const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
                preset.aiModel = model
                preset.deepseekThinkingType = 'enabled'
                preset.deepseekReasoningEffort = 'max'
            })
            await h.current.database.updatePresetById(selectedPreset.id, preset => {
                preset.aiModel = unregistered
            })
            const chat = h.current.selected().chats[0]
            const intent = { nativeIntent: 'ordinary' as const }
            await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('unavailable')
            chat.promptPresetId = bound
            await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('native')
            await expect(getNativeOllamaSendRoute({ ...intent, continue: true }, chat)).resolves.toBe('unavailable')
            chat.promptPresetId = undefined
            await h.current.database.updatePresetById(selectedPreset.id, preset => {
                preset.aiModel = model
            })
            await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('native')
            expect(h.reserveRequests).toEqual([])
        },
    )

    it.each([
        { model: 'mistral-small-latest' }, { model: 'mistral-medium-latest' }, { model: 'mistral-large-2411' },
        { model: 'open-mistral-nemo' }, { model: 'mistral-large-latest' }, { model: 'reverse_proxy', format: LLMFormat.Mistral },
    ])('routes ordinary Mistral $model for the bound preset', async ({ model, format }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = model
            if (format !== undefined) preset.customAPIFormat = format
        })
        await h.current.database.updatePresetById(selectedPreset.id, preset => {
            preset.aiModel = 'mistral-tiny'
        })
        const chat = h.current.selected().chats[0]
        const intent = { nativeIntent: 'ordinary' as const }
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('unavailable')
        chat.promptPresetId = bound
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('native')
        await expect(getNativeOllamaSendRoute({ ...intent, continue: true }, chat)).resolves.toBe('unavailable')
        expect(h.reserveRequests).toEqual([])
    })

    it.each(['kobold', 'ooba', 'mancer', 'horde:::worker/Model', 'horde:::auto'])('routes ordinary chat-template model %s for the bound preset', async model => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = model
        })
        await h.current.database.updatePresetById(selectedPreset.id, preset => {
            preset.aiModel = 'mistral-tiny'
        })
        const chat = h.current.selected().chats[0]
        const intent = { nativeIntent: 'ordinary' as const }
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('unavailable')
        chat.promptPresetId = bound
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('native')
        await expect(getNativeOllamaSendRoute({ ...intent, continue: true }, chat)).resolves.toBe('unavailable')
        expect(h.reserveRequests).toEqual([])
    })

    it.each([
        { model: 'cohere-command-r' }, { model: 'cohere-command-r-plus' }, { model: 'cohere-command-r-08-2024' },
        { model: 'cohere-command-r-03-2024' }, { model: 'cohere-command-r-plus-08-2024' }, { model: 'cohere-command-r-plus-04-2024' },
        { model: 'reverse_proxy', format: LLMFormat.Cohere },
    ])('routes ordinary Cohere $model for the bound preset', async ({ model, format }) => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = model
            if (format !== undefined) preset.customAPIFormat = format
        })
        await h.current.database.updatePresetById(selectedPreset.id, preset => {
            preset.aiModel = 'command-r'
        })
        const chat = h.current.selected().chats[0]
        const intent = { nativeIntent: 'ordinary' as const }
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('unavailable')
        chat.promptPresetId = bound
        await expect(getNativeOllamaSendRoute(intent, chat)).resolves.toBe('native')
        await expect(getNativeOllamaSendRoute({ ...intent, continue: true }, chat)).resolves.toBe('unavailable')
        expect(h.reserveRequests).toEqual([])
    })

    it.each<{ name: string; model: string; override?: string; prefix: 'httpError' | null; format?: LLMFormat }>([
        { name: 'OpenAI-compatible Custom API', model: 'reverse_proxy', prefix: 'httpError' },
        { name: 'direct Claude', model: 'claude-sonnet-4-6', prefix: null },
        { name: 'Ollama overridden by Custom API', model: 'ollama-hosted', override: 'reverse_proxy', prefix: 'httpError' },
        { name: 'Cloud Chat', model: 'ollama-cloud', prefix: 'httpError', format: LLMFormat.OpenAICompatible },
        { name: 'Cloud Responses', model: 'ollama-cloud', prefix: 'httpError', format: LLMFormat.OpenAIResponseAPI },
        { name: 'Cloud Messages', model: 'ollama-cloud', prefix: null, format: LLMFormat.Anthropic },
    ])('presents the native HTTP failure for $name without sending again', async ({ model, prefix, format, override }) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('../../lang')
        h.database.aiModel = model
        if (override) {
            h.database.seperateModelsForAxModels = true
            Object.assign(h.database.seperateModels, { model: override })
        }
        const claude = model === 'claude-sonnet-4-6' || format === LLMFormat.Anthropic
        if (format !== undefined) h.database.ollamaRequestFormat = format
        else if (!claude) h.database.customAPIFormat = LLMFormat.OpenAICompatible
        h.options.failure = { category: 'http', stage: 'status', field: null, httpStatus: 503,
            prefix, sdkMessage: ' Synthetic provider unavailable.\n' }
        const provider = claude ? stubClaudeProvider() : h.stubProvider()

        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        const message = prefix ? `${language.errors[prefix]} Synthetic provider unavailable.` : 'Synthetic provider unavailable.'
        await h.pending()
        await h.finish(true, false)
        // TS returns a provider failure as `fail`, shows it through its error response and returns false.
        await expect(sending).resolves.toBe(false)
        expect(get(alerts)).toMatchObject({ type: 'error', msg: message })
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
    })

    it.each<{ name: string; failure?: Pick<NativeGenerationFailure, 'category' | 'stage' | 'field'>; reservation?: string
        ran?: boolean; message?: 'toomuchtoken' | 'requestHeader' }>([
        { name: 'an unsupported preparation', failure: { category: 'unsupported', stage: 'preparation', field: 'lua-host:synthetic' } },
        { name: 'an invalid preparation', failure: { category: 'invalid', stage: 'preparation', field: 'effect' } },
        { name: 'a tokenizer preparation', failure: { category: 'tokenizer', stage: 'preparation', field: 'tokenizer' } },
        { name: 'a context limit in preparation', failure: { category: 'context-limit', stage: 'preparation', field: null }, message: 'toomuchtoken' },
        { name: 'an unsupported request', failure: { category: 'unsupported', stage: 'request', field: 'max-tokens-form' }, ran: true },
        { name: 'a request header limit', failure: { category: 'limit', stage: null, field: 'request-header-bytes' }, ran: true },
        { name: 'a request header name', failure: { category: 'type', stage: 'request', field: 'header-name' }, ran: true, message: 'requestHeader' },
        { name: 'an unsupported output', failure: { category: 'unsupported-output', stage: 'output', field: 'modules-changed' }, ran: true },
        { name: 'an invalid output', failure: { category: 'invalid', stage: 'output', field: 'output-effects' }, ran: true },
        { name: 'an invalid reservation', reservation: 'invalid:effect' },
        { name: 'a tokenizer reservation', reservation: 'tokenizer:tokenizer' },
        { name: 'a context limit at reservation', reservation: 'context-limit', message: 'toomuchtoken' },
    ])('presents $name in the app language without sending again', async ({ failure, reservation, ran, message }) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('../../lang')
        const expected = message === 'toomuchtoken' ? language.errors.toomuchtoken
            : message === 'requestHeader' ? language.risuNest.nativeGeneration.requestHeader
            : language.risuNest.nativeGeneration.unsupported
        if (reservation) h.options.onReserve = () => { throw { code: 'validation', message: `native-generation:${reservation}` } }
        if (failure) h.options.failure = { ...failure, httpStatus: null, sdkMessage: null }
        h.options.preparationFailure = !!failure && !ran
        const provider = h.stubProvider()

        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const sending = h.sendChat({ nativeIntent: 'ordinary' }).catch((error: Error) => error)
        if (ran) {
            await h.pending()
            await h.finish(true, false)
        }
        // TS shows a context limit through its error response and returns false; the others reject the send.
        if (message === 'toomuchtoken') {
            expect(await sending).toBe(false)
            expect(get(alerts)).toMatchObject({ type: 'error', msg: expected })
        } else expect(await sending).toMatchObject({ message: expected })
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(reservation ? 0 : 1)
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
        // The send reports the failure after the failed attempt is adopted and settled.
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        if (!reservation) expect(h.current.database.getDatabase().statics.messages).toBe(73)
    })

    it.each([false, true])('distinguishes the MultiGen tool conflict from a thrown listing error (conflict=%s)', async conflict => {
        const h = await fixture({ messageCount: 2 })
        Object.assign(h.database, { aiModel: 'gpt-5-mini', genTime: 2, inlayErrorResponse: true })
        const message = conflict ? 'MultiGen mode cannot be used with tool calls. Please disable one of them.' : 'Synthetic listing error'
        h.options.failure = { category: conflict ? 'decode' : 'sdk', stage: 'request', field: conflict ? 'multi-gen-tools' : null,
            httpStatus: null, sdkMessage: message }
        const sending = h.sendChat({ nativeIntent: 'ordinary' }).then(sent => ({ sent }), (error: Error) => ({ thrown: error.message }))
        await h.pending()
        await h.finish(true, false)
        expect(await sending).toEqual(conflict ? { sent: false } : { thrown: message })
        expect((await h.lastStoredMessage()).data).toBe('Synthetic interaction row 1' + (conflict ? '\n```risuerror\n' + message + '\n```' : ''))
    })

    it.each([false, true])('reports native failure and retains a committed fallback row (with output=%s)', async withOutput => {
        const h = await fixture()
        const events = await observeChatOutput()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        const failed = expect(sending).rejects.toThrow('Synthetic provider failure')
        await h.pending()
        await h.finish(true, withOutput)
        await failed
        expect(await h.storedReply()).toBe(withOutput ? 'Synthetic native reply' : undefined)
        expect(await h.visibleReply()).toBe(withOutput ? 'Synthetic native reply' : undefined)
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        expect(events).toEqual([])
    })

    it.each([
        { name: 'keeps the last five', emotions: ['Sad', 'Missing', 'Happy', 'Sad', 'Happy'], failed: false,
            recorded: ['Calm', 'Sad', 'Happy', 'Sad', 'Happy'] },
        { name: 'skips a name without an image', emotions: ['Missing'], failed: false, recorded: ['Calm', 'Calm'] },
        { name: 'records a failed send that kept its reply', emotions: ['Sad'], failed: true, recorded: ['Calm', 'Calm', 'Sad'] },
    ])('records the output emotions of an adopted native reply ($name)', async ({ emotions, failed, recorded }) => {
        const images: [string, string][] = [['Calm', 'assets/calm.png'], ['Happy', 'assets/happy.png'], ['Sad', 'assets/sad.png']]
        const h = await fixture({ messageCount: 2, emotionImages: images })
        const { CharEmotion } = h.current.stores
        const earlier: [string, string, number][] = [['Calm', 'assets/calm.png', 1], ['Calm', 'assets/calm.png', 2]]
        CharEmotion.set({ [characterId]: structuredClone(earlier) })
        let updates = 0
        const unsubscribe = CharEmotion.subscribe(() => { updates++ })
        const settle = h.runtime.settleNativeGeneration.bind(h.runtime)
        const atAdoption: unknown[] = []
        vi.spyOn(h.runtime, 'settleNativeGeneration').mockImplementation(async status => {
            atAdoption.push(structuredClone(get(CharEmotion)))
            return settle(status)
        })
        h.options.emotions = emotions
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            const settled = failed ? expect(sending).rejects.toThrow('Synthetic provider failure') : expect(sending).resolves.toBe(true)
            await h.pending()
            await h.finish(failed)
            await settled
            expect(atAdoption).toEqual([{ [characterId]: earlier }])
            const history = get(CharEmotion)[characterId]
            expect(history.map(([name]) => name)).toEqual(recorded)
            expect(history.map(([name, image]) => [name, image]))
                .toEqual(recorded.map(name => images.find(([imageName]) => imageName === name)))
            expect(updates).toBe(recorded.length === earlier.length ? 1 : 2)
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            unsubscribe()
            if (h.status().phase === 'running') await h.finish(true, false)
        }
    })

    it('releases the previous page child before a tool-free native Send', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const { updateNativeOllamaGeneration } = await import('../storage/deviceSettings')
        const { Command } = await import('@tauri-apps/plugin-shell')
        const { getMCPMeta, MCPs } = await import('./mcp/mcp')
        const entry = 'stdio:{"command":"node","args":["previous-page.js"]}'
        const info = { protocolVersion: '2025-03-26', capabilities: {}, serverInfo: { name: 'Page', version: '1' } }
        let stdout!: (line: string) => void
        let live = false
        let rejectStop = true
        vi.spyOn(Command, 'create').mockReturnValue({
            on: vi.fn(),
            stdout: { on: (_event: string, listener: typeof stdout) => { stdout = listener } },
            spawn: async () => {
                live = true
                return {
                    kill: async () => {
                        if (rejectStop) throw new Error('Synthetic process still running')
                        live = false
                    },
                    write: async (line: string) => {
                        const { id, method } = JSON.parse(line)
                        if (id) stdout(JSON.stringify({ jsonrpc: '2.0', id, result: method === 'initialize' ? info : {} }))
                    },
                }
            },
        } as never)
        expect(updateNativeOllamaGeneration(false)).toBe(true)
        const opening = getMCPMeta([entry])
        try {
            await vi.waitFor(() => expect(get(alertStore).type).toBe('ask'))
            alertStore.set({ type: 'none', msg: 'yes' })
            await expect(opening).resolves.toMatchObject({ [entry]: info })
            expect(live).toBe(true)
            expect(updateNativeOllamaGeneration(true)).toBe(true)
            let liveAtExecute: boolean | undefined
            h.options.onExecute = () => { liveAtExecute = live }
            h.options.rejectExecute = true
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow('Failed to stop stdio MCP')
            expect(h.commands).not.toContain('native_generation_execute')
            expect(h.status()).toMatchObject({ phase: 'cancelled', dispatch: 'none' })
            expect(live).toBe(true)

            rejectStop = false
            h.options.rejectExecute = false
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(liveAtExecute, 'page child still running on Execute').toBe(false)
            expect(MCPs[entry]).toBeUndefined()
        } finally {
            rejectStop = false
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish()
            MCPs[entry]?.destroy()
            await opening.catch(() => {})
        }
    })

    it('answers a cold remote MCP prompt on Send without a trigger or plugin host', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        h.options.mcpPrompt = 'Synthetic MCP authorization code'
        h.options.lostExecuteReply = true
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: h.options.mcpPrompt }))
            alertStore.set({ type: 'none', msg: 'Synthetic code' })
            expect(h.commands.indexOf('native_mcp_page_next')).toBeLessThan(h.commands.indexOf('native_generation_execute'))
            const answer = { id: 1, answer: JSON.stringify('Synthetic code') }
            await vi.waitFor(() => expect(h.mcpAnswers).toEqual([answer, answer, answer, answer]))
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            h.closeMcp.resolve()
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish()
            await sending.catch(() => {})
        }
    })

    it.each(['onProof', 'afterProof'] as const)('queues a fast tool alert before adopting a reply that raced with the first proof read (%s)', async moment => {
        const h = await fixture({ messageCount: 2 })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const before = h.current.database.getDatabase().statics.messages
        const seen: number[] = []
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.type === 'error' && alert.msg === 'Synthetic fast tool alert') {
                seen.push(h.current.database.getDatabase().statics.messages)
            }
        })
        h.options.toolAlerts = ['Synthetic fast tool alert']
        h.options[moment] = async () => {
            h.options[moment] = undefined
            await h.finish()
        }
        try {
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
            expect(seen).toEqual([before])
            expect(h.current.database.getDatabase().statics.messages).toBe(73)
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            unsubscribe()
            alerts.set({ type: 'none', msg: '' })
        }
    })

    it('shows the native tool alerts once per round before the final reply', async () => {
        const h = await fixture({ messageCount: 2 })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: string[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type === 'error') seen.push(alert.msg) })
        h.options.toolAlerts = ['Synthetic first tool alert', 'Synthetic second tool alert']
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            expect(seen).toEqual([])
            h.publishToolAlerts(['Synthetic first tool alert'])
            await h.pending()
            expect(seen).toEqual(['Synthetic first tool alert'])
            expect(h.observedToolAlerts()).toBe(1)
            expect(await h.storedReply()).toBeUndefined()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            // Error dialogs queue: the second is shown once the first is closed.
            expect(seen).toEqual(['Synthetic first tool alert'])
            alerts.set({ type: 'none', msg: '' })
            await vi.waitFor(() => expect(seen).toEqual(['Synthetic first tool alert', 'Synthetic second tool alert']))
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            unsubscribe()
            alerts.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        { phase: 'stale', result: false, message: 'generationConversationChanged' },
        { phase: 'interrupted', result: 'Native generation interrupted', message: null },
    ] as const)('shows a native run that ended $phase without sending again', async ({ phase, result, message }) => {
        const h = await fixture()
        const { language } = await import('../../lang')
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const provider = h.stubProvider()
        const sending = h.sendChat({ nativeIntent: 'ordinary' }).catch((error: Error) => error.message)
        await h.pending()
        await h.finish(phase, false)
        // TS alerts a reply the conversation lost and returns false; an interrupted run has no TS counterpart.
        expect(await sending).toBe(result)
        expect(get(alerts)).toMatchObject(message ? { type: 'error', msg: language[message] } : { type: 'none' })
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    })

    it.each([true, false])('Stop cancels without fallback (before execute=%s)', async before => {
        const h = await fixture()
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const events = await observeChatOutput()
        const controller = new AbortController()
        if (before) h.options.onReserve = () => controller.abort()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        if (!before) { await h.pending(); controller.abort() }
        await expect(sending).resolves.toBe(false)
        expect(h.cancelReasons).toContain('user')
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(before ? 0 : 1)
        expect(await h.storedReply()).toBeUndefined()
        expect(events).toEqual([])
        expect(get(alerts).type).toBe('none')
    })

    it('closes a running native owner and clears its navigation allowance after settlement', async () => {
        const h = await fixture()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        const closing = h.runtime.closeNativeGenerations(2_000)
        await expect(sending).resolves.toBe(false)
        await expect(closing).resolves.toMatchObject({ fenced: [] })
        expect(h.cancelReasons).toEqual(['lifecycle'])
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    })

    it.each([false, true])('uses TypeScript for an unaudited send (continue=%s)', async continued => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        await expect(h.sendChat(continued ? { continue: true } : {})).resolves.toBe(true)
        expect(provider).toHaveBeenCalledTimes(1)
        expect(await h.lastStoredMessage()).toMatchObject({
            data: continued ? 'Synthetic interaction row 1Synthetic TS reply' : 'Synthetic TS reply',
            role: 'char',
        })
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))?.value.totalMessages).toBe(continued ? 2 : 3)
        expect(h.commands).toEqual([])
        const admissions = diagnostics.events.filter(event => event.kind === 'admission')
        expect(admissions[0]).toMatchObject({ fallback: 'native-send-mode' })
        expect(admissions.at(-1)).toMatchObject({ route: 'complete', fallback: 'standard-hypa-v3-disabled' })
    })

    it('preserves the token count of an audited Continue before a TypeScript fallback', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.unsupported = 'sendMode.continue'
        h.database.autoContinueMinTokens = 73
        const provider = h.stubProvider()

        await expect(h.sendChat({ nativeIntent: 'ordinary', continue: true, usedContinueTokens: 73 })).resolves.toBe(true)
        expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'continue', usedContinueTokens: 73 }])
        expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
        expect(provider).toHaveBeenCalledTimes(1)
        expect(await h.lastStoredMessage()).toMatchObject({ data: 'Synthetic interaction row 1Synthetic TS reply', role: 'char' })
    })

    it.each(['requested', 'absent', 'hidden'] as const)('resends a native output trigger once while its page owns the send (%s)', async mode => {
        const h = await fixture({ messageCount: 2 })
        h.database.notification = true
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        const resend = mode === 'requested'
        h.options.onReserve = () => {
            if (h.reserveRequests.length > (resend ? 2 : 1)) throw new Error('Unexpected resend')
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', historyLimit: true })
        try {
            await h.pending()
            if (mode === 'hidden') window.dispatchEvent(new Event('pagehide'))
            await h.finish(false, true, 'First.', undefined, undefined, mode === 'absent' ? undefined : true)
            if (resend) {
                await Promise.race([h.pending(), sending])
                expect(h.reserveRequests).toHaveLength(2)
                expect(h.reserveRequests[1]).toMatchObject({
                    intent: { kind: 'ordinary' }, characterId, conversationId, historyWindow: { multiplier: 1.5 },
                })
                await h.finish(false, true, 'Second.')
            }
            await expect(sending).resolves.toBe(mode !== 'hidden')
            expect(h.reserveRequests).toHaveLength(resend ? 2 : 1)
            const saved = (await h.current.raw.readConversation(characterId, conversationId))!.value.message
            expect(saved.slice(2).map(row => row.data)).toEqual(resend ? ['First.', 'Second.'] : ['First.'])
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body))
                .toEqual(mode === 'hidden' ? [] : [resend ? 'Second.' : 'First.'])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('cancels a resend reservation if its initiating page closes before dispatch', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.onReserve = () => {
            if (h.reserveRequests.length === 2) {
                window.dispatchEvent(new Event('pagehide'))
                h.options.triggerStop = true
            }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish(false, true, 'First.', undefined, undefined, true)
        await expect(sending).resolves.toBe(false)
        expect(h.cancelReasons).toEqual(['authority'])
        expect(await h.storedReply()).toBe('First.')
        expect(h.runtime.getNativeGenerationGuards()).toHaveLength(0)
    })

    it('completes one chat-screen Send through two native Continue rounds', async () => {
        const h = await fixture({ messageCount: 2, realChat: true })
        h.database.autoContinueMinTokens = 20
        h.database.autoContinueChat = true
        h.database.notification = true
        h.database.ttsAutoSpeech = true
        const spoken: string[] = []
        await stubSpeech(h, spoken)
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        const events = await observeChatOutput('current', event => { spoken.push(`listener ${event.chat.message[event.messageIndex].chatId}`) })
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { subscribeGenerationEnd } = await import('./generationEnd')
        const { doingChat } = await import('./generationState')
        const records: GenerationEndRecord[] = []
        const unlisten = subscribeGenerationEnd(record => records.push(record))
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        const provider = h.stubProvider()
        const notifications = () => boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body)
        const currentReply = () => events.at(-1)?.chat.message[events.at(-1)!.messageIndex]
        try {
            const input = target.querySelector<HTMLTextAreaElement>('textarea.input-text')!
            input.value = 'Synthetic input'
            input.dispatchEvent(new Event('input', { bubbles: true }))
            target.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
            await h.pending()
            await h.finish(false, true, 'The first.', { kind: 'continue', usedContinueTokens: 8, unfinished: false },
                [{ text: 'Spoken first.', streamed: false }], true)
            await h.pending()
            expect(currentReply()).toMatchObject({ data: 'The first.', chatId: 'native-answer' })
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message.at(-1))
                .toMatchObject({ data: 'The first.', chatId: 'native-answer' })
            expect(notifications()).toEqual([])
            await h.finish(false, true, 'The first. The second', { kind: 'continue', usedContinueTokens: 23, unfinished: true },
                [{ text: 'Spoken first. Spoken second', streamed: false }])
            await h.pending()
            expect(currentReply()).toMatchObject({ data: 'The first. The second', chatId: 'native-answer-2' })
            expect(notifications()).toEqual([])
            expect(records).toEqual([])
            await h.finish(false, true, 'The first. The second ends.', undefined, [{ text: 'Spoken first. Spoken second ends.', streamed: false }])
            await vi.waitFor(() => expect(records).toEqual([{ characterId, conversationId, reroll: false, status: 'completed',
                messageIds: ['native-answer', 'native-answer-2', 'native-answer-3'] }]))
            expect(h.reserveRequests.map(({ intent, characterId, conversationId, historyWindow }) =>
                ({ intent: JSON.parse(JSON.stringify(intent)), characterId, conversationId, historyWindow }))).toEqual([
                { intent: { kind: 'ordinary' }, characterId, conversationId, historyWindow: { multiplier: 1.5 } },
                { intent: { kind: 'continue', usedContinueTokens: 8, parentTicket: { epoch: '1', sequence: '1' } },
                    characterId, conversationId, historyWindow: { multiplier: 1.5 } },
                { intent: { kind: 'continue', usedContinueTokens: 23, parentTicket: { epoch: '1', sequence: '2' } },
                    characterId, conversationId, historyWindow: { multiplier: 1.5 } },
            ])
            expect(events.map(event => event.chat.message[event.messageIndex].chatId)).toEqual([
                'native-answer', 'native-answer-2', 'native-answer-3',
            ])
            expect(notifications()).toEqual(['The first. The second ends.'])
            // Each round speaks its own reported text once, before its chat output listeners and before the next round.
            expect(spoken).toEqual(['speak Spoken first.', 'listener native-answer', 'speak Spoken first. Spoken second', 'listener native-answer-2',
                'speak Spoken first. Spoken second ends.', 'listener native-answer-3'])
            expect(provider).not.toHaveBeenCalled()
            const saved = (await h.current.raw.readConversation(characterId, conversationId))!.value.message
            expect(saved.slice(-2)).toMatchObject([{ data: 'Synthetic input', role: 'user' },
                { data: 'The first. The second ends.', role: 'char', chatId: 'native-answer-3' }])
            expect(saved).toHaveLength(4)
        } finally {
            unlisten()
            if (h.status().phase === 'running') await h.finish(true, false)
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
        }
    })

    // As TS speaks each round while the send's chat is selected, a page hidden during a later round still hears that
    // round and only ends the chain.
    it('speaks a later automatic Continue round when the page is hidden during it', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueMinTokens = 20
        h.database.ttsAutoSpeech = true
        const log: string[] = []
        await stubSpeech(h, log)
        h.options.onReserve = () => {
            if (h.reserveRequests.length > 2) throw new Error('Unexpected automatic Continue')
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await h.finish(false, true, 'The first.', { kind: 'continue', usedContinueTokens: 8, unfinished: false },
                [{ text: 'Spoken first.', streamed: false }])
            await vi.waitFor(() => expect(h.reserveRequests).toHaveLength(2))
            await h.pending()
            window.dispatchEvent(new Event('pagehide'))
            await h.finish(false, true, 'The first. The second.', { kind: 'continue', usedContinueTokens: 15, unfinished: false },
                [{ text: 'Spoken second.', streamed: false }])
            await expect(sending).resolves.toBe(false)
            expect(log).toEqual(['speak Spoken first.', 'speak Spoken second.'])
            expect(h.reserveRequests).toHaveLength(2)
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    // The reported text differs from the stored row: an output trigger edits a buffered row after it is spoken, and
    // scripts edit a stream's row after its raw snapshot. As in TS, Auto Speech counts as it is when the reply would be
    // spoken, a buffered reply that a later failure keeps is spoken before the failure, and nothing is spoken once the user
    // left the chat during the send.
    it.each([
        { streaming: false, speech: true, stored: 'Stored by the trigger.', order: ['speak Scripted reply.', 'speak Second reply.', 'listener Stored by the trigger.'] },
        { streaming: true, speech: true, stored: 'Scripted reply.', order: ['listener Scripted reply.', 'speak Raw reply.'] },
        { streaming: false, speech: false, stored: 'Stored by the trigger.', order: ['listener Stored by the trigger.'] },
        { streaming: false, speech: 'mid-send', stored: 'Stored by the trigger.', order: ['speak Scripted reply.', 'speak Second reply.', 'listener Stored by the trigger.'] },
        { streaming: false, speech: true, stored: 'Stored by the trigger.', order: ['listener Stored by the trigger.'], change: 'navigation' },
        { streaming: false, speech: true, stored: 'Stored by the trigger.', order: ['speak Scripted reply.', 'speak Second reply.'], change: 'failure' },
        { streaming: true, speech: true, stored: 'Scripted reply.', order: [], change: 'failure' },
        { streaming: false, speech: true, stored: 'Stored by the trigger.', order: ['speak Scripted reply.', 'listener Stored by the trigger.'], change: 'disable' },
        { streaming: false, speech: true, stored: 'Stored by the trigger.', order: ['speak Scripted reply.'], change: 'stop' },
    ])('speaks the reported text of a native reply (streaming=$streaming, speech=$speech, change=$change)', async ({ streaming, speech, stored, order, change }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = streaming
        h.database.ttsAutoSpeech = speech === true
        if (streaming) h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const log: string[] = []
        const controller = new AbortController()
        await stubSpeech(h, log, () => {
            if (change === 'disable') h.database.ttsAutoSpeech = false
            if (change === 'stop') controller.abort()
        })
        await observeChatOutput('current', event => { log.push(`listener ${event.chat.message[event.messageIndex].data}`) })
        const { changeChatTo } = await import('../globalApi.svelte')
        let otherConversation: string | undefined
        if (change === 'navigation') {
            await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
            otherConversation = h.runtime.captureSelectedConversationTarget()!.conversationId
            await expect(changeChatTo(conversationId)).resolves.toBe(true)
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        await h.pending()
        if (speech === 'mid-send') h.database.ttsAutoSpeech = true
        if (otherConversation) {
            await expect(changeChatTo(otherConversation)).resolves.toBe(true)
            await expect(changeChatTo(conversationId)).resolves.toBe(true)
        }
        await h.finish(change === 'failure', true, streaming ? 'Scripted reply.' : 'Stored by the trigger.', undefined,
            streaming ? [{ text: 'Raw reply.', streamed: true }]
                : [{ text: 'Scripted reply.', streamed: false }, { text: 'Second reply.', streamed: false }])
        if (change === 'failure') await expect(sending).rejects.toThrow('Synthetic provider failure')
        else await expect(sending).resolves.toBe(true)
        expect(await h.storedReply()).toBe(stored)
        expect(log).toEqual(order)
    })

    // Both routes speak a stream after a chat output listener that edits another row through the plugin API and keeps
    // the reply row, and neither speaks once the stored reply row was replaced during the listeners.
    it.each([
        { route: 'TypeScript', edit: 'none' }, { route: 'native', edit: 'none' },
        { route: 'TypeScript', edit: 'other' }, { route: 'native', edit: 'other' }, { route: 'IGP', edit: 'other' },
        { route: 'TypeScript', edit: 'replaced' }, { route: 'native', edit: 'replaced' },
    ] as const)('speaks a streamed $route reply after a listener that edits the chat (edit=$edit)', async ({ route, edit }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = true
        h.database.ttsAutoSpeech = true
        const log: string[] = []
        await stubSpeech(h, log)
        const { createProductionPluginDatabaseAccess } = await import('../plugins/pluginDatabaseAccess')
        const { DBState } = await import('../stores.svelte')
        const runtime = h.runtime
        const access = createProductionPluginDatabaseAccess({
            owner: 'speech-listener',
            getLiveRuntime: () => runtime,
            getPersistentRevision: () => runtime.revision,
            commitPersistentUnitIntent: runtime.commitPersistentUnitIntent,
            flushPendingData: runtime.flushPendingDataLocally,
            assertPersistentMutationAllowed: runtime.assertPersistentMutationAllowed,
            getStorageAuthorityEpoch: runtime.getStorageAuthorityEpoch,
            getCompatibilityDatabase: () => DBState.db,
            getSelectedCharacterId: () => characterId,
            captureSelectedConversationTarget: runtime.captureSelectedConversationTarget,
            acquireCompleteConversation: runtime.acquireCompleteConversation,
            refreshSelectedConversationAfterReplacement: runtime.refreshSelectedConversationAfterReplacement,
            invalidateActiveConversationSession: runtime.invalidateActiveConversationSession,
            reportIdentityReplacementRejected: vi.fn(),
            getNavigationGeneration: runtime.getNavigationGeneration,
            readPluginStorageSnapshot: async () => ({}),
            snapshot: <T>(value: T) => JSON.parse(JSON.stringify(value)) as T,
        })
        const resume = deferred<void>()
        let setter: Promise<unknown> | undefined
        await observeChatOutput('current', async event => {
            log.push(`listener ${event.chat.message[event.messageIndex].data}`)
            if (edit === 'replaced') {
                // Another writer: a sandboxed plugin cannot replace the reply row on the TypeScript route.
                const lease = await h.runtime.acquireCompleteConversation('test-replaced-reply')
                try {
                    lease.session.replaceRange(lease.session.positionAt(event.messageIndex), 1, [{ chatId: 'replacement', data: 'Another reply.', role: 'char' }])
                    await h.runtime.flushPendingDataLocally('test-replaced-reply')
                } finally { lease.release() }
            } else if (edit === 'other') {
                const call = { pluginName: 'speech-listener', signal: new AbortController().signal }
                const index = get(h.current.stores.selectedCharID)
                const page = h.current.selected().chatPage
                const chat = (await access.getChatFromIndex(index, page, call))!
                chat.message[0].data = 'Edited by the listener.'
                setter = access.setChatToIndex(index, page, chat, call)
                await setter
                if (route === 'IGP') await resume.promise
            }
        })
        if (route === 'IGP') await observeChatOutput('current', () => { log.push('late listener') })
        try {
            let sent: boolean
            if (route === 'TypeScript') {
                h.options.unsupported = 'fallbackModels'
                h.stubProvider('Raw reply.')
                sent = await h.sendChat({ nativeIntent: 'ordinary' })
            } else {
                h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
                const deliver = route === 'IGP' ? holdIgp(h, false) : undefined
                const sending = h.sendChat({ nativeIntent: 'ordinary' })
                await h.pending()
                const speech = [{ text: 'Raw reply.', streamed: true }]
                if (deliver) {
                    await deliver('Raw reply.', speech)
                    await vi.waitFor(() => expect(setter).toBeDefined())
                    await setter
                } else await h.finish(false, true, 'Raw reply.', undefined, speech)
                sent = await sending
                resume.resolve()
            }
            await runtime.flushPendingDataLocally('speech-listener')
            const stored = (await h.current.raw.readConversation(characterId, conversationId))!.value.message
            expect(log).toEqual(edit === 'replaced' || route === 'IGP' ? ['listener Raw reply.'] : ['listener Raw reply.', 'speak Raw reply.'])
            expect(stored.at(-1)).toMatchObject(edit === 'replaced' ? { chatId: 'replacement' } : { role: 'char', data: 'Raw reply.' })
            if (edit !== 'replaced') expect(sent).toBe(route !== 'IGP')
            expect(stored[0].data).toBe(edit === 'other' ? 'Edited by the listener.' : 'Synthetic interaction row 0')
        } finally {
            resume.resolve()
            access.closeReadBaselines()
        }
    })

    it.each(['navigation', 'pagehide', 'Stop', 'settings', 'settings-resend'] as const)('keeps a committed reply when %s ends automatic Continue', async reason => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        h.database.autoContinueMinTokens = 20
        h.database.notification = true
        const provider = h.stubProvider()
        const controller = new AbortController()
        const resend = reason === 'settings-resend'
        h.options.onReserve = () => {
            if (h.reserveRequests.length > (resend ? 2 : 1)) throw new Error('Unexpected automatic Continue')
        }
        const { changeChatTo } = await import('../globalApi.svelte')
        let otherConversation: string | undefined
        if (reason === 'navigation') {
            await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
            otherConversation = h.runtime.captureSelectedConversationTarget()!.conversationId
            await expect(changeChatTo(conversationId)).resolves.toBe(true)
        }
        if (reason === 'Stop' || reason === 'settings' || resend) {
            await observeChatOutput('current', () => {
                if (reason === 'Stop') controller.abort()
                else h.current.database.getDatabase().autoContinueChat = false
            })
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            if (otherConversation) {
                await expect(changeChatTo(otherConversation)).resolves.toBe(true)
                await expect(changeChatTo(conversationId)).resolves.toBe(true)
            }
            if (reason === 'pagehide') window.dispatchEvent(new Event('pagehide'))
            if (resend) h.options.triggerStop = true
            await h.finish(false, true, 'Synthetic unfinished reply', { kind: 'continue', usedContinueTokens: 23, unfinished: true },
                undefined, resend || undefined)
            await expect(sending).resolves.toBe(reason === 'settings')
            expect(await h.storedReply()).toBe('Synthetic unfinished reply')
            expect(h.reserveRequests).toHaveLength(resend ? 2 : 1)
            if (resend) {
                expect(h.reserveRequests[1].intent).toEqual({ kind: 'ordinary' })
                expect(h.status()).toMatchObject({ stopped: true, dispatch: 'none' })
            }
            expect(h.cancelReasons).toEqual([])
            expect(provider).not.toHaveBeenCalled()
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body))
                .toEqual(reason === 'settings' ? ['Synthetic unfinished reply'] : [])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each(['refused', 'stale', 'failed', 'stopped'] as const)('keeps native ownership boundaries when the next round is %s', async outcome => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        h.database.notification = true
        const controller = new AbortController()
        const provider = h.stubProvider(' ends in TypeScript.')
        h.options.onReserve = () => {
            if (h.reserveRequests.length === 1) return
            if (outcome === 'refused') h.options.unsupported = 'sendMode.continue'
            if (outcome === 'stale') throw { code: 'validation', message: 'native-generation:auto-continue-parent' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            const base = 'Synthetic unfinished reply'
            await h.finish(false, true, base, { kind: 'continue', usedContinueTokens: 8, unfinished: true })
            const expected = outcome === 'refused' ? base + ' ends in TypeScript.' : base
            if (outcome === 'failed') {
                await h.pending()
                await h.finish(true, false)
                await expect(sending).rejects.toThrow('Synthetic provider failure')
            } else {
                if (outcome === 'stopped') {
                    await h.pending()
                    controller.abort()
                }
                await expect(sending).resolves.toBe(outcome === 'refused')
            }
            expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' },
                { kind: 'continue', usedContinueTokens: 8, parentTicket: { epoch: '1', sequence: '1' } }])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(
                outcome === 'refused' || outcome === 'stale' ? 1 : 2,
            )
            expect(h.cancelReasons).toEqual(outcome === 'stopped' ? ['user'] : [])
            expect(provider).toHaveBeenCalledTimes(outcome === 'refused' ? 1 : 0)
            expect(await h.lastStoredMessage()).toMatchObject({ data: expected })
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body))
                .toEqual(outcome === 'refused' ? [expected] : [])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        { changed: 'id', native: true, resend: true },
        { changed: 'text', native: true, resend: true },
        { changed: 'id', native: true, resend: false },
        { changed: 'id', native: false, resend: false },
        { changed: 'text', native: false, resend: false },
        { changed: null, native: false, resend: false },
    ] as const)('follows the committed tail after callbacks (changed=$changed, native=$native, resend=$resend)', async ({ changed, native, resend }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        const { updateNativeOllamaGeneration } = await import('../storage/deviceSettings')
        const provider = h.stubProvider(' ends in TypeScript.')
        const before = h.runtime.getNavigationGeneration()
        let changedAt: number | undefined
        const base = 'Synthetic unfinished reply'
        const replacement = { chatId: changed === 'id' ? 'replacement-tail' : 'native-answer', data: 'Another reply.', role: 'char' } satisfies Message
        await observeChatOutput('current', async event => {
            if (event.chat.message[event.messageIndex].chatId !== 'native-answer') return
            if (!native) updateNativeOllamaGeneration(false)
            if (!changed) return
            const lease = await h.runtime.acquireCompleteConversation('test-follow-up-tail')
            try {
                lease.session.replaceRange(lease.session.positionAt(event.messageIndex), 1, [replacement])
                await h.runtime.flushPendingDataLocally('test-follow-up-tail')
                changedAt = h.runtime.getNavigationGeneration()
            } finally { lease.release() }
        })
        h.options.onReserve = () => {
            if (h.reserveRequests.length > 1) throw new Error('Unexpected automatic Continue from a different tail')
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await h.finish(false, true, base, resend ? undefined : { kind: 'continue', usedContinueTokens: 8, unfinished: true }, undefined, resend)
            await expect(sending).resolves.toBe(!changed)
            if (changed) expect(changedAt).toBe(before)
            expect(h.reserveRequests).toHaveLength(1)
            expect(provider).toHaveBeenCalledTimes(changed ? 0 : 1)
            expect(await h.lastStoredMessage()).toMatchObject(changed ? replacement : { data: base + ' ends in TypeScript.' })
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each(['reservation', 'preparation'] as const)('reports an empty Continue before dispatch ($stage)', async stage => {
        const h = await fixture({ messageCount: 0 })
        if (stage === 'reservation') {
            h.options.onReserve = () => { throw { code: 'validation', message: 'native-generation:invalid:continue-empty-conversation' } }
        } else {
            h.options.preparationFailure = true
            h.options.failure = { category: 'invalid', stage: 'preparation', field: 'continue-empty-conversation', httpStatus: null, sdkMessage: null }
        }
        const provider = h.stubProvider()

        await expect(h.sendChat({ nativeIntent: 'ordinary', continue: true })).rejects.toThrow('Cannot continue an empty conversation')
        expect(h.commands.slice(0, 2)).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
        expect(h.commands.includes('native_generation_execute')).toBe(stage === 'preparation')
        expect(h.status().dispatch).toBe('none')
        expect(provider).not.toHaveBeenCalled()
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))?.value.totalMessages).toBe(0)
    })

    it.each([
        { mode: 'continue', composer: '' },
        { mode: 'continue', composer: 'Synthetic Continue input' },
        { mode: 'reroll', composer: '' },
    ] as const)('falls back once after a refused $mode from the chat screen (composer=$composer)', async ({ mode, composer }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.useSayNothing = false
        h.options.unsupported = 'sendMode.' + mode
        if (mode === 'continue') {
            const device = await import('../storage/deviceSettings')
            device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        }
        let rerollPhaseAtReservation: string | undefined
        let countsAtReservation: string[] = []
        h.options.onReserve = async () => {
            countsAtReservation = countedTokenTexts()
            const stored = await h.current.raw.readConversationMetadata(characterId, conversationId)
            rerollPhaseAtReservation = stored?.value.conversation.rerollRecovery?.phase
        }
        const provider = h.stubProvider()
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { doingChat } = await import('./generationState')
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        const input = target.querySelector<HTMLTextAreaElement>('textarea.input-text')!
        if (composer) {
            input.value = composer
            input.dispatchEvent(new Event('input', { bubbles: true }))
        }
        if (mode === 'continue') await clickContinue(target)
        else {
            input.dispatchEvent(new KeyboardEvent('keydown', { key: 'm', ctrlKey: true, bubbles: true }))
        }

        await vi.waitFor(() => expect(provider).toHaveBeenCalledTimes(1))
        await vi.waitFor(() => expect(get(doingChat)).toBe(false))
        expect(h.reserveRequests.map(request => JSON.parse(JSON.stringify(request.intent)))).toEqual([
            { kind: mode === 'continue' ? 'continue' : 'ordinary' },
        ])
        expect(rerollPhaseAtReservation).toBe(mode === 'reroll' ? 'generating' : undefined)
        expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
        const output = await h.lastStoredMessage()
        if (mode === 'continue') {
            expect(countsAtReservation).not.toContain('Synthetic interaction row 1')
            expect(countedTokenTexts()).toContain('Synthetic interaction row 1')
            expect(output).toMatchObject({ data: `${composer || 'Synthetic interaction row 1'}Synthetic TS reply`, role: 'char' })
        } else {
            expect(output).toMatchObject({ data: 'Synthetic TS reply', responseVariants: {
                candidates: [expect.objectContaining({ messages: [expect.objectContaining({ data: 'Synthetic interaction row 1' })] }),
                    expect.objectContaining({ messages: [expect.objectContaining({ data: 'Synthetic TS reply' })] })],
            } })
        }
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))?.value.totalMessages).toBe(composer ? 3 : 2)
    })

    it.each([
        { outcome: 'completed', fast: false, saysNothing: false, historyLimit: true, composer: '' },
        { outcome: 'completed', fast: true, saysNothing: true, historyLimit: false, composer: '' },
        { outcome: 'completed', fast: true, saysNothing: true, historyLimit: true, composer: '' },
        { outcome: 'completed', fast: true, saysNothing: false, historyLimit: true, composer: 'Synthetic Continue input' },
        { outcome: 'aborted', fast: false, saysNothing: false, historyLimit: false, composer: '' },
        { outcome: 'failed', fast: false, saysNothing: false, historyLimit: false, composer: '' },
    ] as const)('handles manual buffered native Continue ($outcome, fast=$fast, windowed=$historyLimit, composer=$composer)', async ({ outcome, fast, saysNothing, historyLimit, composer }) => {
        const h = await fixture({ messageCount: historyLimit ? 6 : 2, realChat: true })
        h.database.useSayNothing = saysNothing
        h.database.notification = true
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: historyLimit, generationHistoryLimitMultiplier: 1.5 })
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { captureNativeGenerationMessageEdit, doingChat, isNativeGenerationNavigationAllowed } = await import('./generationState')
        const { subscribeGenerationEnd } = await import('./generationEnd')
        const provider = h.stubProvider()
        const alerts = h.current.stores.alertStore
        const records: GenerationEndRecord[] = []
        const stop = subscribeGenerationEnd(record => { records.push(record) })
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        const readRows = async () => (await h.current.raw.readConversation(characterId, conversationId))!.value.message
        try {
            const original = await readRows()
            const originalTail = original.at(-1)!
            const submitted = composer || (saysNothing ? '*says nothing*' : '')
            const finalText = `${submitted || originalTail.data} continued by native`
            let countsAtReservation: string[] = []
            h.options.onReserve = () => { countsAtReservation = countedTokenTexts() }
            let dispatched: Message[] | undefined
            h.options.onIssued = async () => {
                dispatched = await readRows()
                if (fast) await h.finish(false, true, finalText)
            }
            if (composer) {
                const input = target.querySelector<HTMLTextAreaElement>('textarea.input-text')!
                input.value = composer
                input.dispatchEvent(new Event('input', { bubbles: true }))
            }
            await clickContinue(target)
            if (!fast) {
                await h.pending()
                expect(isNativeGenerationNavigationAllowed()).toBe(false)
                expect(captureNativeGenerationMessageEdit({ characterId, conversationId })).toBeNull()
                const poll = boundary.invoke.mock.calls.findLast(([command]) => command === 'native_generation_status')
                expect(poll?.[1]?.after?.continuedMessageId).toBe(originalTail.chatId)
                if (outcome === 'aborted') {
                    const button = target.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')
                    expect(button).toBeTruthy()
                    button!.click()
                } else await h.finish(outcome === 'failed', outcome === 'completed', finalText)
            }
            await vi.waitFor(() => expect(records).toHaveLength(1), { timeout: 10_000 })
            expect(get(doingChat)).toBe(false)
            expect(h.reserveRequests.map(request => JSON.parse(JSON.stringify(request.intent)))).toEqual([{ kind: 'continue' }])
            expect(h.reserveRequests[0].historyWindow).toEqual(historyLimit ? { multiplier: 1.5 } : undefined)
            if (historyLimit) expect(countsAtReservation).not.toContain(originalTail.data)
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
            expect(provider).not.toHaveBeenCalled()
            expect(h.cancelReasons).toEqual(outcome === 'aborted' ? ['user'] : [])
            expect(dispatched).toHaveLength(original.length + (submitted ? 1 : 0))
            const base = dispatched!.at(-1)!
            expect(base).toMatchObject(submitted ? { role: 'user', data: submitted } : originalTail)
            expect(records).toEqual([{ characterId, conversationId, reroll: false, status: outcome,
                messageIds: [h.status().messageId, base.chatId] }])
            const rows = await readRows()
            const notifications = boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify')
            if (outcome === 'completed') {
                expect(rows).toEqual([...dispatched!.slice(0, -1), { ...base, role: 'char', data: finalText, chatId: h.status().messageId }])
                expect(notifications.map(([, args]) => args.body)).toEqual([finalText])
                await vi.waitFor(() => {
                    const rendered = target.querySelectorAll(`.risu-chat[data-chat-id="${h.status().messageId}"]`)
                    expect(rendered).toHaveLength(1)
                    expect(rendered[0].textContent).toContain(saysNothing ? 'says nothing continued by native' : finalText)
                    expect(target.querySelector(`.risu-chat[data-chat-id="${base.chatId}"]`)).toBeNull()
                })
            } else {
                expect(rows).toEqual(original)
                expect(notifications).toEqual([])
                if (outcome === 'failed') expect(get(alerts)).toMatchObject({ type: 'error', msg: 'Synthetic provider failure' })
            }
        } finally {
            stop()
            if (h.status().phase === 'running') await h.finish(true, false)
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            if (alerts.dialogVisible()) alerts.set({ type: 'none', msg: '' })
        }
    })

    it.each([
        { model: null, historyLimit: false, outcome: 'completed', streaming: false },
        { model: null, historyLimit: true, outcome: 'completed', streaming: false },
        { model: null, historyLimit: false, outcome: 'aborted', streaming: false },
        { model: null, historyLimit: true, outcome: 'failed', streaming: false },
        { model: null, historyLimit: false, outcome: 'invalid IGP', streaming: false },
        { model: 'gpt-5-mini', historyLimit: true, outcome: 'completed', streaming: false },
        { model: 'gemini-2.5-flash', historyLimit: false, outcome: 'aborted', streaming: false },
        { model: null, historyLimit: false, outcome: 'completed', streaming: true },
    ] as const)('handles a native Reroll from the pager ($model, $outcome, windowed=$historyLimit, streamed=$streaming)', async ({ model, historyLimit, outcome, streaming }) => {
        const h = await fixture({ messageCount: 2, realChat: true })
        const reads: { have: string | undefined; resolve: (update: NativeGenerationStreamUpdate) => void }[] = []
        if (streaming) {
            h.database.useStreaming = true
            h.database.streamingDisplayOptimizationMode = 'off'
            vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
            h.options.onStream = have => new Promise(resolve => { reads.push({ have, resolve }) })
        }
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        let presetId = selectedPreset.id
        if (model) {
            presetId = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
                preset.aiModel = model
            })
            h.current.selected().chats[0].promptPresetId = presetId
        }
        h.database.notification = true
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: historyLimit, generationHistoryLimitMultiplier: 1.5 })
        const provider = h.stubProvider()
        const generated = 'Synthetic committed reroll reply'
        const deliverIgp = outcome === 'invalid IGP' ? holdIgp(h) : undefined
        const { doingChat, isNativeGenerationNavigationAllowed } = await import('./generationState')
        const { subscribeGenerationEnd } = await import('./generationEnd')
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { language } = await import('../../lang')
        const alerts = h.current.stores.alertStore
        const records: GenerationEndRecord[] = []
        const stop = subscribeGenerationEnd(record => { records.push(record) })
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        try {
            const previous = (await h.current.raw.readConversation(characterId, conversationId))!.value
            const originalReply = previous.message.at(-1)!
            const carrier = () => target.querySelector<HTMLElement>('.risu-chat[data-chat-id="interaction-1"]')
            const reroll = await vi.waitFor(() => {
                const button = carrier()?.querySelector<HTMLButtonElement>('.button-icon-reroll')
                expect(button).toMatchObject({ disabled: false })
                return button!
            })
            reroll.click()
            await h.pending()
            const generating = (await h.current.raw.readConversation(characterId, conversationId))!.value
            expect(generating.message).toEqual(previous.message.slice(0, -1))
            expect(generating.rerollRecovery).toMatchObject({ phase: 'generating', startIndex: 1,
                original: [expect.objectContaining({ chatId: originalReply.chatId, data: originalReply.data })] })
            expect(h.reserveRequests).toHaveLength(1)
            expect(h.reserveRequests[0].intent).toEqual({ kind: 'ordinary' })
            expect(h.reserveRequests[0].historyWindow).toEqual(historyLimit ? { multiplier: 1.5 } : undefined)
            expect(h.reserveRequests[0].effectivePresetId).toBe(presetId)
            expect(isNativeGenerationNavigationAllowed()).toBe(false)
            if (streaming) {
                // The live reply takes the place of the reply being rerolled.
                const streamed = 'Synthetic streamed reroll preview'
                const read = (index: number) => vi.waitFor(() => {
                    expect(reads).toHaveLength(index + 1)
                    return reads[index]
                })
                const first = await read(0)
                expect(first.have).toBeUndefined()
                first.resolve({ sequence: '1', keep: 0, append: streamed, closed: false })
                await vi.waitFor(() => {
                    expect(target.querySelector('[data-native-live-reply="native-answer"]')?.textContent).toContain(streamed)
                    expect(carrier()).toBeNull()
                })
                const closing = await read(1)
                expect(closing.have).toBe('1')
                closing.resolve({ sequence: '0', keep: 0, append: '', closed: true })
            }

            if (outcome === 'aborted') {
                const stopButton = target.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')
                expect(stopButton).toBeTruthy()
                stopButton!.click()
            } else {
                if (deliverIgp) {
                    await deliverIgp(generated)
                    h.options.failure = invalidIgp
                    await h.finish(true, false)
                } else await h.finish(outcome === 'failed', true, generated)
            }
            await vi.waitFor(() => expect(records).toHaveLength(1))
            expect(records[0]).toMatchObject({ status: deliverIgp ? 'completed' : outcome, reroll: true })
            expect(get(doingChat)).toBe(false)
            expect(provider).not.toHaveBeenCalled()
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
            expect(h.cancelReasons).toEqual(outcome === 'aborted' ? ['user'] : [])
            const notifications = boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify')
            const saved = (await h.current.raw.readConversation(characterId, conversationId))!.value
            expect(saved.rerollRecovery).toBeUndefined()
            expect(saved.message).toHaveLength(2)
            expect(saved.message[0]).toEqual(previous.message[0])
            if (outcome === 'completed' || deliverIgp) {
                if (deliverIgp) {
                    expect(h.status().phase).toBe('failed')
                    expect(get(alerts)).toMatchObject({ type: 'error', msg: invalidIgp.sdkMessage })
                    alerts.set({ type: 'none', msg: '' })
                }
                expect(notifications.map(([, args]) => args.body)).toEqual([generated])
                const selected = saved.message[1]
                const variants = selected.responseVariants!
                expect(selected).toMatchObject({ chatId: originalReply.chatId, data: generated })
                expect(variants.candidates.map(candidate => candidate.messages[0].data)).toEqual([originalReply.data, generated])
                expect(variants.candidates[1].messages[0].chatId).toBe(h.status().messageId)
                expect(variants.selectedId).toBe(variants.candidates[1].id)
                await vi.waitFor(() => expect(carrier()?.querySelector(`[aria-label="${language.responseCandidates}"]`)?.textContent).toBe('2/2'))
                const storedCandidate = async () => (await h.current.raw.readConversation(characterId, conversationId))!.value.message[1]
                carrier()!.querySelector<HTMLButtonElement>('.button-icon-unreroll')!.click()
                await vi.waitFor(async () => expect(await storedCandidate()).toMatchObject({
                    data: originalReply.data, responseVariants: { groupId: variants.groupId, selectedId: variants.candidates[0].id },
                }))
                await vi.waitFor(() => expect(carrier()?.querySelector(`[aria-label="${language.responseCandidates}"]`)?.textContent).toBe('1/2'))
                carrier()!.querySelector<HTMLButtonElement>(`button[title="${language.nextResponseCandidate}"]`)!.click()
                await vi.waitFor(async () => expect(await storedCandidate()).toMatchObject({
                    data: generated, responseVariants: { groupId: variants.groupId, selectedId: variants.candidates[1].id },
                }))
                expect(h.reserveRequests).toHaveLength(1)
                expect(provider).not.toHaveBeenCalled()
            } else {
                expect(notifications).toEqual([])
                expect(saved.message[1]).toMatchObject({ chatId: originalReply.chatId, data: originalReply.data })
                if (outcome === 'failed') expect(get(alerts)).toMatchObject({ type: 'error', msg: 'Synthetic provider failure' })
            }
        } finally {
            stop()
            if (h.status().phase === 'running') await h.finish(true, false)
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            if (alerts.dialogVisible()) alerts.set({ type: 'none', msg: '' })
        }
    })

    it('serves media reads while the preview is pending and closes its own port', async () => {
        const h = await fixture({ messageCount: 2 })
        const profile = await import('../runtimePerformanceProfile')
        const previous = profile.getRuntimePerformanceProfile()
        const answered = deferred<void>()
        const observation = deferred<NativeHostExchange>()
        const answers: unknown[] = []
        h.options.onPreview = () => answered.promise
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return { state: 'call', id: '5', call: { kind: 'assetImage', path: 'synthetic.png' } }
            answers.push(JSON.parse(answer.text))
            answered.resolve()
            return { state: 'closed' }
        }
        const { readFile } = await import('@tauri-apps/plugin-fs')
        vi.mocked(readFile).mockResolvedValueOnce(Uint8Array.of(1, 2, 3))
        profile.setRuntimePerformanceProfile('low-spec')
        try {
            await expect(h.sendChat({ continue: true, preview: true })).resolves.toBe(true)
            const { operation, host } = h.previewRequests[0]
            expect(host).toMatchObject({ pageCalls: true, lowSpec: true })
            expect(answers).toEqual([{ ok: true, value: 'data:image/png;base64,AQID' }])
            expect(h.previewPorts.at(-1)).toMatchObject({ operation, close: true })
        } finally {
            profile.setRuntimePerformanceProfile(previous)
            answered.resolve()
            observation.resolve({ state: 'closed' })
        }
    })

    it('reports the inlay preparation error and does not replay the send', async () => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        h.options.preparationFailure = true
        h.options.failure = { category: 'inlay', stage: 'preparation', field: null, httpStatus: null, sdkMessage: 'Caption failed' }
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow('Caption failed')
        expect(provider).not.toHaveBeenCalled()
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    })

    function expectPreviewCommands(h: Awaited<ReturnType<typeof fixture>>) {
        const operation = h.previewRequests[0].operation
        expect(operation).toEqual(expect.any(String))
        expect(h.previewPorts).toEqual([
            expect.objectContaining({ operation, serve: true }),
            expect.objectContaining({ operation, serve: false, close: true }),
        ])
        expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_preview',
            'native_generation_preview_host_exchange', 'native_generation_preview_host_exchange'])
    }

    // The hotkey and the DevTool preview without the composer's mark.
    it.each([
        { name: 'formatted prompt', args: { continue: true, preview: true }, kind: 'prompt' },
        { name: 'Ollama request', args: { continue: true, previewPrompt: true }, kind: 'body' },
    ])('previews the $name from the native reply without generating a reply', async ({ args, kind }) => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        const send = await import('./index.svelte')
        const previous = await h.lastStoredMessage()
        await expect(h.sendChat(args)).resolves.toBe(true)
        if (kind === 'prompt') expect(send.previewFormated).toEqual([{ role: 'user', content: 'Synthetic native prompt' }])
        else expect(JSON.parse(send.previewBody)).toEqual({ url: 'synthetic-native-url', body: { messages: [] } })
        expect(h.previewRequests).toEqual([expect.objectContaining({ characterId, conversationId, kind, intent: { kind: 'continue' } })])
        expect(h.previewRequests[0].host.cbs).toMatchObject({ screenWidth: window.innerWidth, screenHeight: window.innerHeight })
        if (kind === 'body') expect(h.previewRequests[0].host.monthNames).toEqual(expectedMonthNames())
        expect(await h.lastStoredMessage()).toEqual(previous)
        expect(provider).not.toHaveBeenCalled()
        expectPreviewCommands(h)
    })

    it.each([
        { name: 'formatted prompt', args: { continue: true, preview: true } },
        { name: 'Ollama request', args: { continue: true, previewPrompt: true } },
    ])('previews the $name through TypeScript after a native refusal without generating a reply', async ({ args }) => {
        const h = await fixture({ messageCount: 2 })
        h.options.unsupported = 'memory-cache'
        const provider = h.stubProvider()
        const send = await import('./index.svelte')
        const previous = await h.lastStoredMessage()
        await expect(h.sendChat(args)).resolves.toBe(true)
        const messages = 'preview' in args ? send.previewFormated : JSON.parse(send.previewBody).body.messages
        expect(messages).toContainEqual(expect.objectContaining({ role: 'assistant', content: 'Synthetic interaction row 1' }))
        expect(await h.lastStoredMessage()).toEqual(previous)
        expect(provider).not.toHaveBeenCalled()
        expectPreviewCommands(h)
    })

    it.each([
        { name: 'Ollama', model: 'ollama-hosted' },
        { name: 'direct Claude', model: 'claude-sonnet-4-6' },
    ])('stores escaped output on the TypeScript route for $name after native refusal', async ({ model }) => {
        const h = await fixture({ escapeOutput: true, messageCount: 2 })
        h.database.aiModel = model
        h.options.unsupported = 'escapeOutput'
        const reply = 'Synthetic {reply} (escaped).'
        const claudeProvider = model === 'claude-sonnet-4-6' ? stubClaudeProvider(reply) : null
        const provider = claudeProvider ?? h.stubProvider(reply)
        const events = await observeChatOutput('current')

        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
        expect(h.reserveRequests[0].host.plugins.chatOutput).toBe(1)
        expect(provider).toHaveBeenCalledTimes(1)
        if (claudeProvider) {
            const [destination, request] = claudeProvider.mock.calls[0]
            expect(String(destination)).toBe('https://api.anthropic.com/v1/messages')
            expect(request?.method).toBe('POST')
            expect(JSON.parse(request?.dataText ?? '')).toMatchObject({ model, stream: false })
        }
        const stored = await h.lastStoredMessage()
        expect(stored.data).toBe('Synthetic \uE9B8reply\uE9B9 \uE9BAescaped\uE9BB.')
        expect(events).toHaveLength(1)
        expect(events[0].chat.message[events[0].messageIndex]).toMatchObject({ chatId: stored.chatId, role: stored.role, data: stored.data })
    })

    it.each(['success', 'stop', 'invalid', 'igp-resend'] as const)('presents the committed reply before IGP exactly once (%s)', async outcome => {
        const h = await fixture({ messageCount: 2 })
        const resend = outcome === 'igp-resend'
        h.database.notification = true
        h.database.ttsAutoSpeech = true
        const primary = 'Stored by the trigger.'
        const speech = [{ text: 'Scripted reply.', streamed: false }]
        const appended = primary + '[night]'
        const spoken: string[] = []
        await stubSpeech(h, spoken)
        const alerts = h.current.stores.alertStore
        let alertAtOutput: string | undefined
        const full = await observeChatOutput(undefined, () => { alertAtOutput = get(alerts).msg })
        const current = await observeChatOutput('current')
        const deliver = holdIgp(h)
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            // The IGP host can receive a committed reply before the pending status poll returns.
            if (outcome === 'success') h.options.toolAlerts = ['Synthetic tool alert before IGP']
            await deliver(primary, speech)
            if (outcome === 'success') expect(alertAtOutput).toBe('Synthetic tool alert before IGP')
            expect(await h.visibleReply()).toBe(primary)
            expect(spoken).toEqual(['speak Scripted reply.'])
            for (const events of [current, full]) {
                expect(events).toHaveLength(1)
                expect(events[0].chat.message[events[0].messageIndex].data).toBe(primary)
            }
            expect(full[0].char.chats[full[0].chatIndex].message[full[0].messageIndex].data).toBe(primary)
            if (outcome === 'stop') {
                controller.abort()
                await expect(sending).resolves.toBe(false)
            } else if (outcome === 'invalid') {
                h.options.failure = invalidIgp
                const rejected = expect(sending).rejects.toThrow(invalidIgp.sdkMessage)
                await h.finish(true, false, '', undefined, speech)
                await rejected
            } else {
                if (resend) {
                    h.options.pageCalls = false
                    h.options.triggerStop = true
                }
                await h.finish(false, true, appended, undefined, speech, resend || undefined)
                await expect(sending).resolves.toBe(!resend)
                if (resend) {
                    expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }, { kind: 'ordinary' }])
                    expect(h.status()).toMatchObject({ stopped: true, dispatch: 'none' })
                }
            }
            const stored = outcome === 'success' || resend ? appended : primary
            expect(await h.storedReply()).toBe(stored)
            expect(await h.visibleReply()).toBe(stored)
            expect(spoken).toEqual(['speak Scripted reply.'])
            expect(current).toHaveLength(1)
            expect(full).toHaveLength(1)
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body))
                .toEqual(outcome === 'success' ? ['Scripted reply.'] : [])
        } finally {
            if (outcome === 'success') alerts.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') controller.abort()
            await sending.catch(() => {})
        }
    })

    it('stores the auxiliary IGP reply after native refusal', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.unsupported = 'historyReadLimit'
        h.database.igpPrompt = '<|im_start|>user<|im_sep|>Synthetic auxiliary prompt<|im_end|>'
        h.database.subModel = 'ollama-hosted'
        const primary = 'Synthetic primary reply'
        const auxiliary = '|Synthetic auxiliary reply'
        const provider = h.stubProvider(auxiliary).mockResolvedValueOnce(Response.json({
            done: true, message: { role: 'assistant', content: primary },
        }))

        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
        expect(provider).toHaveBeenCalledTimes(2)
        expect(JSON.parse(provider.mock.calls[1][1]?.body as string).messages).toEqual([
            { role: 'user', content: 'Synthetic auxiliary prompt' },
        ])
        expect(await h.lastStoredMessage()).toMatchObject({ role: 'char', data: primary + auxiliary })
    })

    it('sends on the TypeScript route when native history exceeds the reservation limit', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.unsupported = 'historyReadLimit'
        const provider = h.stubProvider()
        const end = await import('./generationEnd')
        const { generatingConversations } = await import('../storage/generatingConversationRegistry')
        const records: GenerationEndRecord[] = []
        const stop = end.subscribeGenerationEnd(record => { records.push(record) })
        try {
            const run = end.beginGenerationEndRun({ characterId, conversationId })
            await expect(run.capture(() => h.sendChat({ nativeIntent: 'ordinary' }))).resolves.toBe(true)
            run.finish('completed')
            expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
            expect(provider).toHaveBeenCalledTimes(1)
            const output = await h.lastStoredMessage()
            expect(output.data).toBe('Synthetic TS reply')
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
            expect(generatingConversations.snapshot()).toEqual([])
            expect(records).toEqual([{ characterId, conversationId, reroll: false, status: 'completed', messageIds: [output.chatId] }])
            // A refused send that the TS route then drops never entered generation.
            const { SelectedConversationPromotionStaleError } = await import('../storage/activeWorkingSet.svelte')
            h.current.completeLeases.mockRejectedValueOnce(new SelectedConversationPromotionStaleError())
            const dropped = end.beginGenerationEndRun({ characterId, conversationId })
            await expect(dropped.capture(() => h.sendChat({ nativeIntent: 'ordinary' }))).resolves.toBe(false)
            dropped.finish('failed')
            expect(records.map(record => record.status)).toEqual(['completed'])
            expect(provider).toHaveBeenCalledTimes(1)
        } finally { stop() }
    })

    it.each([false, true])('sends with the saved root settings when no preset is selected (native toggle=%s)', async enabled => {
        const h = await fixture({ messageCount: 2 })
        const { updateNativeOllamaGeneration } = await import('../storage/deviceSettings')
        updateNativeOllamaGeneration(enabled)
        h.database.botPresetsId = -1
        h.database.ollamaModel = 'synthetic-root-model'
        const provider = h.stubProvider()
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(provider).toHaveBeenCalledTimes(1)
        expect(JSON.parse(provider.mock.calls[0][1]?.body as string)).toMatchObject({ model: 'synthetic-root-model' })
        expect(await h.lastStoredMessage()).toMatchObject({ data: 'Synthetic TS reply' })
        expect(h.database.botPresetsId).toBe(-1)
        expect(h.commands).toEqual([])
        expect(diagnostics.events.some(event => event.kind === 'admission' && event.fallback === 'native-preset-unavailable')).toBe(enabled)
    })

    it('cancels a reserved ticket after an edit and preserves the edit without executing', async () => {
        const h = await fixture()
        h.options.onReserve = () => {
            h.current.database.getDatabase().username = 'Edited during reserve'
            h.runtime.markPersistentDataDirty(1)
        }
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow()
        expect(h.cancelReasons).toEqual(['authority'])
        expect(h.commands).not.toContain('native_generation_execute')
        await h.runtime.flushPendingDataLocally('after-reservation-edit')
        expect((await h.current.raw.readRoot()).value.username).toBe('Edited during reserve')
    })

    it.each([false, true])('keeps the original reply owner through real conversation and character navigation (history window=%s)', async windowed => {
        const otherCharacter = 'synthetic-navigation-owner'
        const h = await fixture({ extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        const navigation = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const otherConversation = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(navigation.changeChatTo(conversationId)).resolves.toBe(true)
        const originalIndex = h.current.database.getDatabase().characters.findIndex(value => value.chaId === characterId)
        await h.current.characters.changeChar(originalIndex)
        await navigation.changeChatTo(conversationId)
        const full = await observeChatOutput()
        const current = await observeChatOutput('current')
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: windowed })
        const sending = h.sendChat({ nativeIntent: 'ordinary', historyLimit: true })
        await h.pending()
        await expect(navigation.changeChatTo(otherConversation)).resolves.toBe(true)
        const otherIndex = h.current.database.getDatabase().characters.findIndex(value => value.chaId === otherCharacter)
        await expect(h.current.characters.changeChar(otherIndex)).resolves.toBe(true)
        expect(h.cancelReasons).toEqual([])
        const selected = h.runtime.captureSelectedConversationTarget()
        expect(full).toEqual([])
        expect(current).toEqual([])
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(h.runtime.captureSelectedConversationTarget()).toMatchObject({ characterId: selected!.characterId, conversationId: selected!.conversationId })
        expect(h.reserveRequests[0].host.plugins.chatOutput).toBe(2)
        expect(h.reserveRequests[0].historyWindow !== undefined).toBe(windowed)
        const adopted = (await h.current.raw.readConversation(characterId, conversationId))!.value
        expect(adopted.message.at(-1)?.data).toBe('Synthetic native reply')
        for (const events of [full, current]) {
            expect(events).toHaveLength(1)
            const [event] = events
            expect(event).toMatchObject({ characterIndex: originalIndex, messageIndex: adopted.message.length - 1 })
            expect(event.char.chaId).toBe(characterId)
            expect(event.char.chats[event.chatIndex].id).toBe(conversationId)
            expect(event.chat.message).toEqual(adopted.message)
        }
        expect(full[0].char.chats.find((chat: { id: string }) => chat.id === otherConversation).message).toEqual([])
        expect(full[0].char.chats[full[0].chatIndex].message).toEqual(adopted.message)
        expect(current[0].char.chats.find((chat: { id: string }) => chat.id === otherConversation)).not.toHaveProperty('message')
        expect(current[0].char.chats[current[0].chatIndex]).not.toHaveProperty('message')
        expect((await h.current.raw.readConversationMetadata(characterId, otherConversation))!.value.totalMessages).toBe(0)
        expect((await h.current.raw.readConversationMetadata(otherCharacter, 'synthetic-navigation-chat'))!.value.totalMessages).toBe(0)
    })

    it('settles a rejected execute that remains Reserved without holding the save queue', async () => {
        const h = await fixture()
        h.options.rejectExecute = true
        h.options.onExecute = () => {
            h.current.database.getDatabase().username = 'Held during rejected execute'
            h.runtime.markPersistentDataDirty(1)
        }
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow('Synthetic execute not delivered')
        expect(h.cancelReasons).toEqual(['authority'])
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        await h.runtime.flushPendingDataLocally('after-rejected-execute')
        expect((await h.current.raw.readRoot()).value.username).toBe('Held during rejected execute')
        expect(await h.storedReply()).toBeUndefined()
        const { doingChat } = await import('./generationState')
        const { get } = await import('svelte/store')
        expect(get(doingChat)).toBe(false)
    })

    it('ends a send its start trigger stopped without an error and records it as the TS stop does', async () => {
        const h = await fixture()
        const events = await observeChatOutput()
        h.options.triggerStop = true
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
        expect(h.current.database.getDatabase().statics.messages).toBe(73)
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        expect(await h.storedReply()).toBeUndefined()
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
        expect(h.cancelReasons).toEqual([])
        expect(events).toEqual([])
        expect(diagnostics.events).toContainEqual(expect.objectContaining({ phase: 'settled', edge: 'exit', outcome: 'failed' }))
    })

    it('records a cancellation that lands before execution as aborted, though its status has no cancel reason either', async () => {
        const h = await fixture()
        h.options.cancelBeforeExecution = true
        h.options.onExecute = () => { void h.runtime.closeNativeGenerations(2_000) }
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
        expect(h.cancelReasons).toEqual(['lifecycle'])
        expect(h.status()).toMatchObject({ phase: 'cancelled', cancelDecision: null, dispatch: 'none', output: 'none', stopped: false })
        expect(diagnostics.events).toContainEqual(expect.objectContaining({ phase: 'settled', edge: 'exit', outcome: 'aborted' }))
        expect(diagnostics.events).not.toContainEqual(expect.objectContaining({ phase: 'settled', outcome: 'failed' }))
    })

    it('adopts preparation effects when failure happens before Issued', async () => {
        const h = await fixture()
        h.options.preparationFailure = true
        const end = await import('./generationEnd')
        const records: GenerationEndRecord[] = []
        const stop = end.subscribeGenerationEnd(record => { records.push(record) })
        try {
            const run = end.beginGenerationEndRun({ characterId, conversationId })
            await expect(run.capture(() => h.sendChat({ nativeIntent: 'ordinary' }))).rejects.toThrow('Synthetic preparation failure')
            run.finish('failed')
            expect(records).toEqual([{ characterId, conversationId, reroll: false, status: 'failed', messageIds: [] }])
        } finally { stop() }
        expect(h.current.database.getDatabase().statics.messages).toBe(73)
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        expect(await h.storedReply()).toBeUndefined()
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
    })

    it('retains a recovery fence when preparation proof cannot be read', async () => {
        const h = await fixture()
        h.options.proofFailure = true
        h.options.onExecute = () => {
            h.current.database.getDatabase().username = 'Held while proof is unavailable'
            h.runtime.markPersistentDataDirty(1)
        }
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow('Synthetic unreadable proof')
        expect(h.runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'fenced' }])
        await expect(h.runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'refresh-required' })
        expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'fenced' }])
        h.options.proofFailure = false
        await expect(h.runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        expect(h.current.database.getDatabase().statics.messages).toBe(73)
        expect(h.current.database.getDatabase().username).toBe('Held while proof is unavailable')
        expect(h.runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        await h.runtime.flushPendingDataLocally('after-proof-recovery')
        expect((await h.current.raw.readRoot()).value.username).toBe('Held while proof is unavailable')
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
    }, 15_000)
})

// A reverse proxy, whose request function returns a provider failure as `fail` where the Ollama SDK throws it.
const reverseProxy = {
    aiModel: 'reverse_proxy', customAPIFormat: LLMFormat.OpenAICompatible,
    forceReplaceUrl: 'https://synthetic-openai.invalid/v1/chat/completions', customProxyRequestModel: 'synthetic-model',
}
const emptyChoices = '{"id":"chatcmpl-fixture","object":"chat.completion","choices":[]}'
// Provider replies, each with the failure the native OpenAI-compatible transport reports for it.
const reportedReplies = [
    { name: 'an HTTP error', status: 400, body: '{"error":{"message":"Synthetic bad request."}}',
        failure: { category: 'http', stage: 'buffered-json', field: null, httpStatus: 400, sdkMessage: 'Synthetic bad request.', prefix: 'httpError' } },
    { name: 'a malformed body', status: 200, body: emptyChoices,
        failure: { category: 'decode', stage: 'buffered-json', field: null, httpStatus: 200, sdkMessage: emptyChoices, prefix: 'httpError' } },
] satisfies { name: string; status: number; body: string; failure: NativeGenerationFailure }[]

describe('native Send from the plugin API and the DevTool autopilot', () => {
    type Harness = Awaited<ReturnType<typeof fixture>>
    beforeAll(async () => {
        await import('../plugins/apiV3/v3.svelte')
        await import('../../lib/SideBars/DevTool.svelte')
    }, 180_000)

    /** The stored tail when the reservation is made, and whether it is the revision the reservation names. */
    async function reservedTail(h: Harness, count: number) {
        const total = (await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
        const window = (await h.current.raw.readConversationWindow({ characterId, conversationId, startIndex: total - count, limit: count }))!
        return { atReservedRevision: window.revision === h.reserveRequests.at(-1)!.expectedRevision, rows: window.value.messages }
    }

    async function storedRowsAfter(h: Harness, start: number) {
        await h.runtime.flushPendingDataLocally('native-call-site-rows')
        const total = (await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
        if (total <= start) return []
        return (await h.current.raw.readConversationWindow({ characterId, conversationId, startIndex: start, limit: total - start }))!.value.messages
    }

    async function loadSendChatPlugin(permission: 'sendChat' | 'replacer' = 'sendChat') {
        const { createLocalPluginPermissionStore, installPluginPermissionStore } = await import('../storage/nativePluginPermissions')
        const { localforageInstance } = await import('../plugins/localforage.testSupport')
        const { hasher } = await import('../parser/parser.svelte')
        const v3 = await import('../plugins/apiV3/v3.svelte')
        const plugin = {
            name: 'synthetic-send-chat-plugin', version: '3.0', enabled: true, script: '',
            realArg: {}, arguments: {}, customLink: [], argMeta: {},
        } satisfies import('../plugins/plugins.svelte').RisuPlugin
        const permissions = createLocalPluginPermissionStore(() => localforageInstance(new Map()) as unknown as LocalForage)
        const hash = await hasher(new TextEncoder().encode(plugin.script))
        if (permission === 'sendChat') await permissions.grant(hash, permission)
        else for (const action of ['replacer', 'dbWrite'] as const) {
            await permissions.grant(hash, action)
            await permissions.recordGrant(plugin.name, action, Date.now())
        }
        installPluginPermissionStore(permissions)
        boundary.native = false
        try { await v3.executePluginV3(plugin) } finally { boundary.native = true }
        const api = Reflect.get(v3.getV3PluginInstance(plugin.name)!.host, 'apiFactory') as import('../plugins/apiV3/v3.svelte').RisuaiAPIV3
        return {
            api, name: plugin.name,
            sendChat: (message: string) => api.sendChat(message),
            async unload() {
                boundary.native = false
                try { await v3.loadV3Plugins([]) } finally { installPluginPermissionStore(null) }
            },
        }
    }

    function previewPort(h: Harness, first: NativeHostCall, next: (answer: NativeHostAnswerPart) => NativeHostCall | NativeGenerationPreview) {
        const result = deferred<NativeGenerationPreview>()
        const observation = deferred<NativeHostExchange>()
        h.options.onPreview = () => result.promise
        h.options.onPreviewClose = () => {
            observation.resolve({ state: 'closed' })
            result.resolve({ stopped: true })
        }
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return observation.promise
            if (!answer) return { state: 'call', id: '1', call: first }
            const reply = next(answer)
            if ('kind' in reply) return { state: 'call', id: String(Number(answer.id) + 1), call: reply }
            result.resolve(reply)
            return { state: 'closed' }
        }
    }

    it.each([false, true])('preview hooks persist an awaited plugin save and return the edited messages once (complete=%s)', async complete => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = true
        const plugin = await loadSendChatPlugin('replacer')
        const send = await import('./index.svelte')
        const provider = h.stubProvider()
        const previous = await h.lastStoredMessage()
        const lease = complete ? await h.runtime.acquireCompleteConversation('preview-patch') : null
        const events: string[] = []
        const patches: string[] = []
        const saveVariable = async (mutationId: string) => {
            const result = await plugin.api.risunestPatchConversation({
                characterId, conversationId, mutationId, chatVariables: [{ key: '$' + mutationId, value: true }],
            })
            patches.push(result.status)
        }
        const process = async (text: string) => {
            events.push('process')
            await saveVariable('process')
            await plugin.api._setPluginStorage('preview', text)
            return text + ' processed'
        }
        plugin.api.addRisuScriptHandler('editprocess', process)
        try {
            expect(!!h.runtime.getActiveConversationSession()).toBe(complete)
            await plugin.api.addRisuReplacer('beforeRequest', async (messages: OpenAIChat[], mode: string) => {
                events.push('before:' + mode)
                await saveVariable('before')
                const write = await plugin.api.risunestPatchConversation({
                    characterId, conversationId, mutationId: 'rewrite',
                    messages: [{ index: 1, messageId: 'interaction-1', set: { data: 'Blocked rewrite' } }],
                })
                patches.push(write.status)
                await plugin.api.addRisuReplacer('afterRequest', (text: string) => {
                    events.push('late')
                    return text
                })
                return messages.map(message => ({ ...message, content: message.content + ' replaced' }))
            })
            await plugin.api.addRisuReplacer('afterRequest', async (text: string, mode: string) => {
                events.push('after:' + mode)
                await saveVariable('after')
                const body = JSON.parse(text)
                await plugin.api._setPluginStorage('lastBody', body)
                return JSON.stringify({ ...body, edited: true })
            })
            const frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!
            window.dispatchEvent(new MessageEvent('message', { source: frame.contentWindow, data: { type: 'SCRIPT_SETTLED' } }))
            previewPort(h, { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }, answer => {
                const { value } = JSON.parse(answer.text)
                return answer.id === '1'
                    ? { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'user', content: value }] }
                    : { body: JSON.stringify({ messages: value }) }
            })
            await expect(h.sendChat({ previewPrompt: true }), 'preview hooks finish after the plugin save').resolves.toBe(true)
            expect(h.previewRequests.map(request => request.host.plugins)).toEqual([
                expect.objectContaining({ settled: true, editProcess: 1, replacerBeforeRequest: 1, replacerAfterRequest: 1 }),
            ])
            expect(events, 'preview hooks use only captured handlers').toEqual(['process', 'before:model', 'after:model'])
            expect(patches, 'preview hooks persist the selected conversation patch').toEqual(['busy', 'applied', 'busy', 'applied'])
            const stored = (await h.current.raw.readConversation(characterId, conversationId))!.value
            expect(stored.scriptstate).toEqual({ $before: true, $after: true })
            expect((await h.current.raw.readPluginStorage(plugin.name, 'preview'))?.value).toBe('Synthetic row')
            const messages = [{ role: 'user', content: 'Synthetic row processed replaced' }]
            expect((await h.current.raw.readPluginStorage(plugin.name, 'lastBody'))?.value).toEqual({ messages })
            expect(JSON.parse(send.previewBody)).toEqual({ messages, edited: true })
            expect(await h.lastStoredMessage()).toEqual(previous)
            expect(provider).not.toHaveBeenCalled()
        } finally {
            lease?.release()
            plugin.api.removeRisuScriptHandler('editprocess', process)
            await plugin.unload()
        }
    })

    it('preview hooks report an afterRequest error without replay', async () => {
        const h = await fixture({ messageCount: 2 })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const send = await import('./index.svelte')
        const original = send.previewBody
        const failure = new Error('Synthetic afterRequest failure')
        const after = vi.fn(() => { throw failure })
        api.addRisuReplacer('afterRequest', after)
        try {
            await expect(h.sendChat({ preview: true })).resolves.toBe(true)
            expect(after).not.toHaveBeenCalled()
            await expect(h.sendChat({ previewPrompt: true }), 'preview hooks propagate afterRequest errors').rejects.toThrow(failure.message)
            expect(after).toHaveBeenCalledTimes(1)
            expect(h.previewRequests.map(request => request.kind)).toEqual(['prompt', 'body'])
            expect(send.previewBody).toBe(original)
        } finally { api.removeRisuReplacer('afterRequest', after) }
    })

    it('preview hooks reject an output script before it runs', async () => {
        const h = await fixture({ messageCount: 2 })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const output = vi.fn((text: string) => text + ' output')
        api.addRisuScriptHandler('editoutput', output)
        try {
            previewPort(h, { kind: 'script', mode: 'editoutput', text: 'Synthetic reply' }, () => ({ stopped: true }))
            await expect(h.sendChat({ preview: true }), 'preview hooks forbid editoutput').rejects.toThrow('Unexpected native preview call')
            expect(output).not.toHaveBeenCalled()
        } finally { api.removeRisuScriptHandler('editoutput', output) }
    })

    it('preview hooks discard an answer after selection loss', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const original = send.previewBody
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const process = (text: string) => {
            h.current.stores.selectedCharID.set(-1)
            return text + ' processed'
        }
        const next = vi.fn((text: string) => text + ' late')
        api.addRisuScriptHandler('editprocess', process)
        api.addRisuScriptHandler('editprocess', next)
        try {
            previewPort(h, { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }, answer => ({ body: answer.text }))
            await expect(h.sendChat({ previewPrompt: true }), 'preview hooks fence stale Body results')
                .rejects.toMatchObject({ name: 'PersistentMutationFencedError' })
            expect(next, 'preview hooks stop the handler chain').not.toHaveBeenCalled()
            expect(send.previewBody).toBe(original)
        } finally {
            api.removeRisuScriptHandler('editprocess', next)
            api.removeRisuScriptHandler('editprocess', process)
        }
    })

    it.each([{ kind: 'editprocess' }, { kind: 'afterRequest' }] as const)('preview hooks release a pending $kind on selection loss', async ({ kind }) => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const { doingChat, reserveGeneration } = await import('./generationState')
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const original = send.previewBody
        const entered = deferred<void>()
        const pending = deferred<string>()
        const blocked = () => {
            entered.resolve()
            return pending.promise
        }
        const handlers = kind === 'editprocess' ? pluginV2.editprocess : pluginV2.replacerafterRequest
        handlers.add(blocked)
        if (kind === 'editprocess') {
            previewPort(h, { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }, answer => ({ body: answer.text }))
        }
        vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
        const outcome = h.sendChat({ previewPrompt: true }).catch(error => error)
        try {
            await Promise.race([entered.promise, outcome])
            await vi.advanceTimersByTimeAsync(1000)
            expect(get(doingChat)).toBe(true)
            h.current.stores.selectedCharID.set(-1)
            await vi.advanceTimersByTimeAsync(1000)
            await vi.waitFor(() => expect(get(doingChat), 'preview hooks release on target loss').toBe(false))
            expect(await outcome).toMatchObject({ name: 'PersistentMutationFencedError' })
            const next = reserveGeneration()
            try { expect(next?.isCurrent()).toBe(true) }
            finally { next?.release() }
            expect(send.previewBody).toBe(original)
        } finally {
            pending.resolve('Late edit')
            await outcome
            handlers.delete(blocked)
            vi.useRealTimers()
        }
        expect(send.previewBody).toBe(original)
    })

    it('preview hooks stop on pagehide while the plugin is pending', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const original = send.previewFormated
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const pending = deferred<string>()
        const process = () => {
            window.dispatchEvent(new Event('pagehide'))
            return pending.promise
        }
        api.addRisuScriptHandler('editprocess', process)
        try {
            previewPort(h, { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }, () => ({ stopped: true }))
            await expect(h.sendChat({ preview: true }), 'preview hooks abort on pagehide').rejects.toMatchObject({ name: 'AbortError' })
            expect(h.previewPorts.at(-1)).toMatchObject({ operation: h.previewRequests[0].operation, close: true })
            expect(send.previewFormated).toBe(original)
        } finally {
            pending.resolve('Late edit')
            api.removeRisuScriptHandler('editprocess', process)
        }
    })

    it('sends a plugin message natively from the revision that holds its row', async () => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin()
        const end = await import('./generationEnd')
        const records: GenerationEndRecord[] = []
        const stop = end.subscribeGenerationEnd(record => { records.push(record) })
        const provider = h.stubProvider()
        const reserved: Awaited<ReturnType<typeof reservedTail>>[] = []
        h.options.onReserve = async () => { reserved.push(await reservedTail(h, 1)) }
        try {
            const sending = plugin.sendChat('Synthetic plugin question')
            await vi.waitFor(() => expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }]))
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(provider).not.toHaveBeenCalled()
            expect(reserved).toMatchObject([{ atReservedRevision: true,
                rows: [{ role: 'user', data: 'Synthetic plugin question', chatId: expect.stringMatching(/./) }] }])
            expect(await storedRowsAfter(h, 2)).toMatchObject([
                { role: 'user', data: 'Synthetic plugin question', chatId: reserved[0].rows[0].chatId },
                { role: 'char', data: 'Synthetic native reply', chatId: 'native-answer' },
            ])
            expect(records).toEqual([{ characterId, conversationId, reroll: false, status: 'completed', messageIds: ['native-answer'] }])
        } finally {
            stop()
            await plugin.unload()
        }
    }, 30_000)

    it('sends a plugin message on the TypeScript route once when the reservation is refused', async () => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin()
        h.options.unsupported = 'fallbackModels'
        const provider = h.stubProvider()
        try {
            await expect(plugin.sendChat('Synthetic refused question')).resolves.toBe(true)
            expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }])
            expect(h.commands).not.toContain('native_generation_execute')
            expect(provider).toHaveBeenCalledTimes(1)
            expect(await storedRowsAfter(h, 2)).toMatchObject([
                { role: 'user', data: 'Synthetic refused question' }, { role: 'char', data: 'Synthetic TS reply' },
            ])
        } finally { await plugin.unload() }
    }, 30_000)

    // The Ollama SDK throws a provider failure on the TypeScript route too.
    for (const withOutput of [false, true]) {
        it(`removes only the plugin row after a failed native send ${withOutput ? 'that stored a reply' : 'without a reply'}`, async () => {
            const h = await fixture({ messageCount: 2 })
            const plugin = await loadSendChatPlugin()
            const end = await import('./generationEnd')
            const records: GenerationEndRecord[] = []
            const stop = end.subscribeGenerationEnd(record => { records.push(record) })
            try {
                const failed = expect(plugin.sendChat('Synthetic failing question')).rejects.toThrow('Synthetic provider failure')
                await h.pending()
                await h.finish(true, withOutput, 'Synthetic partial reply')
                await failed
                expect(await storedRowsAfter(h, 0)).toMatchObject([
                    { data: 'Synthetic interaction row 0' }, { data: 'Synthetic interaction row 1' },
                    ...withOutput ? [{ role: 'char', data: 'Synthetic partial reply' }] : [],
                ])
                expect(records.map(record => record.status)).toEqual(['failed'])
            } finally {
                stop()
                await plugin.unload()
            }
        }, 30_000)
    }

    it.each([
        { name: 'a failure the TypeScript route reports', end: true },
        { name: 'a run that ended stale', end: 'stale' },
    ] as const)('resolves false with the alert and removes only the plugin row after $name', async ({ end }) => {
        const h = await fixture({ messageCount: 2 })
        Object.assign(h.database, reverseProxy)
        const { language } = await import('../../lang')
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        h.options.failure = reportedReplies[0].failure
        const plugin = await loadSendChatPlugin()
        try {
            const sending = plugin.sendChat('Synthetic failing question')
            await h.pending()
            await h.finish(end, false)
            await expect(sending).resolves.toBe(false)
            expect(get(alerts)).toMatchObject({ type: 'error',
                msg: end === 'stale' ? language.generationConversationChanged : `${language.errors.httpError}Synthetic bad request.` })
            expect(await storedRowsAfter(h, 0)).toMatchObject([{ data: 'Synthetic interaction row 0' }, { data: 'Synthetic interaction row 1' }])
        } finally {
            await plugin.unload()
        }
    }, 30_000)

    async function openDevToolAction(h: Harness, name: string) {
        const { default: DevTool } = await import('../../lib/SideBars/DevTool.svelte')
        const panel = document.createElement('div')
        document.body.append(panel)
        mounted = h.current.svelte.mount(DevTool, { target: panel })
        const button = (text: string) => [...panel.querySelectorAll('button')].find(candidate => candidate.textContent?.trim() === text)
        const toggle = await vi.waitFor(() => {
            const found = button(name)
            expect(found).toBeDefined()
            return found!
        })
        toggle.click()
        const run = await vi.waitFor(() => {
            const found = button('Run')
            expect(found).toBeDefined()
            return found!
        })
        return { panel, run }
    }

    it('shows the DevTool prompt only for a completed preset chain preview', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const { run } = await openDevToolAction(h, 'Preview Prompt')
        run.click()
        await vi.waitFor(() => expect(get(alertStore)).toMatchObject({
            type: 'markdown', msg: expect.stringContaining('Synthetic native prompt'),
        }))
        alertStore.set({ type: 'none', msg: '' })
        h.database.presetChain = 'Other'
        h.options.chainRandom = () => {
            h.database.presetChain = ''
            return 0
        }
        run.click()
        expect(get(alertStore).type).toBe('wait')
        await vi.waitFor(() => expect(get(alertStore).type).toBe('none'))
        expect(h.database.presetChain).toBe('')
    })

    it('clears only the hotkey preview wait on failed preset draws and shows the next request', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const { initHotkey } = await import('../hotkey')
        let keydown!: (event: KeyboardEvent) => Promise<void>
        const listener = vi.spyOn(document, 'addEventListener').mockImplementation((type, handler) => {
            if (type === 'keydown') keydown = handler as unknown as typeof keydown
        })
        initHotkey()
        listener.mockRestore()
        const preview = () => keydown(new KeyboardEvent('keydown', { key: 'u', ctrlKey: true }))
        h.database.hotkeys = [{ key: 'u', ctrl: true, action: 'previewRequest' }]
        h.database.presetChain = 'Other'
        h.options.chainRandom = () => { throw new Error('Synthetic draw failure') }
        await preview()
        expect(get(alertStore).type).toBe('none')

        const replacement = { type: 'wait', msg: 'Loading...' } as const
        h.options.chainRandom = () => {
            alertStore.set(replacement)
            h.database.presetChain = ''
            return 0
        }
        await preview()
        expect(get(alertStore)).toBe(replacement)
        alertStore.clearStatus()

        await preview()
        expect(get(alertStore)).toMatchObject({ type: 'markdown', msg: expect.stringContaining('synthetic-native-url') })
        alertStore.set({ type: 'none', msg: '' })
    })

    /** Starts the DevTool autopilot with two entries. */
    async function runAutopilot(h: Harness) {
        const { panel, run } = await openDevToolAction(h, 'Autopilot')
        const add = run.previousElementSibling!.querySelectorAll('button')[1]
        add.click()
        add.click()
        await h.current.svelte.tick()
        const entries = [...panel.querySelectorAll('textarea')]
        expect(entries).toHaveLength(2)
        for (const [index, entry] of entries.entries()) {
            entry.value = `Synthetic autopilot ${index === 0 ? 'first' : 'second'}`
            entry.dispatchEvent(new Event('input', { bubbles: true }))
        }
        await h.current.svelte.tick()
        run.click()
        await h.pending()
        // The second entry falls back to the TypeScript route, which reads what the native send stored.
        h.options.unsupported = 'fallbackModels'
    }

    it('runs each autopilot entry as an ordinary Send over the conversation the previous send stored', async () => {
        const h = await fixture({ messageCount: 2 })
        const reserved: Awaited<ReturnType<typeof reservedTail>>[] = []
        h.options.onReserve = async () => { reserved.push(await reservedTail(h, 2)) }
        await runAutopilot(h)
        const provider = h.stubProvider()
        await h.finish()
        await vi.waitFor(async () => expect(await storedRowsAfter(h, 2)).toHaveLength(4), { timeout: 10_000 })
        expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }, { kind: 'ordinary' }])
        expect(reserved).toMatchObject([
            { atReservedRevision: true, rows: [{ data: 'Synthetic interaction row 1' },
                { role: 'user', data: 'Synthetic autopilot first', chatId: expect.stringMatching(/./) }] },
            { atReservedRevision: true, rows: [{ role: 'char', data: 'Synthetic native reply' },
                { role: 'user', data: 'Synthetic autopilot second', chatId: expect.stringMatching(/./) }] },
        ])
        expect(await storedRowsAfter(h, 2)).toMatchObject([
            { role: 'user', data: 'Synthetic autopilot first' }, { role: 'char', data: 'Synthetic native reply' },
            { role: 'user', data: 'Synthetic autopilot second' }, { role: 'char', data: 'Synthetic TS reply' },
        ])
        expect(provider).toHaveBeenCalledTimes(1)
        expect(String(provider.mock.calls[0][1]?.body)).toContain('Synthetic native reply')
    }, 30_000)

    it('runs the next autopilot entry after a native failure the TypeScript route reports', async () => {
        const h = await fixture({ messageCount: 2 })
        Object.assign(h.database, reverseProxy)
        h.options.failure = reportedReplies[0].failure
        await runAutopilot(h)
        vi.mocked(tauriFetch).mockImplementation(async () => new Response(JSON.stringify({
            choices: [{ message: { role: 'assistant', content: 'Synthetic TS reply' } }],
        }), { status: 200, headers: { 'Content-Type': 'application/json' } }))
        await h.finish(true, false)
        await vi.waitFor(async () => expect(await storedRowsAfter(h, 2)).toHaveLength(3), { timeout: 10_000 })
        expect(await storedRowsAfter(h, 2)).toMatchObject([
            { role: 'user', data: 'Synthetic autopilot first' },
            { role: 'user', data: 'Synthetic autopilot second' }, { role: 'char', data: 'Synthetic TS reply' },
        ])
        expect(tauriFetch).toHaveBeenCalledTimes(1)
    }, 30_000)
})

describe('native failures the TypeScript route reports through its error response', () => {
    interface Send { inlay: boolean; messageCount?: number; continued?: boolean; complete?: boolean; handlerFailure?: boolean }

    /** Sends once and returns what the user sees: the result, the alert and the stored rows. */
    async function sendOnce(route: 'ts' | 'native', reply: (typeof reportedReplies)[number], send: Send) {
        const h = await fixture({ messageCount: send.messageCount ?? 2 })
        Object.assign(h.database, reverseProxy, { inlayErrorResponse: send.inlay })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const handler = () => { throw new Error('Synthetic handler failure.') }
        if (send.handlerFailure) api.addRisuScriptHandler('editoutput', handler)
        const completeLease = send.complete
            ? await h.runtime.acquireCompleteConversation('error-response-complete', h.runtime.captureSelectedConversationTarget()!) : null
        try {
            if (route === 'ts') {
                h.options.unsupported = 'fallbackModels'
                const body = send.handlerFailure ? JSON.stringify({ choices: [{ message: { role: 'assistant', content: 'Synthetic native reply' } }] }) : reply.body
                vi.mocked(tauriFetch).mockImplementation(async () => new Response(body,
                    { status: send.handlerFailure ? 200 : reply.status, headers: { 'Content-Type': 'application/json' } }))
            } else if (send.handlerFailure) {
                h.options.onHostExchange = ({ serve }) => serve ? { state: 'closed' } : new Promise(() => {})
                h.options.failure = { category: 'plugin', field: 'thrown', stage: 'output', httpStatus: null, sdkMessage: 'Synthetic handler failure.' }
            } else h.options.failure = reply.failure
            const sending = h.sendChat({ nativeIntent: 'ordinary', continue: send.continued })
                .then(sent => ({ sent }), (error: Error) => ({ thrown: error.message }))
            if (route === 'native') {
                await h.pending()
                await h.finish(true, !!send.handlerFailure)
                // The failed attempt is settled before anything writes the error row.
                await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toEqual([]))
            }
            const result = await sending
            await h.runtime.flushPendingDataLocally('error-response-rows')
            const total = (await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
            const rows = (await h.current.raw.readConversationWindow({ characterId, conversationId, startIndex: 0, limit: total }))!.value.messages
            const { type, msg } = get(alerts)
            return { shown: { result, alert: { type, msg }, rows: rows.map(({ role, data, saying }) => ({ role, data, saying })) },
                // The failed attempt's guard and its committed effects, which the error row must follow.
                settled: { guards: h.runtime.getNativeGenerationGuards(), messages: h.current.database.getDatabase().statics.messages } }
        } finally {
            completeLease?.release()
            api.removeRisuScriptHandler('editoutput', handler)
        }
    }

    /** What the native send shows, once it matches the TypeScript send's for the same provider reply. */
    async function compared(reply: (typeof reportedReplies)[number], send: Send) {
        const ts = await sendOnce('ts', reply, send)
        app!.restore()
        app = undefined
        boundary.native = false
        const native = await sendOnce('native', reply, send)
        // The fixture stores the native reply without the speaker the native route writes.
        const shown = ({ shown: outcome }: typeof ts) => send.handlerFailure
            ? { ...outcome, rows: outcome.rows.map(({ role, data }) => ({ role, data })) } : outcome
        expect(shown(native)).toEqual(shown(ts))
        expect(native.settled).toEqual({ guards: [], messages: 73 })
        return native.shown
    }
    const fence = (message: string) => `\`\`\`risuerror\n${message}\n\`\`\``

    it.each(reportedReplies.flatMap(reply => [false, true].map(inlay => ({ ...reply, inlay }))))(
        'shows $name as the TypeScript route does (error response=$inlay)', async ({ inlay, ...reply }) => {
            const { language } = await import('../../lang')
            const native = await compared(reply, { inlay })
            const message = `${language.errors.httpError}${reply.failure.sdkMessage}`
            expect(native.result).toEqual({ sent: false })
            expect(inlay ? native.alert.type : native.alert).toEqual(inlay ? 'none' : { type: 'error', msg: message })
            expect(native.rows.map(row => row.data)).toEqual(['Synthetic interaction row 0',
                inlay ? `Synthetic interaction row 1\n${fence(message)}` : 'Synthetic interaction row 1'])
        }, 60_000)

    it.each([
        { name: 'appends the error row after a user row', send: { messageCount: 1 } },
        { name: 'appends the error row after a user row of a complete conversation', send: { messageCount: 1, complete: true } },
        { name: 'fences the last reply of a complete conversation', send: { complete: true } },
        { name: 'fences the target row of a failed continue', send: { continued: true } },
    ])('$name as the TypeScript route does', async ({ send }) => {
        const { language } = await import('../../lang')
        const native = await compared(reportedReplies[0], { inlay: true, ...send })
        const error = fence(`${language.errors.httpError}Synthetic bad request.`)
        expect(native.result).toEqual({ sent: false })
        expect(native.rows.at(-1)).toEqual(send.messageCount === 1
            ? { role: 'char', data: error, saying: characterId }
            : { role: 'char', data: `Synthetic interaction row 1\n${error}` })
    }, 60_000)

    it('alerts a failure after a script error stored the fallback row, without an error row, as the TypeScript route does', async () => {
        const native = await compared(reportedReplies[0], { inlay: true, handlerFailure: true })
        expect(native.result).toEqual({ thrown: 'Synthetic handler failure.' })
        expect(native.rows.map(row => row.data)).toEqual(['Synthetic interaction row 0', 'Synthetic interaction row 1', 'Synthetic native reply'])
    }, 60_000)
})
