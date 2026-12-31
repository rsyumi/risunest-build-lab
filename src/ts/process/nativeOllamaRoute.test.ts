// @vitest-environment happy-dom
import { afterEach, beforeAll, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import { get, type Readable } from 'svelte/store'
import { readFileSync } from 'node:fs'
import { createHash } from 'node:crypto'
import { fetch as tauriFetch } from '@tauri-apps/plugin-http'
import { clearMocks, mockIPC } from '@tauri-apps/api/mocks'
import type { Channel } from '@tauri-apps/api/core'
import { bootChatInteractionApp, changeLeases, interactionCharacterId as characterId, interactionConversationId as conversationId, interactionSiblingId } from '../../lib/ChatScreens/chatInteractionApp.testSupport'
import type { Chat, Database, Message } from '../storage/database.svelte'
import type {
    NativeGenerationFailure, NativeGenerationFinishRerollResult, NativeGenerationPreview, NativeGenerationPreviewReply, NativeGenerationStatus, NativeGenerationStreamUpdate, NativeGenerationTicket,
    NativeHostAnswerPart, NativeHostCall, NativeHostExchange, NativeHypaProgress, NativeLuaNotice,
} from '../storage/nativeGeneration'
import type { BlobStore } from '../storage/blobStore'
import { holdTakeovers } from '../storage/commitTakeover.testSupport'
import type { PersistentRevisionLease, WorkingSetCommit } from '../storage/persistentDataStore'
import { deferred } from '../storage/saveCoordinator.testSupport'
import { conversationPatchKeys } from '../storage/displayedDataChanges'
import type { ConversationHistoryMapping } from '../storage/conversationJournalRebase'
import type { GenerationEndRecord } from './generationEnd'
import type { OpenAIChat } from './index.svelte'
import type { NativeInputReply } from '../storage/nativeInput'
import type { ChatOutputListener, ChatOutputListenerArg } from '../plugins/pluginChatOutputListeners'
import { nativeTokenizeAnswer } from '../tokenizer.testSupport'
import { LLMFormat } from '../model/types'
import { activatePresetChain } from './presetChain'

vi.mock('@tauri-apps/plugin-fs', async () => (await import('../storage/tauriFs.testSupport')).pluginFsModule({
    readFile: vi.fn<typeof import('@tauri-apps/plugin-fs').readFile>(),
}))
const boundary = vi.hoisted(() => ({ native: false, mobile: false, invoke: vi.fn() }))
const transformer = vi.hoisted(() => ({ pipeline: vi.fn(), env: {} }))
vi.mock('@huggingface/transformers', () => transformer)
const webllm = vi.hoisted(() => ({ CreateMLCEngine: vi.fn() }))
vi.mock('@mlc-ai/web-llm', () => webllm)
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

/** Longer than a test runs, so that a close ends only when its sends have settled. */
const CLOSE_BOUND = 60_000

// Each test boots the whole app, and a busy runner can stop this process for longer than the default second.
vi.setConfig({ testTimeout: 30_000 })
const { waitFor } = vi
vi.waitFor = (callback, options = 10_000) => waitFor(callback, options)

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

async function expectGenerationReleased(h: Awaited<ReturnType<typeof fixture>>) {
    await expect(h.runtime.waitForNativeGenerationTarget({ characterId, conversationId })).resolves.toBe('released')
    expect(h.runtime.getNativeGenerationGuards()).toEqual([])
}

async function enableImageView(h: Awaited<ReturnType<typeof fixture>>) {
    const lease = await h.runtime.acquireCompleteConversation('image-view')
    try {
        h.current.selected().viewScreen = 'imggen'
        h.database.sdProvider = 'webui'
        await h.runtime.flushPendingDataLocally('image-view')
    } finally { lease.release() }
    h.options.imageView = true
    vi.stubGlobal('__TAURI_INTERNALS__', { transformCallback: () => 1 })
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
// The page asks a refused exchange again, so a reply that ends quickly would hide it.
let refusedExchanges = 0
beforeEach(() => {
    refusedExchanges = 0
    mockIPC(() => undefined)
    boundary.native = false
    boundary.mobile = false
    boundary.invoke.mockReset()
    transformer.pipeline.mockReset()
    vi.mocked(tauriFetch).mockReset()
    diagnostics.events.length = 0
})
let openTakeovers: ReturnType<typeof holdTakeovers>['open'] | undefined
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
        clearMocks()
        mounted = undefined; popupMounted = undefined; app = undefined
        document.body.replaceChildren()
        boundary.native = false
        if (cachesDescriptor) Object.defineProperty(globalThis, 'caches', cachesDescriptor)
        else Reflect.deleteProperty(globalThis, 'caches')
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
    }
    expect(navigationAllowed).toBe(false)
    expect(openTakeovers?.size ?? 0, 'leases of takeovers that nothing ended').toBe(0)
    expect(refusedExchanges, 'host exchanges that no hook of the test explains').toBe(0)
    for (const result of unmounts) if (result.status === 'rejected') throw result.reason
})

/** The error text of a failed script, as the native side sends it. */
function luaError(phase: string) { return `[string "..."]:4: ${phase} boom` }

function luaNotice(phase: string, kind: 'error' | 'timeout'): NativeLuaNotice {
    return kind === 'error' ? { errors: [{ message: luaError(phase) }] } : { timedOut: true }
}

/** What a poll says about a notice the page has seen. */
const seenNotice = (kind: 'error' | 'timeout') => kind === 'error' ? { errors: 1 } : { errors: 0, timedOut: true }

/** What the last reply left out because its chat was left, with the names of the settings. */
async function leftOutNotice() {
    const notice = get((await import('./leftFollowUps')).leftFollowUps)
    return notice && { name: notice.name, items: notice.items }
}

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
    const markers = new Map<string, string>()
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
    let leaseId = 0
    // The app core commits on the revision it finds, so a save of the page during its reads is no conflict.
    const commitAsCore = async (change: () => Promise<Omit<WorkingSetCommit, 'expectedRevision'>>) => {
        for (;;) {
            const { revision: expectedRevision } = await current.raw.readRoot()
            const input = await change()
            try {
                return await current.raw.commit({ expectedRevision, ...input })
            } catch (error) {
                if ((error as Error).name !== 'RevisionConflictError') throw error
            }
        }
    }
    const fixtureStore = current.raw
    const leaseRegistry = new Map<string, { lease: PersistentRevisionLease; revision: number; store: typeof fixtureStore }>()
    changeLeases(runtime.store, lease => {
        const token = `synthetic-lease-${++leaseId}`
        const release = lease.release.bind(lease)
        Object.assign(lease, { [leases.nativePersistentRevisionLease]: token, release: async () => {
            leaseRegistry.delete(token)
            await release()
        } })
        leaseRegistry.set(token, { lease, revision: lease.revision, store: fixtureStore })
        return lease
    })
    production.configurePersistentDataRuntime({ nativeGeneration: facade.createNativeGenerationPort() })
    const takeovers = holdTakeovers(runtime.store)
    openTakeovers = takeovers.open
    let ticket: NativeGenerationTicket = { epoch: '1', sequence: '1' }
    const initialStatus: NativeGenerationStatus = {
        ...{ characterId, conversationId }, ticket, phase: 'reserved', messageId: 'native-answer',
        checkpoint: '0', committedRevision: null, pendingCommit: false, streaming: false, preparationReady: false,
        preparationError: null, stopped: false, dispatch: 'none', output: 'none', cancelDecision: null,
        failure: null, diagnosticsAvailable: false,
    }
    let status = initialStatus
    let listenerEdited = false
    const requestPatchKeys = new Set<string>()
    let effectsCommitted = false
    let outputCommitted = false
    let rerollOutputCommitted = false
    const rerollKey = JSON.stringify(['conversation', characterId, conversationId, 'rerollRecovery'])
    let projected: NativeGenerationFinishRerollResult | undefined
    const commands: string[] = []
    const sent = new Map<string, () => void>()
    const cancelReasons: string[] = []
    const reserveRequests: Record<string, any>[] = []
    const inputRequests: Record<string, any>[] = []
    const previewRequests: Record<string, any>[] = []
    const previewPorts: Record<string, any>[] = []
    const wake: (() => void)[] = []
    let nextPoll = deferred<void>()
    const cancellationWaiters: (() => void)[] = []
    let executionFinished = false
    const options = { holdCancellation: false, unsupported: '', lostExecuteReply: false, proofFailure: false, rejectExecute: false, preparationFailure: false,
        triggerStop: false, cancelBeforeExecution: false, rejectCancellations: 0, onCancel: undefined as ((args: Record<string, any>) => void) | undefined, failure: undefined as NativeGenerationFailure | undefined,
        errorInfo: undefined as NativeGenerationStatus['errorInfo'],
        // The record units the reservation names, which the send's triggers and Lua can write.
        outputRecordKeys: [] as string[],
        recordKeys: [] as string[],
        banCharacterset: undefined as string[] | undefined,
        preparationOnlyBans: false,
        replyAccepted: false,
        onInput: undefined as undefined | (() => void),
        onReserve: undefined as undefined | (() => void | Promise<void>), onExecute: undefined as undefined | (() => void),
        onPreview: undefined as undefined | (() => Promise<void | NativeGenerationPreviewReply>),
        onPreviewClose: undefined as undefined | (() => void),
        chainRandom: undefined as undefined | (() => number | Promise<number>),
        onEmbeddingPreparation: undefined as undefined | (() => Promise<void>),
        /** A summary or a Lua search lost its page, so the core ended the preparation by itself. */
        preparationLost: false,
        // Runs while the native preparation is in progress, before its commit.
        onPreparation: undefined as undefined | ((progress: Channel<NativeHypaProgress>) => Promise<void>),
        localSummary: false,
        finishLocalEmbeddingOnStop: false,
        pageCalls: false,
        mcpPrompt: undefined as string | undefined,
        outputLua: false,
        onIssued: undefined as undefined | (() => Promise<void>),
        onRequestPatchCommitted: undefined as undefined | (() => void),
        luaRequestNotice: undefined as NativeGenerationStatus['luaRequestNotice'],
        /** The `@@emo` names a terminal status with a committed reply carries. */
        emotions: undefined as string[] | undefined,
        processEmotions: undefined as string[] | undefined,
        onEmotion: undefined as undefined | ((ticket: NativeGenerationTicket, names: string[] | null) => Promise<unknown>),
        emotionLocalEmbedding: false,
        emotionPageCalls: false,
        imageView: false,
        onImage: undefined as undefined | ((request: Record<string, unknown>) => Promise<unknown>),
        /** The `alertError` texts of the tool rounds a terminal status carries. */
        toolAlerts: undefined as string[] | undefined,
        onProof: undefined as undefined | (() => Promise<void>),
        afterProof: undefined as undefined | (() => Promise<void>),
        onStream: undefined as undefined | ((have: string | undefined, seenEmotions?: number) => Promise<NativeGenerationStreamUpdate>),
        terminalOnlyContinue: false,
        loseRerollReply: false,
        onHostExchange: undefined as undefined | ((request: { serve: boolean; preparation: boolean; releasePreparation: boolean; emotion: boolean;
            ticket?: NativeGenerationTicket; banCharacterset?: string[]; releaseBanUpdates?: boolean
            answer: NativeHostAnswerPart | null }) => NativeHostExchange | Promise<NativeHostExchange>),
        onReleasePlugins: undefined as undefined | (() => void | Promise<void>),
        onStatus: undefined as undefined | (() => NativeGenerationStatus),
    }
    /** The send that native refuses to execute, because the send before it is not settled in the same chat. */
    let held: NativeGenerationStatus | undefined
    const isHeld = (asked: NativeGenerationTicket) => !!held && asked.sequence === held.ticket.sequence
    let releases = 0
    let reportActive = false
    const mcpAnswers: { id: number; answer: string }[] = []
    const mcpAnswered = deferred<void>()
    const closeMcp = deferred<void>()
    let mcpPromptSent = false
    let observedToolAlerts: number | undefined
    let observedRedraws: number | undefined
    const publish = () => { for (const resolve of wake.splice(0)) resolve() }
    const continuing = () => reserveRequests.at(-1)?.intent?.kind === 'continue'
    const currentContinueBase = async (totalMessages?: number) => {
        const count = totalMessages ?? (await current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
        if (count === 0) return undefined
        return (await current.raw.readConversationWindow({ characterId, conversationId, startIndex: count - 1, limit: 1 }))?.value.messages[0]
    }
    /** The last row when the streamed text began. */
    let streamAnchor: string | undefined
    /** As the app core, finds the stored reply and the continued message by ID, and keeps the place where a stream began. */
    const replyPlace = async (count: number) => {
        const anchor = outputCommitted ? status.messageId : continuing() ? status.continuedMessageId : streamAnchor
        const fallback = outputCommitted || continuing() ? count - 1 : count
        if (!anchor) return fallback
        const tail = await current.raw.readConversationWindow({ characterId, conversationId, startIndex: Math.max(0, count - 20), limit: 20 })
        const offset = tail!.value.messages.findLastIndex(row => row.chatId === anchor)
        return offset < 0 ? fallback : Math.max(0, count - 20) + offset + (outputCommitted || continuing() ? 0 : 1)
    }
    const answer = async (command: string, args: Record<string, any>) => {
        // The tokenizer's own command, answered as the device answers it and kept out of the route's log.
        if (command === 'tokenize_batch') return nativeTokenizeAnswer(args.request)
        // The MCP registry orders the entries a TypeScript request selects.
        if (command === 'native_mcp_order') return args.selected
        if (command === 'text_cbs' || command === 'text_scripts') {
            return (await import('../text/textCore.testSupport')).answerTextCommand(command, args.request, database, runtime.store)
        }
        commands.push(command)
        sent.get(command)?.()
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
                mcpAnswered.resolve()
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
            case 'native_image_start':
                if (!options.onImage) throw new Error('Unexpected image request')
                return options.onImage(args.request)
            case 'native_generation_emotion':
                if (!options.onEmotion) throw new Error('Unexpected emotion request')
                return options.onEmotion(args.ticket, args.recentEmotions)
            case 'native_generation_host_init': return
            case 'native_generation_request_patch': {
                const { expectedRevision, unitMutations, conversations } = args.patch
                const { revision } = await current.raw.commit({ expectedRevision, unitMutations, conversations })
                for (const unit of unitMutations) requestPatchKeys.add(unit.key)
                for (const key of conversationPatchKeys(conversations)) requestPatchKeys.add(key)
                if (conversations.some(range => range.type === 'replace-range' && (range.deleteCount || range.messages.length))) {
                    requestPatchKeys.add(JSON.stringify(['messages', characterId, conversationId]))
                }
                status = { ...status, committedRevision: revision }
                options.onRequestPatchCommitted?.()
                return revision
            }
            case 'native_generation_active': return reportActive ? [status] : []
            case 'native_generation_finish_reroll': {
                if (projected) return projected
                if (!status.rerollPending) throw new Error('No synthetic reroll pending')
                status = { ...status, rerollPending: undefined }
                if (args.request.action === 'release') return { kind: 'released' }
                // Answer the native command with the existing projection helpers on this fixture's single choice.
                const { projectResponseVariant, snapshotResponse } = await import('../responseVariants')
                const { revision, value } = (await current.raw.readConversation(characterId, conversationId))!
                const { original, startIndex, outputs } = value.rerollRecovery!
                const generated = value.message.slice(startIndex)
                expect(outputs).toEqual(Object.fromEntries(generated.map(row => [row.chatId, row])))
                const variants = original.at(-1)!.responseVariants!
                const id = 'synthetic-native-selection'
                variants.candidates.push({ id, messages: snapshotResponse(generated) })
                const messages = projectResponseVariant(variants, id)
                const commit = await current.raw.commit({ expectedRevision: revision,
                    conversations: [{ type: 'replace-range', characterId, conversationId, start: startIndex,
                        deleteCount: generated.length, messages }],
                    unitMutations: [{ type: 'delete', key: rerollKey }],
                })
                projected = { kind: 'projected', characterId, conversationId, revision: commit.revision,
                    affectedUnitKeys: [JSON.stringify(['messages', characterId, conversationId]), rerollKey] }
                if (options.loseRerollReply) throw new Error('Synthetic lost reroll acknowledgement')
                return projected
            }
            case 'native_generation_host_exchange':
                if (args.releasePlugins) {
                    releases++
                    await options.onReleasePlugins?.()
                    return { state: 'idle' }
                }
                if (!options.onHostExchange) {
                    refusedExchanges++
                    throw new Error('Unexpected host exchange with no sampled hook')
                }
                return options.onHostExchange({ serve: args.serve, preparation: args.preparation === true, emotion: args.emotion === true,
                    ticket: args.ticket, banCharacterset: args.banCharacterset, releaseBanUpdates: args.releaseBanUpdates,
                    releasePreparation: args.releasePreparation === true, answer: args.answer })
            case 'native_generation_reserve_ollama':
                reserveRequests.push(args.request)
                await options.onReserve?.()
                if (options.unsupported) return { unsupported: options.unsupported }
                if (status.recovering) {
                    held = { ...initialStatus, ticket: { epoch: ticket.epoch, sequence: String(Number(ticket.sequence) + 1) } }
                    return { ticket: held.ticket }
                }
                if (status.phase !== 'reserved' && status.phase !== 'running') {
                    ticket = { epoch: ticket.epoch, sequence: String(Number(ticket.sequence) + 1) }
                    status = { ...initialStatus, ticket, messageId: 'native-answer-' + ticket.sequence }
                    listenerEdited = effectsCommitted = outputCommitted = rerollOutputCommitted = executionFinished = false
                    streamAnchor = undefined
                    requestPatchKeys.clear()
                }
                return { ticket, ...(options.onEmbeddingPreparation && { localEmbedding: true }),
                    ...(options.localSummary && { localSummary: true }),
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
                return options.onHostExchange({ serve: args.serve, preparation: false, releasePreparation: false, emotion: false, answer: args.answer })
            case 'native_generation_preview':
                previewRequests.push(args.request)
                const result = await options.onPreview?.()
                if (result) return result
                if (options.unsupported) return { unsupported: options.unsupported }
                const processEmotions = options.processEmotions
                return args.request.kind === 'prompt' ? { processEmotions, prompt: [{ role: 'user', content: 'Synthetic native prompt' }] }
                    : { processEmotions, body: JSON.stringify({ url: 'synthetic-native-url', body: { messages: [] } }) }
            case 'native_generation_execute': {
                if (isHeld(args.ticket)) throw { code: 'validation', message: 'native-generation:target-active' }
                try {
                    options.onExecute?.()
                    if (options.rejectExecute) throw new Error('Synthetic execute not delivered')
                    if (options.onPreparation) {
                        status = { ...status, phase: 'running' }
                        await options.onPreparation(args.hypaProgress)
                    }
                    if (options.onEmbeddingPreparation) {
                        status = { ...status, phase: 'running' }
                        await options.onEmbeddingPreparation()
                        if (options.preparationLost) return status = { ...status, phase: 'cancelled', cancelDecision: 'authority' }
                    }
                    const { revision } = await commitAsCore(async () => ({
                        unitMutations: [{ type: 'set', key: '["root","statics"]', value: { ...database.statics, messages: 73 } }] }))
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
                        streaming: !!options.onStream, ...(options.onStream && { streamed: true }),
                        deferStreamingDisplay: !!options.onStream && database.streamingDeferDisplayProcessing,
                        luaRequestNotice: options.luaRequestNotice,
                        processEmotions: options.processEmotions,
                        ...(continuedMessageId !== undefined && { continuedMessageId }),
                        ...((options.onStream || options.terminalOnlyContinue) && continuedMessageId && { messageId: continuedMessageId }) }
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
                observedRedraws = args.after?.redraw
                if (isHeld(args.ticket)) return held
                if (options.onStatus) return options.onStatus()
                if (args.after && args.waitMs && status.phase === 'running') await new Promise<void>(resolve => {
                    wake.push(resolve)
                    nextPoll.resolve()
                    nextPoll = deferred<void>()
                })
                return status
            case 'native_generation_stream':
                if (!options.onStream) throw new Error('Unexpected native streaming read')
                if (!outputCommitted && !continuing()) streamAnchor ??= (await currentContinueBase())?.chatId
                return options.onStream(args.have, args.seenEmotions)
            case 'native_generation_cancel':
                if (isHeld(args.ticket)) return held = { ...held!, phase: 'cancelled', cancelDecision: args.reason }
                options.onCancel?.(args)
                if (options.rejectCancellations > 0) {
                    options.rejectCancellations--
                    throw new Error('Synthetic cancel not delivered')
                }
                if (args.beforeDispatch && status.dispatch === 'issued') return status
                cancelReasons.push(args.reason)
                if (args.beforeReply && options.replyAccepted) return status
                if (options.holdCancellation) await new Promise<void>(resolve => { cancellationWaiters.push(resolve) })
                if (args.reason === 'user' && status.phase === 'running'
                    && (status.dispatch === 'none' ? options.finishLocalEmbeddingOnStop || options.pageCalls : options.outputLua)) {
                    status = { ...status, cancelDecision: 'user' }
                    publish()
                    return status
                }
                // Before execution the record holds no cancel reason, as a start trigger's stop holds none; only `stopped` differs.
                status = { ...status, phase: 'cancelled', streaming: false, cancelDecision: options.cancelBeforeExecution ? null : status.cancelDecision ?? args.reason }
                publish()
                return status
            case 'native_generation_proof': {
                await options.onProof?.()
                if (options.proofFailure) throw new Error('Synthetic unreadable proof')
                if (isHeld(args.ticket)) return { ticket: held!.ticket, revision: (await current.raw.readRoot()).revision, at: held!.phase,
                    affectedUnitKeys: [], outputMessageId: null, receipts: { normalization: null, effects: [], output: null },
                    failedWithOutput: false }
                const affected = new Set(requestPatchKeys)
                if (effectsCommitted) affected.add('["root","statics"]')
                if (outputCommitted || listenerEdited) affected.add(JSON.stringify(['messages', characterId, conversationId]))
                if (rerollOutputCommitted) affected.add(rerollKey)
                const proof = { ticket, revision: (await current.raw.readRoot()).revision,
                    ...(status.phase === 'running' && options.outputRecordKeys.length > 0 && { outputRecordKeys: options.outputRecordKeys }),
                    at: status.phase !== 'reserved' && status.phase !== 'running' ? status.phase : status.dispatch === 'none' ? 'preparing' : 'issued',
                    affectedUnitKeys: [...affected],
                    outputMessageId: outputCommitted ? status.messageId : null,
                    receipts: { normalization: null, effects: [], output: null },
                    failedWithOutput: status.phase === 'failed' && outputCommitted }
                await options.afterProof?.()
                return proof
            }
            // Without a script or a macro the input stage stores the submitted text as it is.
            case 'native_script_input': {
                // A commit that was refused is settled by the next call of its request.
                const refused = inputRequests.some(request => request.requestId === args.request.requestId)
                inputRequests.push(args.request)
                if (refused) return { kind: 'stale', reason: 'revision' } satisfies NativeInputReply
                options.onInput?.()
                const { expectedRevision, text } = args.request
                const start = (await current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
                const last = start && !text ? await current.raw.readConversationWindow({ characterId, conversationId, startIndex: start - 1, limit: 1 }) : null
                const data = text || (database.useSayNothing && last?.value.messages[0]?.role !== 'user' ? '*says nothing*' : '')
                if (!data) return { kind: 'unchanged', revision: expectedRevision } satisfies NativeInputReply
                const { revision } = await current.raw.commit({ expectedRevision, conversations: [{ type: 'replace-range', characterId, conversationId,
                    start, deleteCount: 0, messages: [{ role: 'user', data, chatId: `native-input-${start}` }] }] })
                return { kind: 'committed', revision, affectedUnitKeys: [JSON.stringify(['messages', characterId, conversationId])],
                    emotions: [] } satisfies NativeInputReply
            }
            default: throw new Error(`Unexpected boundary command: ${command}`)
        }
    }
    boundary.invoke.mockImplementation((command: string, args?: Record<string, any>) => takeovers.invoke(rest => answer(command, rest), args))
    boundary.native = true
    const { sendChat } = await import('./index.svelte')
    return {
        current, runtime, database, sendChat, commands, cancelReasons, reserveRequests, inputRequests, previewRequests, previewPorts, options, ticket,
        executionFinished: () => executionFinished,
        /** How often the page said that it can no longer serve the reply. */
        releases: () => releases,
        status: () => status, refreshStatus: publish,
        mcpAnswers, mcpAnswered: mcpAnswered.promise, closeMcp,
        observedToolAlerts: () => observedToolAlerts,
        observedRedraws: () => observedRedraws,
        setRedraws(redraw: NativeGenerationStatus['redraw']) { status = { ...status, redraw } },
        setStreamEmotions(streamEmotions: NativeGenerationStatus['streamEmotions']) {
            status = { ...status, streamEmotions }
        },
        publishToolAlerts(toolAlerts: string[]) {
            status = { ...status, toolAlerts }
            publish()
        },
        publishLuaNotice(phase: 'request' | 'output' | 'outputTrigger', notice: 'error' | 'timeout' | NativeLuaNotice) {
            const key = ({ request: 'luaRequestNotice', output: 'luaOutputNotice', outputTrigger: 'luaOutputTriggerNotice' } as const)[phase]
            status = { ...status, [key]: typeof notice === 'string' ? luaNotice(phase, notice) : notice }
            publish()
        },
        publishRegexTimeout() {
            status = { ...status, regexTimeoutNotice: true }
            publish()
        },
        async restoreRunningTicketWithLuaNotices() {
            status = { ...status, phase: 'running', dispatch: 'issued', preparationReady: true, streaming: !!options.onStream,
                regexTimeoutNotice: true,
                luaRequestNotice: luaNotice('request', 'error'), luaOutputNotice: luaNotice('output', 'error'),
                luaOutputTriggerNotice: luaNotice('outputTrigger', 'error') }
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
        async publishCheckpoint(content: string, speech?: NativeGenerationStatus['speech']) {
            await this.finish('checkpoint', true, content, undefined, speech)
            publish()
        },
        /** Native gave up a commit, and nothing runs for the send any more. `replyKept` when it was the one of the reply. */
        stall(replyKept = true) {
            status = { ...status, pendingCommit: true, streaming: false, output: 'unavailable', recovering: true, ...(replyKept && { replyKept }) }
            publish()
        },
        finishEmptyChoices(resendChat?: boolean, phase: 'completed' | 'stale' = 'completed') {
            status = { ...status, phase, output: 'emptyChoices', checkpoint: '1', resendChat,
                ...(options.onEmotion && { emotionPending: true as const }) }
            publish()
        },
        async finish(failed: boolean | 'stale' | 'interrupted' | 'checkpoint' | 'igp' = false, withOutput = true, content = 'Synthetic native reply', followUp?: NativeGenerationStatus['followUp'],
            speech?: NativeGenerationStatus['speech'], resendChat?: boolean) {
            if (status.recovering) status = { ...status, pendingCommit: false, recovering: undefined, replyKept: undefined, output: 'none' }
            if (withOutput) {
                let rerolling = false
                const { revision } = await commitAsCore(async () => {
                    const metadata = await current.raw.readConversationMetadata(characterId, conversationId)
                    const count = metadata!.value.totalMessages
                    const place = await replyPlace(count)
                    const base = continuing() ? await currentContinueBase(place + 1) : undefined
                    // Native reroll stores the same canonical row in both the message and recovery units.
                    const row: Message = { ...base, chatId: status.messageId, data: content, role: status.streaming && base ? base.role : 'char' }
                    const chat = { ...metadata!.value.conversation, message: [] }
                    const deleteCount = continuing() || outputCommitted ? 1 : 0
                    const start = place
                    if (chat.rerollRecovery?.phase === 'generating') {
                        const { trackRerollOutput } = await import('../responseVariants')
                        trackRerollOutput(chat, row, start, base?.chatId)
                        // Native Continue also removes the replaced ID when a resend followed the first output.
                        if (base?.chatId && base.chatId !== row.chatId) delete chat.rerollRecovery.outputs[base.chatId]
                    }
                    const recovery = chat.rerollRecovery
                    rerolling = recovery?.phase === 'generating'
                    return {
                        conversations: [{ type: 'replace-range', characterId, conversationId,
                            start, deleteCount, messages: [row] }],
                        ...(rerolling && { unitMutations: [{ type: 'set', key: rerollKey, value: recovery }] }),
                    }
                })
                outputCommitted = true
                rerollOutputCommitted = rerolling
                status = { ...status, output: 'committed', committedRevision: revision }
                if (failed === 'checkpoint') {
                    status = { ...status, checkpoint: '1', speech }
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
                : { ...status, phase: failed ? 'failed' : 'completed', streaming: false, followUp, speech, resendChat,
                    ...(!failed && rerollOutputCommitted && { rerollPending: true as const }),
                    ...(failed && options.errorInfo && { errorInfo: options.errorInfo }),
                    ...(withOutput && options.emotions && { emotions: options.emotions }),
                    ...(withOutput && options.onEmotion && { emotionPending: true as const }),
                    ...(withOutput && options.imageView && { imageView: true as const }),
                    ...(options.emotionLocalEmbedding && { emotionLocalEmbedding: true as const, emotionPageCalls: true as const }),
                    ...(options.emotionPageCalls && { emotionPageCalls: true as const }),
                    ...(options.toolAlerts && { toolAlerts: options.toolAlerts }),
                    failure: failed ? options.failure ?? { category: 'http', stage: 'body', field: null, httpStatus: 503, sdkMessage: 'Synthetic provider failure' } : null }
            publish()
        },
        async editTail(data: string) {
            const { revision } = await commitAsCore(async () => {
                const rows = (await current.raw.readConversation(characterId, conversationId))!.value.message
                return { conversations: [{ type: 'replace-range', characterId, conversationId,
                    start: rows.length - 1, deleteCount: 1, messages: [{ ...rows.at(-1)!, data }] }] }
            })
            listenerEdited = true
            status = { ...status, committedRevision: revision }
        },
        /** An output trigger's message after the reply. */
        async appendRow(row: Message) {
            const count = (await current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
            const { revision } = await current.raw.commit({ expectedRevision: (await current.raw.readRoot()).revision,
                conversations: [{ type: 'replace-range', characterId, conversationId, start: count, deleteCount: 0, messages: [row] }] })
            status = { ...status, committedRevision: revision }
        },
        async visibleTail() {
            const source = runtime.getActiveConversationViewportSource()!
            const index = source.snapshot().totalMessages - 1
            await source.ensureRange({ startIndex: index, limit: 1, reason: 'viewport' })
            return source.snapshot().rowAt(index)?.message
        },
        async visibleReply() {
            const row = await this.visibleTail()
            return row?.chatId === 'native-answer' ? row.data : undefined
        },
        async storedReply() {
            return (await current.raw.readConversationWindow({ characterId, conversationId,
                anchorMessageId: 'native-answer', before: 0, after: 0, limit: 1 }))?.value.messages
                .find(row => row.chatId === 'native-answer')?.data
        },
        /** Answers what this page asks a provider by itself, which no send does. */
        stubProvider(content = 'Synthetic page reply') {
            return vi.spyOn(globalThis, 'fetch').mockImplementation(async () => new Response(
                JSON.stringify({ model: 'synthetic-model', done: true, message: { role: 'assistant', content } }) + '\n',
                { status: 200, headers: { 'Content-Type': 'application/json' } }))
        },
        /** Resolves when the page sends the command, or at once when it already did. */
        whenSent(command: string) {
            return new Promise<void>(resolve => {
                if (commands.includes(command)) resolve()
                else sent.set(command, resolve)
            })
        },
        async lastStoredMessage() {
            await runtime.flushPendingDataLocally('native-route-last-message')
            const total = (await current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
            return (await current.raw.readConversationWindow({ characterId, conversationId,
                startIndex: total - 1, limit: 1 }))!.value.messages[0]
        },
    }
}

/** Expects that the app said why it does not send, and that no one was asked for a reply. */
async function expectRefused(h: Awaited<ReturnType<typeof fixture>>, name: string) {
    const { unsupportedReplyMessage } = await import('./nativeRefusalMessage')
    expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: unsupportedReplyMessage(name) })
    expect(h.commands.filter(command => command === 'native_generation_execute')).toEqual([])
    expect(h.runtime.getNativeGenerationGuards()).toEqual([])
}

const invalidIgp = { category: 'invalid', stage: 'output', field: 'igp.chatML', httpStatus: null,
    sdkMessage: 'The IGP prompt must use ChatML after parsing.' } satisfies NativeGenerationFailure

function holdIgp(h: Awaited<ReturnType<typeof fixture>>) {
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
    return async (content: string, speech?: NativeGenerationStatus['speech'], beforeCall?: () => Promise<void>) => {
        await h.finish('igp', true, content, undefined, speech)
        await beforeCall?.()
        call.resolve({ state: 'call', id: '1', call: { kind: 'igpPrimary', messageId: h.status().messageId,
            outputHash: createHash('sha256').update(content).digest('hex') } })
        await vi.waitFor(() => expect(acknowledged).toBe(true))
    }
}

/** What a sandboxed plugin's database calls reach. A setter runs `onWrite` first before it looks at the stored chat. */
async function pluginAccess({ runtime }: Awaited<ReturnType<typeof fixture>>, owner: string, onWrite?: () => Promise<void>) {
    const { createProductionPluginDatabaseAccess } = await import('../plugins/pluginDatabaseAccess')
    const { DBState } = await import('../stores.svelte')
    return createProductionPluginDatabaseAccess({
        owner,
        getLiveRuntime: () => runtime,
        getPersistentRevision: () => runtime.revision,
        commitPersistentUnitIntent: async (...args) => {
            await onWrite?.()
            return runtime.commitPersistentUnitIntent(...args)
        },
        flushPendingData: async reason => {
            if (reason === 'plugin-full-object-write') await onWrite?.()
            await runtime.flushPendingDataLocally(reason)
        },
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
}

/** Resolves with what `find` returns, now or after a later change below the target. */
function whenRendered<T>(target: HTMLElement, find: () => T | undefined): Promise<T> {
    return new Promise(resolve => {
        const settle = () => {
            const found = find()
            if (found === undefined) return
            observer.disconnect()
            resolve(found)
        }
        const observer = new MutationObserver(settle)
        observer.observe(target, { subtree: true, childList: true, attributes: true, characterData: true })
        settle()
    })
}

/** Resolves once the store holds a value that passes. */
function whenStore<T>(store: Readable<T>, passes: (value: T) => boolean): Promise<void> {
    const reached = deferred<void>()
    const stop = store.subscribe(value => { if (passes(value)) reached.resolve() })
    return reached.promise.finally(stop)
}

async function clickContinue(target: HTMLElement) {
    const { language } = await import('../../lang')
    const menu = target.querySelector('.button-icon-send')!.nextElementSibling as HTMLButtonElement
    menu.click()
    const action = await whenRendered(target, () => {
        const item = [...target.querySelectorAll('span')].find(span => span.textContent === language.continueResponse)?.parentElement
        return item && !item.classList.contains('text-textcolor2') ? item : undefined
    })
    action.click()
}

function countedTokenTexts(): string[] {
    return boundary.invoke.mock.calls.flatMap(([command, args]) =>
        command === 'tokenize_batch' && args.request.mode === 'count' ? args.request.texts : [])
}

async function conversationOperations({ current, runtime }: Awaited<ReturnType<typeof fixture>>) {
    const { createSelectedConversationOperations } = await import('../selectedConversationOperations')
    return createSelectedConversationOperations({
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
}

async function openMessageEditor(h: Awaited<ReturnType<typeof fixture>>, popup = false, beforeOpen?: () => void) {
    const index = 4999
    const { current, runtime } = h
    current.database.getDatabase().risunestChatEditPopup = popup
    const { default: Chat } = await import('../../lib/ChatScreens/Chat.svelte')
    const source = runtime.getActiveConversationViewportSource()!
    await source.ensureRange({ startIndex: index, limit: 1, reason: 'viewport' })
    const snapshot = source.snapshot()
    const row = snapshot.rowAt(index)!
    expect(row).toBeDefined()
    const operations = await conversationOperations(h)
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

function stubClaudeProvider(content = 'Synthetic page reply') {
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

async function processEmotionFixture(messageCount = 2) {
    const h = await fixture({ messageCount, emotionImages: [['Happy', 'assets/happy.png'], ['Sad', 'assets/sad.png']] })
    const { CharEmotion } = h.current.stores
    CharEmotion.set({})
    h.options.processEmotions = ['Happy', 'Happy']
    const history = () => get(CharEmotion)[characterId]?.map(([name]) => name)
    return { h, history }
}

/** The calls the native preview tests expect native to write. */
const pageCalls = (): Record<'avatar' | 'image' | 'drawn' | 'input' | 'question' | 'initialize' | 'list', NativeHostCall> =>
    JSON.parse(readFileSync('tests/fixtures/rust-core/native-generation/previews/page-calls.json', 'utf8'))

function previewPort(h: Awaited<ReturnType<typeof fixture>>, first: NativeHostCall,
    next: (answer: NativeHostAnswerPart) => NativeHostCall | NativeGenerationPreviewReply | 'more') {
    const result = deferred<NativeGenerationPreviewReply>()
    let observation = deferred<NativeHostExchange>()
    let following: ReturnType<typeof deferred<NativeHostExchange>> | undefined
    h.options.onPreview = () => result.promise
    h.options.onPreviewClose = () => {
        observation.resolve({ state: 'closed' })
        result.resolve({ stopped: true })
    }
    h.options.onHostExchange = ({ serve, answer }) => {
        if (answer?.opened) {
            following = deferred<NativeHostExchange>()
            return { state: 'idle' }
        }
        if (!answer) return !serve ? observation.promise : following?.promise ?? { state: 'call', id: '1', call: first }
        const reply = next(answer)
        if (reply === 'more') return { state: 'more' }
        const exchange: NativeHostExchange = 'kind' in reply ? { state: 'call', id: String(Number(answer.id) + 1), call: reply } : { state: 'closed' }
        if (!('kind' in reply)) result.resolve(reply)
        if (serve) return exchange
        // The answer of an opened question comes beside the page's next request.
        following!.resolve(exchange)
        return { state: 'idle' }
    }
    return {
        complete: result.resolve,
        detach(id: string) {
            observation.resolve({ state: 'detached', id })
            observation = deferred<NativeHostExchange>()
        },
    }
}

const interruptedText = async (detail: string) =>
    (await import('../../lang')).language.risuNest.nativeGeneration.interrupted.replace('{0}', detail)

describe('ordinary native Send', () => {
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

    it('serves graphmem embeddings on the request host after an idle exchange', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.pageCalls = true
        const watcher = deferred<NativeHostExchange>()
        const answers: NativeHostAnswerPart[] = []
        const extract = vi.fn().mockResolvedValueOnce({ data: new Float32Array([1, 0]) })
            .mockRejectedValueOnce('synthetic failure').mockRejectedValueOnce(new Error('Synthetic model unavailable'))
        transformer.pipeline.mockResolvedValue(extract)
        stubEmbeddingCache()
        let idle = true
        h.options.onHostExchange = ({ preparation, serve, answer }) => {
            expect(preparation).toBe(false)
            if (!serve) return watcher.promise
            if (idle) {
                idle = false
                return { state: 'idle' }
            }
            if (answer) answers.push(answer)
            if (answers.length === 3) return { state: 'closed' }
            return { state: 'call', id: String(answers.length + 1), call: {
                kind: 'embed', model: 'MiniLM', texts: ['synthetic graph memory'], finishOnStop: true,
            } }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(3))
            expect(answers.map(answer => JSON.parse(answer.text)), 'graphmem request host answers').toEqual([
                { ok: true, value: { dimensions: 2, data: 'AACAPwAAAAA=' } },
                { ok: false, message: 'Unknown error occurred' },
                { ok: false, message: 'Synthetic model unavailable' },
            ])
            await h.finish()
            await expect(sending).resolves.toBe(true)
        } finally {
            watcher.resolve({ state: 'closed' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('cancels a graphmem request if the page closed before the host started', async () => {
        const h = await fixture({ messageCount: 2 })
        const watcher = deferred<NativeHostExchange>()
        const answers: NativeHostAnswerPart[] = []
        h.options.pageCalls = true
        h.options.onExecute = () => { window.dispatchEvent(new Event('pagehide')) }
        h.options.onHostExchange = ({ serve, answer, releaseBanUpdates }) => {
            if (releaseBanUpdates) return { state: 'closed' }
            if (!serve) return watcher.promise
            if (!answer) return { state: 'call', id: '1', call: {
                kind: 'embed', model: 'MiniLM', texts: ['synthetic graph memory'], finishOnStop: true,
            } }
            answers.push(answer)
            return { state: 'closed' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await vi.waitFor(() => expect(h.cancelReasons, 'lost graphmem request page').toEqual(['authority']))
            await expect(sending).resolves.toBe(false)
            expect(answers).toEqual([])
            expect(transformer.pipeline).not.toHaveBeenCalled()
        } finally {
            watcher.resolve({ state: 'closed' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('rejects an inherited model key before local inference', async () => {
        const h = await fixture({ messageCount: 2 })
        const { startNativeInferenceHost } = await import('./nativePluginHost')
        const watcher = deferred<NativeHostExchange>()
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (answer) return { state: 'closed' }
            return { state: 'call', id: '1', call: { kind: 'embed', model: 'constructor', texts: ['synthetic query'] } } as unknown as NativeHostExchange
        }
        const host = startNativeInferenceHost(h.ticket, { localEmbedding: true, localSummary: undefined, assertCurrent() {} })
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

    it('serves raw DistilBART batches and bounded failures through Stop without MiniLM', async () => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const inference = deferred<{ summary_text: string }[]>()
        const batches = ['  synthetic first\n', '\nsecond synthetic batch  ']
        const summary = '  synthetic summary\n'
        const error = new Error('Synthetic model unavailable'.repeat(200))
        const summarize = Object.assign(vi.fn().mockRejectedValueOnce(error).mockReturnValueOnce(inference.promise),
            { dispose: async () => {} })
        transformer.pipeline.mockResolvedValue(summarize)
        stubEmbeddingCache()
        h.options.localSummary = true
        h.options.onPreparation = () => prepared.promise
        const answers: unknown[] = []
        h.options.onHostExchange = ({ preparation, serve, answer }) => {
            expect(preparation).toBe(true)
            if (!serve) return watcher.promise
            if (answer) answers.push(JSON.parse(answer.text))
            if (answers.length < batches.length) return { state: 'call', id: String(answers.length + 1),
                call: { kind: 'localSummary', text: batches[answers.length], finishOnStop: true } }
            prepared.resolve()
            return { state: 'closed' }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(summarize).toHaveBeenCalledTimes(2))
            expect(h.reserveRequests[0].host.localDistilBart).toBe(true)
            expect(h.status().dispatch).toBe('none')
            expect(transformer.pipeline).toHaveBeenCalledWith('summarization', 'Xenova/distilbart-cnn-6-6')
            expect(summarize.mock.calls).toEqual(batches.map(text => [text]))
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            inference.resolve([{ summary_text: summary }])
            await vi.waitFor(() => expect(answers).toEqual([
                { ok: false, message: String(error).slice(0, 4096) }, { ok: true, value: summary },
            ]))
            await expect(sending).resolves.toBe(false)
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            controller.abort()
            inference.resolve([{ summary_text: summary }])
            prepared.resolve()
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
        }
    })

    it.each([
        { query: 'a Lua output MiniLM query after dispatch and navigation', continuing: false },
        { query: 'a MiniLM output query during Continue', continuing: true },
    ])('serves $query without changing the reply owner', async ({ continuing }) => {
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
        const sending = h.sendChat({ nativeIntent: 'ordinary', continue: continuing })
        try {
            await h.pending()
            expect(h.reserveRequests[0]).toMatchObject({
                intent: { kind: continuing ? 'continue' : 'ordinary' }, host: { localMiniLM: true, localDistilBart: true },
            })
            if (!continuing) {
                const otherIndex = h.current.database.getDatabase().characters.findIndex(value => value.chaId === other)
                await expect(h.current.characters.changeChar(otherIndex)).resolves.toBe(true)
            }
            output.resolve({ state: 'call', id: '3', call: { kind: 'embed', model: 'MiniLM', texts: ['synthetic output'], finishOnStop: true } })
            await vi.waitFor(() => expect(answers.map(answer => [answer.id, JSON.parse(answer.text)])).toEqual([
                ['3', { ok: true, value: { dimensions: 2, data: 'AACAPwAAAAA=' } }],
            ]))
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.runtime.captureSelectedConversationTarget()?.characterId).toBe(continuing ? characterId : other)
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
            ? { type: 'error', msg: `${language.risuNest.luaRequestError}\n${luaError('request')}` }
            : { type: 'toast', msg: language.risuNest.scriptTimeout }
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: unknown[] = []
        const regexTimeout = { type: 'toast', msg: language.regexScriptTimeout }
        const combined = { type: 'toast', msg: `${language.risuNest.scriptTimeout} ${language.regexScriptTimeout}` }
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.msg === expected.msg || alert.msg === regexTimeout.msg || alert.msg === combined.msg) seen.push({ type: alert.type, msg: alert.msg })
        })
        const rapid = delivery === 'terminal execute response'
        if (delivery !== 'status poll') h.options.luaRequestNotice = luaNotice('request', kind)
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
                expect(polls.at(-1)?.[1]?.after?.luaRequestNotice).toEqual(seenNotice(kind))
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
        const requestNotice = { type: 'error', msg: `${language.risuNest.luaRequestError}\n${luaError('request')}` }
        const outputNotice = kind === 'error'
            ? { type: 'error', msg: `${language.risuNest.luaOutputError}\n${luaError('output')}` }
            : { type: 'toast', msg: language.risuNest.scriptTimeout }
        const alerts = h.current.stores.alertStore
        const dismiss = () => alerts.set({ type: 'none', msg: '' })
        dismiss()
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.msg === requestNotice.msg || alert.msg === outputNotice.msg) seen.push({ type: alert.type, msg: alert.msg })
        })
        const rapid = delivery === 'terminal execute response'
        h.options.luaRequestNotice = luaNotice('request', 'error')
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
                // The poll names what the page has seen without sending the text back.
                expect(polls.at(-1)?.[1]?.after).toMatchObject({ luaRequestNotice: seenNotice('error'), luaOutputNotice: seenNotice(kind) })
                expect(JSON.stringify(polls.at(-1)?.[1])).not.toContain(luaError('request'))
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
        const editOutput = { type: 'error', msg: `${language.risuNest.luaOutputError}\n${luaError('output')}` }
        const onOutput = { type: 'error', msg: `${language.risuNest.luaOutputTriggerError}\n${luaError('outputTrigger')}` }
        const alerts = h.current.stores.alertStore
        const dismiss = () => alerts.set({ type: 'none', msg: '' })
        dismiss()
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => {
            if (alert.msg === editOutput.msg || alert.msg === onOutput.msg) seen.push({ type: alert.type, msg: alert.msg })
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
                luaOutputNotice: seenNotice('error'), luaOutputTriggerNotice: seenNotice('error'),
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

    it('lists every error of a step in its window, also the ones that come while it is open or after it was closed', async () => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const card = { script: 'Synthetic card', message: luaError('card') }
        const module = { script: 'Synthetic module', message: luaError('module') }
        const title = language.risuNest.luaRequestError
        const text = (...errors: string[]) => ({ type: 'error', msg: [title, ...errors].join(errors.length > 1 ? '\n\n' : '\n') })
        const [first, second, third] = [`Synthetic card: ${card.message}`, `Synthetic module: ${module.message}`, luaError('unnamed')]
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            h.publishLuaNotice('request', { errors: [card] })
            await vi.waitFor(() => expect(get(alerts)).toMatchObject(text(first)))
            const { dialog } = get(alerts)
            await h.pending()
            h.publishLuaNotice('request', { errors: [card, module] })
            await vi.waitFor(() => expect(get(alerts)).toMatchObject(text(first, second)))
            expect(get(alerts).dialog).toBe(dialog)
            alerts.set({ type: 'none', msg: '' })
            expect(alerts.hasDialogs()).toBe(false)
            await h.pending()
            h.publishLuaNotice('request', { errors: [card, module, { message: luaError('unnamed') }], more: true })
            await vi.waitFor(() => expect(get(alerts)).toMatchObject(text(third, language.risuNest.moreScriptErrors)))
            await h.finish()
            await expect(sending).resolves.toBe(true)
            alerts.set({ type: 'none', msg: '' })
            expect(alerts.hasDialogs()).toBe(false)
        } finally {
            alerts.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('adopts a restored native ticket without replaying its notices or following its reply', async () => {
        const h = await fixture({ messageCount: 2 })
        await enableImageView(h)
        h.options.onEmotion = async () => ({ image: { prompt: 'sky', negative: 'fog' } })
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
                luaRequestNotice: seenNotice('error'), luaOutputNotice: seenNotice('error'), luaOutputTriggerNotice: seenNotice('error'),
                regexTimeoutNotice: true,
            })
            await h.finish(false, true, 'Synthetic native reply', { kind: 'continue', usedContinueTokens: 8, unfinished: true })
            await expectGenerationReleased(h)
            expect(await h.storedReply()).toBe('Synthetic native reply')
            expect(h.reserveRequests).toEqual([])
            expect(h.commands).not.toContain('native_generation_emotion')
            expect(h.commands).not.toContain('native_image_start')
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
            await expectGenerationReleased(h)
            expect(atProof).toEqual([first, last])
            expect(await h.storedReply()).toBe('Synthetic partial reply')
            expect(h.reserveRequests).toEqual([])
        } finally {
            if (h.status().phase === 'running') {
                await h.finish(true, false)
                await expectGenerationReleased(h)
            }
            unsubscribe()
            alerts.set({ type: 'none', msg: '' })
        }
    })

    it.each([false, true])('adopts listener edits and the first choice before plugin reads (restored=%s)', async restored => {
        const h = await fixture({ messageCount: 2 })
        Object.assign(h.database, { aiModel: 'gpt-5.5', useStreaming: false, genTime: 3, ttsAutoSpeech: true, notification: true })
        const log: string[] = []
        await stubSpeech(h, log)
        const { handoffNativePluginHost } = await import('./nativePluginHost')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const { loadedStore } = h.current.stores
        const loaded = get(loadedStore)
        const handler = async (text: string) => {
            log.push('edit ' + text)
            return text + (text === 'A' ? (await h.visibleTail())?.data : await h.visibleReply())
        }
        const answers: NativeHostAnswerPart[] = []
        const controller = new AbortController()
        let handedOff = !restored
        h.options.onHostExchange = async ({ serve, answer }) => {
            if (!handedOff) {
                handedOff = true
                return { state: 'idle' }
            }
            if (!serve) return new Promise<never>(() => {})
            if (answer) answers.push(answer)
            if (!answer) {
                await h.visibleTail()
                await h.editTail('!')
                return { state: 'call', id: '1', call: { kind: 'script', mode: 'editoutput', text: 'A', listenerCommitted: true } }
            }
            if (answers.length === 1) {
                await h.finish('checkpoint', true, 'A!')
                return { state: 'call', id: '2', call: { kind: 'script', mode: 'editoutput', text: 'B', processedChoice: 'A!' } }
            }
            if (answers.length === 2) {
                await h.editTail('revised')
                return { state: 'call', id: '3', call: { kind: 'script', mode: 'editoutput', text: 'C', processedChoice: 'BA!', listenerCommitted: true } }
            }
            return { state: 'closed' }
        }
        api.addRisuScriptHandler('editoutput', handler)
        let sending: Promise<unknown> | undefined
        try {
            if (restored) {
                await h.restoreRunningTicketWithLuaNotices()
                await h.pending()
                expect(await h.current.characters.changeChar(0)).toBe(true)
                await h.runtime.flushPendingDataLocally('restored-character-activation')
                expect(h.cancelReasons).toEqual([])
                loadedStore.set(true)
                await handoffNativePluginHost(h.ticket, controller.signal)
            } else {
                sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
                await vi.waitFor(() => expect(answers).toHaveLength(3))
            }
            const choices = ['A!', 'BA!', 'Crevised']
            expect(answers.map(answer => JSON.parse(answer.text))).toEqual(choices.map(value => ({ ok: true, value })))
            await h.finish(false, true, 'revised', undefined, choices.map(text => ({ text, streamed: false })))
            if (sending) await expect(sending).resolves.toBe(true)
            await expectGenerationReleased(h)
            // A restored page announces the reply after its release, with modules it loads for that.
            await h.whenSent('desktop_notify')
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body)).toEqual(['revised'])
            expect(log).toEqual(restored ? ['edit A', 'edit B', 'edit C']
                : ['edit A', 'speak A!', 'edit B', 'speak BA!', 'edit C', 'speak Crevised'])
        } finally {
            controller.abort()
            loadedStore.set(loaded)
            api.removeRisuScriptHandler('editoutput', handler)
            if (h.status().phase === 'running') await h.finish(false, false)
            await sending?.catch(() => {})
        }
    })

    it('tells the view that a reply was streamed which is done before its stream can be read', async () => {
        const h = await fixture()
        h.options.onStream = () => new Promise(() => {})
        h.options.onIssued = () => h.finish()
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(h.commands).not.toContain('native_generation_stream')
        const { isStreamedReply } = await import('./nativeLiveReply.svelte')
        expect(isStreamedReply(characterId, conversationId, 'native-answer')).toBe(true)
    })

    it('resumes the visible preview from the last applied cursor and keeps it until the reply projects', async () => {
        const { h, history } = await processEmotionFixture()
        h.options.processEmotions = undefined
        const releaseImages = deferred<void>()
        const { acknowledgeNativeLiveReply, getNativeLiveReply, watchNativeLiveReplyTarget } = await import('./nativeLiveReply.svelte')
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
        const takingOver = deferred<void>()
        h.options.onProof = () => takingOver.promise
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            // The text arrives while the page still takes over what the send stored before its request.
            const first = await read(0)
            first.resolve({ sequence: '1', keep: 0, append: 'A😀', closed: false })
            await new Promise(resolve => setTimeout(resolve, 20))
            expect(preview()).toMatchObject({ sequence: '0', messageId: 'native-answer', mode: 'balanced', deferDisplay: true })
            h.database.streamingDeferDisplayProcessing = false
            expect(h.current.selected().chats[0].isStreaming).not.toBe(true)
            expect(await h.storedReply()).toBeUndefined()
            expect(getNativeLiveReply('other-character', conversationId)).toBeUndefined()
            const firstAppliedAt = Date.now()
            h.options.onProof = undefined
            takingOver.resolve()
            await h.pending()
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
            const readingImages = deferred<void>()
            vi.spyOn(h.runtime.store, 'readCharacter').mockImplementationOnce(async id => {
                readingImages.resolve()
                await releaseImages.promise
                return h.current.raw.readCharacter(id)
            })
            const streamEmotions = { count: 1, names: ['Sad'] }
            second.resolve({ sequence: '2', keep: 3, append: ' stale', closed: false, streamEmotions })
            await readingImages.promise
            show('hidden')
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
            releaseImages.resolve()
            const rejected = await read(2, '1')
            expect(history()).toBeUndefined()
            // A lost answer can advance native's delivered sequence. Retry the last applied cursor.
            rejected.reject(new Error('Synthetic lost stream reply'))
            const reset = await read(3, '1')
            reset.resolve({ sequence: '3', keep: 0, append: '', closed: false, streamEmotions })
            await display('3', '')
            expect(history()).toEqual(['Sad'])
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
            expect(h.cancelReasons).toEqual([])
        } finally {
            takingOver.resolve()
            releaseImages.resolve()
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
        { name: 'native, windowed selection', complete: false, historyLimit: false, nativeReply: true, triesNative: true },
        { name: 'native, complete selection', complete: true, historyLimit: false, nativeReply: true, triesNative: true },
        { name: 'native, bounded HypaV3 selection', complete: false, historyLimit: false, nativeReply: true, triesNative: true, summary: true },
        { name: 'refusal with the history option off', complete: false, historyLimit: false, nativeReply: false, triesNative: true },
        { name: 'native with the history option on', complete: false, historyLimit: true, nativeReply: true, triesNative: true },
        { name: 'refusal with the history option on', complete: false, historyLimit: true, nativeReply: false, triesNative: true },
        { name: 'native, direct Claude', complete: false, historyLimit: true, nativeReply: true, triesNative: true, claude: true },
        { name: 'native, OpenAI-compatible Custom API', complete: false, historyLimit: false, nativeReply: true, triesNative: true, openAi: true },
        { name: 'native, supported binding with different root mirrors', complete: false, historyLimit: true, nativeReply: true, triesNative: true, boundFormat: 'openai' },
        { name: 'native, Anthropic Messages Custom API binding', complete: false, historyLimit: true, nativeReply: true, triesNative: true, boundFormat: 'anthropic' },
        { name: 'native, Mistral Custom API binding', complete: false, historyLimit: true, nativeReply: true, triesNative: true, boundFormat: 'mistral' },
    ])('stores the user row and reply from the screen Send button ($name)', async ({ complete, historyLimit, nativeReply, triesNative, openAi, claude, boundFormat, summary }) => {
        const messageCount = 96
        const h = await fixture({ messageCount, hypaV3: summary, hypaV3Summary: summary })
        let bound: string | undefined
        if (claude) h.database.aiModel = 'claude-sonnet-4-6'
        if (openAi) {
            h.database.aiModel = 'reverse_proxy'
            h.database.customAPIFormat = LLMFormat.OpenAICompatible
        }
        if (boundFormat) {
            const selected = h.database.botPresets[h.database.botPresetsId]
            bound = await h.current.database.addPresetFrom(selected.id, preset => {
                preset.aiModel = 'reverse_proxy'
                preset.customAPIFormat = boundFormat === 'anthropic' ? LLMFormat.Anthropic
                    : boundFormat === 'openai' ? LLMFormat.OpenAICompatible
                    : LLMFormat.Mistral
                preset.forceReplaceUrl = 'https://synthetic-openai.invalid/v1/chat/completions'
                preset.customProxyRequestModel = 'synthetic-model'
            })
            h.database.aiModel = 'gpt4o'
            h.current.selected().chats[0].promptPresetId = bound
            expect(h.current.database.getEffectivePresetId()).toBe(selected.id)
            h.database.usePlainFetch = true
        }
        const device = await import('../storage/deviceSettings')
        const { isMetadataOnlySelectedConversation } = await import('../storage/selectedConversationLifecycle')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: historyLimit, generationHistoryLimitMultiplier: 1.5 })
        h.options.unsupported = nativeReply ? '' : historyLimit ? 'memory' : 'fallbackModels'
        const provider = claude ? stubClaudeProvider() : boundFormat === 'anthropic'
            ? vi.spyOn(globalThis, 'fetch').mockResolvedValue(Response.json({ content: [{ type: 'text', text: 'Synthetic page reply' }] }))
            : boundFormat
            ? vi.spyOn(globalThis, 'fetch').mockImplementation(async () => Response.json({
                choices: [{ message: { role: 'assistant', content: 'Synthetic page reply' } }],
            })) : h.stubProvider()
        const selectedChat = () => h.current.selected().chats[0]
        const target = h.runtime.captureSelectedConversationTarget()!
        const completeLease = complete ? await h.runtime.acquireCompleteConversation('test-complete-selection', target) : null
        h.current.completeLeases.mockClear()
        h.current.fullReads.length = 0
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { doingChat, isNativeSendReserved } = await import('./generationState')
        const screen = document.createElement('div')
        document.body.append(screen)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target: screen })
        let windowedAtReserve: boolean | undefined
        let markedAtReserve: boolean | undefined
        h.options.onReserve = () => {
            windowedAtReserve = isMetadataOnlySelectedConversation(selectedChat())
            markedAtReserve = isNativeSendReserved(characterId, conversationId)
        }
        try {
            expect(isMetadataOnlySelectedConversation(selectedChat())).toBe(!complete)
            const input = screen.querySelector<HTMLTextAreaElement>('textarea.input-text')!
            const question = input.value = 'Synthetic screen question'
            input.dispatchEvent(new Event('input', { bubbles: true }))
            await h.current.svelte.tick()
            screen.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
            if (nativeReply) {
                await h.pending()
                const stored = await h.current.raw.readConversationWindow({ characterId, conversationId,
                    startIndex: messageCount, limit: 1 })
                expect(stored?.value.messages[0]).toMatchObject({ role: 'user', data: question })
                await h.finish()
            } else await vi.waitFor(() => expect(h.reserveRequests).toHaveLength(1))
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            if (!nativeReply) await expectRefused(h, h.options.unsupported)
            expect(h.reserveRequests.map(request => request.intent)).toEqual(triesNative ? [{ kind: 'ordinary' }] : [])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(nativeReply ? 1 : 0)
            expect(provider).not.toHaveBeenCalled()
            expect(h.reserveRequests.map(request => request.historyWindow)).toEqual(triesNative ? [historyLimit ? { multiplier: 1.5 } : undefined] : [])
            expect(windowedAtReserve).toBe(triesNative ? !complete : undefined)
            // The write of a display rule waits from here on, before a ticket guards the chat.
            expect(markedAtReserve).toBe(true)
            expect(isNativeSendReserved(characterId, conversationId)).toBe(false)
            if (triesNative) expect(h.reserveRequests[0].host.summaryAwareTotal).toBe(summary ? messageCount + 1 : undefined)
            if (bound && triesNative) expect(h.reserveRequests[0].effectivePresetId).toBe(bound)
            if (!complete) {
                expect(isMetadataOnlySelectedConversation(selectedChat())).toBe(true)
                expect(h.current.fullReads).toEqual([])
            }
            const stored = await h.current.raw.readConversationWindow({ characterId, conversationId,
                startIndex: messageCount, limit: 3 })
            expect(stored?.value.messages).toMatchObject([
                { role: 'user', data: question }, ...nativeReply ? [{ role: 'char', data: 'Synthetic native reply' }] : [],
            ])
        } finally {
            if (get(doingChat)) screen.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')?.click()
            completeLease?.release()
        }
    }, 15_000)
    it.each(['chat output listener', 'history-dependent bias', 'history-dependent depth prompt', 'explicit window'] as const)(
        'omits the HypaV3 summary count when using %s', async reason => {
            const h = await fixture({ messageCount: 6, hypaV3: true, hypaV3Summary: true })
            if (reason === 'history-dependent depth prompt') {
                // A direct edit of the selected character saves through its complete conversation.
                const lease = await h.runtime.acquireCompleteConversation('test-depth-prompt')
                try {
                    h.current.selected().depth_prompt = { depth: 1, prompt: '{{history}}' }
                    await h.runtime.flushPendingDataLocally('test-depth-prompt')
                } finally { lease.release() }
                const { getSelectedBoundedGenerationFallbackReason } = await import('./index.svelte')
                expect(getSelectedBoundedGenerationFallbackReason()).toBeNull()
            }
            if (reason === 'chat output listener') await observeChatOutput('current')
            if (reason === 'history-dependent bias') h.database.bias = [['{{previoususerchat}}', 1]]
            const device = await import('../storage/deviceSettings')
            device.updateDeviceSettings({ generationHistoryLimitEnabled: reason === 'explicit window' })
            const sending = h.sendChat({ nativeIntent: 'ordinary', historyLimit: true })
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.reserveRequests[0].host.summaryAwareTotal).toBeUndefined()
        },
    )
    it('refuses the screen message editor while the native Send its button started runs, then saves the draft', async () => {
        const h = await fixture({ realChat: true })
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const generation = await import('./generationState')
        const { language } = await import('../../lang')
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        try {
            const input = await vi.waitFor(() => {
                const element = target.querySelector<HTMLTextAreaElement>('textarea.input-text')
                expect(element).not.toBeNull()
                return element!
            })
            input.value = 'Synthetic screen Send question'
            input.dispatchEvent(new Event('input', { bubbles: true }))
            await h.current.svelte.tick()
            target.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
            await vi.waitFor(() => expect(h.executionFinished()).toBe(true), { timeout: 10_000 })
            await h.pending()
            const row = await vi.waitFor(() => {
                const element = target.querySelector<HTMLElement>('[data-chat-id="interaction-4999"]')
                expect(element).not.toBeNull()
                return element!
            })
            const edit = () => row.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
            edit()
            const editor = await vi.waitFor(() => {
                const element = row.querySelector<HTMLTextAreaElement>('textarea')
                expect(element).not.toBeNull()
                return element!
            })
            editor.value = 'Edited after the screen Send action'
            editor.dispatchEvent(new Event('input', { bubbles: true }))
            edit()
            await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.navigationBlockedWhileGenerating }))
            expect(editor.value).toBe('Edited after the screen Send action')
            await h.runtime.flushPendingDataLocally('refused-screen-editor-save')
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
            expect(h.cancelReasons).toEqual([])
            await h.finish()
            await vi.waitFor(() => expect(get(generation.doingChat)).toBe(false), { timeout: 10_000 })
            expect(await h.storedReply()).toBe('Synthetic native reply')
            edit()
            await vi.waitFor(() => expect(editor.isConnected).toBe(false))
            await h.runtime.flushPendingDataLocally('screen-editor-save')
            expect(await storedEditedRow(h)).toBe('Edited after the screen Send action')
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await vi.waitFor(() => expect(get(generation.doingChat)).toBe(false))
        }
    }, 30_000)

    it.each([false, true])('refuses to save an older message while a native Send runs, then saves the kept draft (popup=%s)', async popup => {
        const h = await fixture({ realChat: true })
        h.database.risunestChatEditPopup = popup
        await h.runtime.flushPendingDataLocally('editor-mode')
        const { language } = await import('../../lang')
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            const editor = await openMessageEditor(h, popup)
            editor.input('Edited through the native Save action')
            editor.save()
            await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.navigationBlockedWhileGenerating }))
            await h.runtime.flushPendingDataLocally('refused-editor-save')
            expect(h.cancelReasons).toEqual([])
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
            expect(editor.target.querySelector('textarea')?.value).toBe('Edited through the native Save action')
            await h.finish()
            await expect(sending).resolves.toBe(true)
            editor.save()
            await vi.waitFor(async () => {
                await h.runtime.flushPendingDataLocally('editor-save')
                expect(await storedEditedRow(h)).toBe('Edited through the native Save action')
            })
            expect(await h.storedReply()).toBe('Synthetic native reply')
            expect(h.runtime.getSelectedConversationMode()).toBe('windowed')
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([false, true])('keeps a newer draft when real storage acquisition resumes after more typing (popup=%s)', async popup => {
        const h = await fixture({ realChat: true })
        h.database.risunestChatEditPopup = popup
        await h.runtime.flushPendingDataLocally('editor-mode')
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
        expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
        await h.current.svelte.tick()
        editor.save()
        await vi.waitFor(async () => {
            await h.runtime.flushPendingDataLocally('newer-editor-draft')
            expect(await storedEditedRow(h)).toBe('Newer draft stays open')
        })
    })

    it.each(['generation', 'reroll'] as const)('refuses Save when a %s starts during real storage acquisition', async started => {
        const h = await fixture({ realChat: true })
        const acquisition = holdEditorRevision(h)
        const editor = await openMessageEditor(h, false, acquisition.hold)
        const { activeRerollConversations } = await import('../durableReroll')
        const { reserveGeneration } = await import('./generationState')
        const { language } = await import('../../lang')
        let reservation: ReturnType<typeof reserveGeneration> = null
        editor.input('Retained draft after generation starts')
        try {
            editor.save()
            await acquisition.entered
            if (started === 'generation') reservation = reserveGeneration()
            else activeRerollConversations.set([conversationId])
            acquisition.resume()
            await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.navigationBlockedWhileGenerating }))
            expect(editor.target.querySelector('textarea')?.value).toBe('Retained draft after generation starts')
            await h.runtime.flushPendingDataLocally('refused-editor-save')
            expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
        } finally {
            activeRerollConversations.set([])
            reservation?.release()
            acquisition.resume()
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

    it('rejects a retained editor after selection changes away from its owner', async () => {
        const h = await fixture({ realChat: true, extraCharacters: [{ characterId: 'other-editor-owner', conversationId: 'other-editor-chat' }] })
        const editor = await openMessageEditor(h)
        editor.input('Draft for the original owner')
        await h.current.characters.changeChar(1)
        editor.save()
        const { language } = await import('../../lang')
        await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.chatMessageActionFailed }))
        expect(editor.target.querySelector('textarea')?.value).toBe('Draft for the original owner')
        expect(await storedEditedRow(h)).toBe('Synthetic interaction row 4999')
    })

    it.each(['windowed', 'complete'] as const)('sends from malformed legacy history and leaves its rows as they are (%s)', async mode => {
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
        // The change index of the native store: the preparation changes only counts of the library.
        changeLeases(h.runtime.store, lease =>
            Object.assign(lease, { readWorkingSetChangePage: async () => [{ kind: 'root', key1: '', key2: '' }] }))
        const complete = mode === 'complete' ? await h.runtime.acquireCompleteConversation('legacy-history') : undefined
        try {
            expect(h.runtime.getSelectedConversationMode()).toBe(mode)
            const source = h.runtime.getActiveConversationViewportSource()!
            if (mode === 'windowed') {
                await source.ensureRange({ startIndex: malformed.length + 2, limit: 1, reason: 'viewport' })
                await source.ensureRange({ startIndex: 0, limit: legacyRows.length, reason: 'viewport' })
            }
            h.options.triggerStop = true
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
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

    it.each(['base', 'override', 'fallback'])('serves the bound custom provider without any registered hooks (%s)', async selection => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const selectedPreset = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selectedPreset.id, preset => {
            preset.aiModel = selection === 'base' ? 'custom' : 'ollama-hosted'
            if (selection === 'fallback') {
                preset.fallbackModels = { memory: [], emotion: [], translate: [], otherAx: [], model: ['gpt4o', 'custom'] }
            }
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
                expect(plugins.provider).toEqual({ name: 'missing', registered: false })
            } else if (selection === 'fallback') {
                expect(plugins.fallbackProviders).toEqual([{ name: 'missing', registered: false }])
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

    it('shows the experimental HypaV3 queue through similarity search and ignores late progress after Stop', async () => {
        const h = await fixture({ messageCount: 2 })
        const { hypaV3ProgressStore } = await import('../stores.svelte')
        const ready = deferred<Channel<NativeHypaProgress>>()
        const release = deferred<void>()
        h.options.onPreparation = progress => { ready.resolve(progress); return release.promise }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            const progress = await ready.promise
            progress.onmessage({ summary: 2 })
            expect(get(hypaV3ProgressStore)).toEqual({ open: true, miniMsg: '2', msg: '[HypaV3] Summarizing...', subMsg: '2 queued' })
            progress.onmessage({ summary: 0 })
            expect(get(hypaV3ProgressStore)).toMatchObject({ open: true, miniMsg: '0', subMsg: '0 queued' })
            progress.onmessage({ similarity: 1 })
            expect(get(hypaV3ProgressStore)).toEqual({ open: true, miniMsg: '1', msg: '[HypaV3] Similarity searching...', subMsg: '1 queued' })
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            expect(get(hypaV3ProgressStore).open).toBe(false)
            progress.onmessage({ similarity: 0 })
            expect(get(hypaV3ProgressStore).open).toBe(false)
            release.resolve()
            await expect(sending).resolves.toBe(false)
        } finally {
            controller.abort()
            release.resolve()
            await sending.catch(() => {})
        }
    })

    it.each(['persona prompt', 'persona selection'] as const)('stores an edit of %s that the output uses beside the running send', async effect => {
        const h = await fixture({ messageCount: 2 })
        const personas = h.current.database.getDatabase().personas
        if (effect === 'persona selection') {
            personas.push({ ...personas[0], id: 'synthetic-second-persona', name: 'Synthetic second persona' })
            h.runtime.markPersistentDataDirty(1)
            await h.runtime.flushPendingDataLocally('synthetic-second-persona')
        }
        h.options.recordKeys = h.options.outputRecordKeys = [JSON.stringify(['persona', personas[0].id, 'personaPrompt'])]
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        try {
            const database = h.current.database.getDatabase()
            expect(database.statics.messages).toBe(73)
            database.statics = { ...database.statics, messages: 74 }
            h.runtime.markPersistentDataDirty(1)
            await h.runtime.flushPendingDataLocally('edit-preparation-only-statics')
            expect((await h.current.raw.readRoot()).value.statics.messages).toBe(74)
            expect(h.cancelReasons).toEqual([])

            if (effect === 'persona prompt') database.personas[0].personaPrompt = 'Synthetic page persona prompt'
            else database.selectedPersona = 1
            h.runtime.markPersistentDataDirty(1)
            await h.runtime.flushPendingDataLocally('edit-output-persona')
            const root = (await h.current.raw.readRoot()).value
            if (effect === 'persona prompt') expect(root.personas[0].personaPrompt).toBe('Synthetic page persona prompt')
            else expect(root.selectedPersona).toBe('synthetic-second-persona')
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.cancelReasons).toEqual([])
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            if (h.status().phase === 'running') await h.finish(false, false)
            await sending
        }
    })

    it('ignores delayed HypaV3 queue updates and closure from the send that requested a resend', async () => {
        const h = await fixture({ messageCount: 2 })
        const { hypaV3ProgressStore } = await import('../stores.svelte')
        let previous: ((update: NativeHypaProgress) => void) | undefined
        const visible = () => {
            const { open, miniMsg } = get(hypaV3ProgressStore)
            return open ? miniMsg : null
        }
        const shown: (string | null)[] = []
        h.options.onPreparation = async progress => {
            if (!previous) {
                previous = progress.onmessage
                progress.onmessage({ summary: 1 })
                shown.push(visible())
                return
            }
            shown.push(visible())
            progress.onmessage({ similarity: 1 })
            previous({ similarity: 0 })
            shown.push(visible())
            previous(null)
            shown.push(visible())
            progress.onmessage({ similarity: 0 })
            progress.onmessage(null)
            shown.push(visible())
        }
        h.options.onIssued = () => h.reserveRequests.length === 1
            ? h.finish(false, true, 'First.', undefined, undefined, true)
            : h.finish()
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(shown).toEqual(['1', null, '1', '1', null])
        expect(visible()).toBeNull()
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

    it.each([false, true])('waits for the output checkpoint before starting an image (stop=%s)', async stop => {
        const h = await fixture({ messageCount: 1 })
        Object.assign(h.database, { useStreaming: false, sdProvider: 'stability' })
        vi.stubGlobal('__TAURI_INTERNALS__', { transformCallback: () => 1 })
        const request = deferred<NativeHostExchange>()
        const first = deferred<'proof' | 'image'>()
        const release = deferred<void>()
        const starts: number[] = []
        const answers: unknown[] = []
        h.options.pageCalls = true
        h.options.holdCancellation = stop
        h.options.onImage = async () => {
            starts.push(h.runtime.revision)
            first.resolve('image')
            return { done: { outcome: { returned: false }, alerts: [], emotion: null } }
        }
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return request.promise
            answers.push(JSON.parse(answer.text))
            return { state: 'closed' }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            // Deliver the image before the outstanding status read wakes for the checkpoint.
            const raw = 'Look <ImgGen="rain">'
            await h.finish('checkpoint', true, raw)
            const revision = h.status().committedRevision
            expect(h.runtime.revision).not.toBe(revision)
            h.options.onProof = () => {
                h.options.onProof = undefined
                first.resolve('proof')
                return release.promise
            }
            const { startNativePluginHost } = await import('./nativePluginHost')
            const host = startNativePluginHost(h.ticket)
            request.resolve({ state: 'call', id: '1', call: { kind: 'image', prompt: 'rain', negative: '', v2: true, character: { chaId: characterId } } })
            await expect(first.promise).resolves.toBe('proof')
            expect(starts).toEqual([])
            if (stop) {
                h.options.rejectCancellations = 1
                controller.abort()
                await vi.waitFor(() => expect(h.cancelReasons, 'Stop did not reach the image owner').toEqual(['user']))
            }
            release.resolve()
            await expect(host.finished).resolves.toBeUndefined()
            expect(starts).toEqual(stop ? [] : [revision])
            expect(answers).toEqual(stop ? [] : [{ ok: true, value: 'null' }])
            if (stop) h.releaseCancellation()
            else await h.finish(false, true, 'Look ')
            await expect(sending).resolves.toBe(!stop)
            expect(await h.storedReply()).toBe(stop ? raw : 'Look ')
            expect(h.cancelReasons).toEqual(stop ? ['user'] : [])
        } finally {
            release.resolve()
            h.options.holdCancellation = false
            controller.abort()
            h.releaseCancellation()
            if (h.status().phase === 'running') await h.finish('interrupted', false)
            await sending.catch(() => {})
        }
    })

    it.each(['refresh', 'terminal'] as const)('adopts a buffered output trigger checkpoint while its question is open (%s)', async outcome => {
        const h = await fixture({ messageCount: 1 })
        Object.assign(h.database, { useStreaming: false, ttsAutoSpeech: true })
        const log: string[] = []
        await stubSpeech(h, log)
        await observeChatOutput('current', event => { log.push(`listener ${event.chat.message[event.messageIndex].data}`) })
        const { alertStore } = h.current.stores
        const question = deferred<NativeHostExchange>()
        const release = deferred<void>()
        const answers: string[] = []
        h.options.pageCalls = true
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return question.promise
            answers.push(JSON.parse(answer.text).value)
            return { state: 'closed' }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            let reading = false
            if (outcome === 'refresh') {
                // An earlier listener saved the first choice under the same checkpoint number.
                await h.publishCheckpoint('First choice')
                await h.pending()
                expect(await h.visibleReply()).toBe('First choice')
            } else {
                h.options.onProof = async () => {
                    h.options.onProof = undefined
                    reading = true
                    await release.promise
                }
            }
            await h.publishCheckpoint('Parsed reply')
            question.resolve({ state: 'call', id: '1', call: { kind: 'dialog', type: 'input', msg: 'Change reply?' } })
            await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: 'Change reply?' }))
            if (outcome === 'refresh') {
                await h.pending()
                expect(await h.visibleReply()).toBe('Parsed reply')
            } else {
                // The command sees completion between the status wakeup and the proof snapshot.
                await vi.waitFor(() => expect(reading).toBe(true))
            }
            expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ ticket: h.ticket, state: 'holding' }])
            expect(log).toEqual([])
            alertStore.set({ type: 'none', msg: 'Final reply' })
            await vi.waitFor(() => expect(answers).toEqual(['Final reply']))
            await h.finish(false, true, 'Final reply', undefined, [{ text: 'Parsed reply', streamed: false }])
            release.resolve()
            await expect(sending).resolves.toBe(true)
            expect(await h.visibleReply()).toBe('Final reply')
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message.map(row => row.data))
                .toEqual(['Synthetic interaction row 0', 'Final reply'])
            expect(log).toEqual(['speak Parsed reply', 'listener Final reply'])
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        } finally {
            release.resolve()
            controller.abort()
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
        let lostReleases = reason === 'update failure' ? 3 : 0
        h.options.finishLocalEmbeddingOnStop = true
        h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = request => {
            if (request.releaseBanUpdates) {
                if (lostReleases-- > 0) throw new Error('Synthetic lost release')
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
            await vi.waitFor(() => expect(released, 'release live ban updates').toEqual([h.ticket]), { timeout: 5_000 })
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

    it.each([false, true])('keeps script bans active while a fallback runs afterRequest after a rejected stream (edited during preparation=%s)', async edited => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = true
        h.database.fallbackModels = { ...h.database.fallbackModels, model: ['gpt4o', 'cohere-command-r'] }
        h.database.banCharacterset = ['Hang']
        h.options.banCharacterset = ['Hang']
        const updates: string[][] = []
        if (edited) h.options.onPreparation = async () => {
            h.database.banCharacterset = ['Hani']
            await h.current.svelte.tick()
        }
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const resume = deferred<void>()
        const received: unknown[] = []
        const replacer = async (text: OpenAIChat[]) => {
            received.push(text)
            await resume.promise
            return text
        }
        api.addRisuReplacer('afterRequest', replacer)
        h.options.onHostExchange = ({ serve, answer, banCharacterset }) => {
            if (banCharacterset) {
                updates.push(banCharacterset)
                return { state: 'idle' }
            }
            if (!serve) return new Promise(() => {})
            if (answer) return { state: 'closed' }
            return { state: 'call', id: '1', call: { kind: 'replacerAfterRequest', mode: 'model', text: 'buffered reply' } }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            await vi.waitFor(() => expect(received).toEqual(['buffered reply']))
            expect(updates).toEqual(edited ? [['Hani']] : [])
            expect(h.cancelReasons).toEqual([])
            h.current.database.getDatabase().banCharacterset = edited ? ['Hang'] : []
            await h.current.svelte.tick()
            expect(h.cancelReasons).toEqual(['user'])
            resume.resolve()
            await expect(sending).resolves.toBe(false)
            expect(await h.storedReply()).toBeUndefined()
        } finally {
            controller.abort()
            resume.resolve()
            api.removeRisuReplacer('afterRequest', replacer)
            await sending.catch(() => {})
        }
    })

    it('skips execution when the reserved ban list already differs and the clear is rejected', async () => {
        const h = await fixture({ messageCount: 2 })
        const { PersistentMutationFencedError } = await import('../storage/saveCoordinator')
        h.database.banCharacterset = []
        h.options.banCharacterset = ['Hang']
        h.options.cancelBeforeExecution = true
        const updates: string[][] = []
        h.options.onHostExchange = ({ banCharacterset }) => {
            updates.push(banCharacterset!)
            return { state: 'closed' }
        }
        const controller = new AbortController()
        h.options.onExecute = () => controller.abort()
        await expect(h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })).rejects.toBeInstanceOf(PersistentMutationFencedError)
        expect(updates).toEqual([[]])
        expect(h.commands).not.toContain('native_generation_execute')
        expect(h.cancelReasons).toEqual(['authority'])
    })

    it('keeps Stop available when a ban changes after reply acceptance', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.banCharacterset = ['Hang']
        h.options.banCharacterset = ['Hang']
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            h.options.replyAccepted = true
            h.current.database.getDatabase().banCharacterset = []
            await h.current.svelte.tick()
            expect(h.cancelReasons).toEqual(['user'])
            expect(h.status().phase).toBe('running')
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user', 'user']))
            expect(h.status().phase).toBe('cancelled')
            await expect(sending).resolves.toBe(false)
        } finally {
            controller.abort()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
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

    it.each(['statics', 'persona prompt', 'persona selection'] as const)('stores a write to the effects of a native send (%s) during its preparation, and the send goes on', async (effect) => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        // The reservation names a record unit as an effect of the send, and a persona prompt depends on the selection too.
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
            await h.runtime.flushPendingDataLocally('synthetic-effect-write')
            const root = (await h.current.raw.readRoot()).value
            if (effect === 'statics') expect(root.statics.messages).toBe(5)
            else if (effect === 'persona prompt') expect(root.personas[0].personaPrompt).toBe('Synthetic page persona prompt')
            else expect(root.selectedPersona).toBe('synthetic-second-persona')
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await Promise.race([h.pending(), sending])
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(h.cancelReasons).toEqual([])
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBe('Synthetic native reply')
        const root = (await h.current.raw.readRoot()).value
        if (effect === 'persona prompt') expect(root.personas[0].personaPrompt).toBe('Synthetic page persona prompt')
        if (effect === 'persona selection') expect(root.selectedPersona).toBe('synthetic-second-persona')
    })

    it.each([
        ['thrown', 'Synthetic handler failure.'], ['result', null], ['lost', 'Plugin sandbox terminated'], ['limit', null], ['request-limit', null],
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
            const message = sdkMessage ?? (field === 'result' ? language.risuNest.plugins.generationTextResult
                : field === 'request-limit' ? language.errors.requestTooLarge.replace('{0}', '45') : language.risuNest.plugins.generationTooLarge)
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
            expect((outcome as Error).message).toBe(language.risuNest.nativeGeneration.unsupported.replace('{0}', 'CBS'))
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
        const h = await fixture({ messageCount: 1 })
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
                const session = h.runtime.getActiveConversationSession()!
                session.edit(session.locate(0), { ...h.current.selected().chats[0].message[0], data: 'Edited during choice processing' })
                const saved = h.runtime.flushPendingDataLocally('choice-editor-save')
                // Only the adoption that is open right now delays the save.
                if (outcome === 'save-speech') await saved
                resume.resolve()
                await saved
                await entered.promise
                await vi.waitFor(() => expect(answers).toHaveLength(2))
                expect(answers).toEqual([{ ok: true, value: 'A!' }, { ok: true, value: 'BA!' }])
                await h.finish(false, true, 'A!', undefined, [{ text: 'A!', streamed: false }, { text: 'BA!', streamed: false }])
                await expect(sending).resolves.toBe(true)
                expect(h.cancelReasons).toEqual([])
                expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message.map(row => row.data))
                    .toEqual(['Edited during choice processing', 'A!'])
                expect(notices()).toEqual(['A!'])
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
        h.options.failure = { category: 'invalid', field: 'trigger-apply', stage: 'output', httpStatus: null, sdkMessage: null }
        try {
            const failure = expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toMatchObject({ message: language.risuNest.nativeGeneration.unsupported.replace('{0}', language.triggerScript) })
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
        const h = await fixture({ emotionImages: [['happy', 'assets/happy.png']] })
        h.options.onEmotion = async () => ({ name: 'happy' })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        h.finishEmptyChoices()
        await expect(sending).resolves.toBe(true)
        expect(get(h.current.stores.CharEmotion)[characterId].at(-1)).toEqual(['happy', 'assets/happy.png', expect.any(Number)])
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
        const { CurrentTriggerIdStore } = await import('../stores.svelte')
        CurrentTriggerIdStore.set('clicked-button')
        if (lost) await locale.changeLanguage('ko')
        const hanuraiContextLimitError = locale.language.errors.toomuchtoken
        const httpErrorPrefix = locale.language.errors.httpError
        const sending = run.capture(() => h.sendChat({ nativeIntent: 'ordinary' }))
        try { await h.pending() } finally {
            CurrentTriggerIdStore.set(null)
            if (lost) await locale.changeLanguage('en')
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
                triggerId: 'clicked-button',
                localeFormats: { time: expect.any(Object), date: expect.any(Object) },
            },
            monthNames: expectedMonthNames(),
            timeZone: localTimeZone(),
            regexExcluded: false,
            hanuraiContextLimitError,
            httpErrorPrefix,
            localMiniLM: true,
            localDistilBart: true,
            emotionMiniLM: true,
            imageView: true,
            pageCalls: true,
            plugins: {
                settled: true, editProcess: 0, editOutput: 0, replacerBeforeRequest: 0,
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
            await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
            expect(h.reserveRequests[0].effectivePresetId).toBe(selected.id)
            expect(provider).not.toHaveBeenCalled()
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
        { name: 'default OpenAI format on the bound preset', selectedModel: 'gpt4o', selectedFormat: LLMFormat.Mistral, boundFormat: undefined },
        { name: 'Responses on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.OpenAIResponseAPI },
        { name: 'Mistral on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.Mistral },
        { name: 'NanoGPT format on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.NanoGPT },
    ])('uses $name even when the selected preset points to a different route', async ({ selectedModel, selectedFormat, boundFormat }) => {
        const h = await fixture({ messageCount: 2 })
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
        expect(getEffectivePresetId()).toBe(selectedPreset.id)

        const send = h.sendChat({ nativeIntent: 'ordinary' })
        await Promise.race([h.pending().then(() => h.finish()), send])
        await expect(send).resolves.toBe(true)
        expect(getEffectivePresetId()).toBe(bound)
        expect(h.database.customAPIFormat).toBe(boundFormat ?? LLMFormat.OpenAICompatible)
        expect(h.reserveRequests.map(request => request.effectivePresetId)).toEqual([bound])
        expect(provider).not.toHaveBeenCalled()
        expect((await h.lastStoredMessage()).data).toBe('Synthetic native reply')
    }, 30_000)

    it('sends natively in the app for every caller, whatever it names', async () => {
        const h = await fixture({ messageCount: 2 })
        const app = await import('./index.svelte')
        await expect(app.getNativeOllamaSendRoute({}, h.current.selected().chats[0])).resolves.toBe('native')
        const sending = app.sendChat({})
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(await h.visibleReply()).toBe('Synthetic native reply')
    })

    it('sends a model that runs in this page through the app core, which can ask the page for it', async () => {
        const h = await fixture({ messageCount: 2 })
        const { getNativeOllamaSendRoute } = await import('./index.svelte')
        h.database.aiModel = 'hf:::synthetic/model'
        await expect(getNativeOllamaSendRoute({ nativeIntent: 'ordinary', historyLimit: true }, h.current.selected().chats[0]))
            .resolves.toBe('native')
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        const served = h.commands.indexOf('native_mcp_page_next')
        expect(served).toBeGreaterThanOrEqual(0)
        expect(served).toBeLessThan(h.commands.indexOf('native_generation_reserve_ollama'))
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(h.reserveRequests).toHaveLength(1)
        expect(await h.storedReply()).toBe('Synthetic native reply')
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
        part?: 'Lua' | 'MCP' | 'triggerScript' | 'tokenizer' | 'modules'
        execution?: string; ran?: boolean; interrupted?: boolean; busy?: 'begin' | 'preparation'
        message?: 'toomuchtoken' | 'requestTooLarge' | 'readRequestTooLarge' | 'requestHeader' | 'receiveInterrupted' | 'storeBusy' | 'newerData' | 'replyLimit' | 'chatTooLong' | 'stalledRecovery' }>([
        { name: 'an unsupported preparation', failure: { category: 'unsupported', stage: 'preparation', field: 'lua-host:synthetic' }, part: 'Lua' },
        { name: 'an invalid preparation', failure: { category: 'invalid', stage: 'preparation', field: 'effect' }, part: 'triggerScript' },
        { name: 'a tokenizer preparation', failure: { category: 'tokenizer', stage: 'preparation', field: 'tokenizer' }, part: 'tokenizer' },
        { name: 'a context limit in preparation', failure: { category: 'context-limit', stage: 'preparation', field: null }, message: 'toomuchtoken' },
        { name: 'data of a newer app version', failure: { category: 'unsupported', stage: 'preparation', field: 'generationJournalVersion' }, message: 'newerData' },
        { name: 'an unsupported request', failure: { category: 'unsupported', stage: 'request', field: 'multimodals' }, ran: true },
        { name: 'a trigger past a regex limit', failure: { category: 'limit', stage: 'preparation', field: 'regex-work' }, part: 'triggerScript' },
        { name: 'a request header limit', failure: { category: 'limit', stage: null, field: 'request-header-bytes' }, ran: true },
        { name: 'files that are too large only together', failure: { category: 'limit', stage: null, field: 'text-units' }, ran: true, message: 'requestTooLarge' },
        { name: 'a request that its triggers make too large', failure: { category: 'limit', stage: 'request', field: 'text-units' }, ran: true, message: 'requestTooLarge' },
        { name: 'a request trigger past a regex limit', failure: { category: 'limit', stage: 'request', field: 'regex-work' }, ran: true, part: 'triggerScript' },
        { name: 'a request too large for a Lua listener', failure: { category: 'unsupported', stage: 'preparation', field: 'lua-request-limit' }, message: 'readRequestTooLarge' },
        { name: 'an MCP answer over a limit', failure: { category: 'limit', stage: null, field: 'tools-page' }, ran: true, part: 'MCP' },
        { name: 'a reply over a limit', failure: { category: 'limit', stage: 'body', field: 'work' }, ran: true, message: 'replyLimit' },
        { name: 'output scripts over a limit', failure: { category: 'limit', stage: 'output', field: 'owned-bytes' }, ran: true, message: 'replyLimit' },
        { name: 'messages that an output script cannot read whole', failure: { category: 'limit', stage: 'output', field: 'history' }, ran: true, message: 'chatTooLong' },
        { name: 'a Lua output script over a limit', failure: { category: 'unsupported-output', stage: 'output', field: 'lua-host-limit' }, ran: true, message: 'replyLimit' },
        { name: 'a request header name', failure: { category: 'type', stage: 'request', field: 'header-name' }, ran: true, message: 'requestHeader' },
        { name: 'an unsupported output', failure: { category: 'unsupported-output', stage: 'output', field: 'modules-changed' }, part: 'modules', ran: true },
        { name: 'an invalid output', failure: { category: 'invalid', stage: 'output', field: 'output-effects' }, ran: true },
        { name: 'a receive that outlasts the wait', failure: { category: 'interrupted', stage: 'dispatch', field: 'receive-pending' }, ran: true, message: 'receiveInterrupted' },
        { name: 'another writer that outlasts the wait of a request', failure: { category: 'interrupted', stage: 'dispatch', field: 'store-busy' }, ran: true, message: 'storeBusy' },
        { name: 'another writer that outlasts the wait of the start', busy: 'begin', message: 'storeBusy' },
        { name: 'another writer that outlasts the wait of the preparation', busy: 'preparation', message: 'storeBusy' },
        { name: 'an invalid reservation', reservation: 'invalid:effect', part: 'triggerScript' },
        { name: 'a tokenizer reservation', reservation: 'tokenizer:tokenizer', part: 'tokenizer' },
        { name: 'a context limit at reservation', reservation: 'context-limit', message: 'toomuchtoken' },
        { name: 'an interrupted receive at reservation', reservation: 'receive-pending', message: 'receiveInterrupted' },
        { name: 'an interrupted receive', interrupted: true, message: 'receiveInterrupted' },
        { name: 'a chat whose last send could not be settled', execution: 'target-active', message: 'stalledRecovery' },
    ])('presents $name in the app language without sending again', async ({ failure, reservation, execution, part, ran, interrupted, busy, message }) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('../../lang')
        const { title, codeIntentQuarantinedHelp } = language.risuNest.dataHealth
        const expected = message === 'toomuchtoken' || message === 'chatTooLong' ? language.errors[message]
            : message === 'requestTooLarge' ? language.errors.requestTooLarge.replace('{0}', '90')
            : message === 'readRequestTooLarge' ? language.errors.requestTooLarge.replace('{0}', '45')
            : message === 'stalledRecovery' ? `${title}: ${codeIntentQuarantinedHelp}`
            : message ? language.risuNest.nativeGeneration[message]
            : language.risuNest.nativeGeneration.unsupported.replace('{0}',
                part === 'Lua' || part === 'MCP' ? part : part ? language[part] : language.risuNest.nativeGeneration.anyPart)
        if (reservation) h.options.onReserve = () => { throw { code: 'validation', message: `native-generation:${reservation}` } }
        if (execution) h.options.onExecute = () => { throw { code: 'validation', message: `native-generation:${execution}` } }
        if (busy) h.options.onPreparation = async () => {
            if (busy === 'begin') h.options.onStatus = () => ({ ...h.status(), phase: 'reserved' })
            else await h.finish('interrupted', false)
            throw { code: 'commit-busy', message: 'previous commit is still finishing' }
        }
        if (failure) h.options.failure = { ...failure, httpStatus: null, sdkMessage: null }
        h.options.preparationFailure = !!failure && !ran
        if (interrupted) vi.spyOn(h.runtime, 'receiveInterrupted').mockResolvedValue(true)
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
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(failure || execution || busy ? 1 : 0)
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
        // The send reports the failure after the failed attempt is adopted and settled.
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        if (failure) expect(h.current.database.getDatabase().statics.messages).toBe(73)
    })

    const admissionBusy = () => ({ code: 'commit-busy', message: 'previous commit is still finishing' })
    // A save tells of a lock that outlasted the wait of SQLite as the store restores it.
    const libraryLocked = () => Object.assign(new Error('database is locked'), { code: 'store-error' })

    it.each([false, true])('waits for another writer of the store before it accepts a send (stopped=%s)', async stopped => {
        const h = await fixture({ messageCount: 2 })
        const controller = new AbortController()
        let refusals = 0
        let accepted: { edited: unknown; revision: number } | undefined
        h.options.onReserve = async () => {
            if (stopped && refusals === 2) controller.abort()
            if (!stopped && refusals === 3) {
                const root = await h.current.raw.readRoot()
                accepted = { edited: root.value.globalNote, revision: root.revision }
                return
            }
            if (refusals++ === 0) {
                h.database.globalNote = 'Edited while the send waited'
                h.runtime.markPersistentDataDirty(1)
            }
            throw admissionBusy()
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        if (!stopped) {
            await h.pending()
            // The edit does not wait for the send, and the send is accepted on what the edit left.
            expect(accepted).toEqual({ edited: 'Edited while the send waited', revision: h.reserveRequests.at(-1)!.expectedRevision })
            await h.finish()
        }
        await expect(sending).resolves.toBe(!stopped)
        expect(refusals).toBe(3)
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(stopped ? 0 : 1)
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    })

    it.each(['reservation', 'save'] as const)('goes on with the preset of its press when another one is chosen while its %s waits', async place => {
        const h = await fixture({ messageCount: 2 })
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const { addPresetFrom, changeToPresetById, getDatabase, getEffectivePresetId } = h.current.database
        const plain = getDatabase().aiModel
        const pressed = getDatabase().botPresets[getDatabase().botPresetsId].id!
        const chosen = await addPresetFrom(pressed, preset => { preset.name = 'Chosen while it waits' })
        h.options.onHostExchange = () => ({ state: 'closed' })
        pluginV2.providers.set('synthetic-pressed', async () => ({ success: true, content: 'Synthetic' }))
        onTestFinished(() => { pluginV2.providers.delete('synthetic-pressed') })
        Object.assign(h.database, { aiModel: 'custom', currentPluginProvider: 'synthetic-pressed' })
        let choosing: Promise<void> | undefined
        let refusals = 0
        const refuse = () => {
            if (place === 'save' ? refusals === 2 : getEffectivePresetId() === chosen) return
            // The choice is saved itself, so it begins with the last refusal of the save.
            if (++refusals === 2) choosing = changeToPresetById(chosen)
            throw admissionBusy()
        }
        if (place === 'reservation') h.options.onReserve = refuse
        else {
            h.database.globalNote = 'Edited before the send'
            h.runtime.markPersistentDataDirty(1)
            const store = h.runtime.store.commit.bind(h.runtime.store)
            vi.spyOn(h.runtime.store, 'commit').mockImplementation(async input => { refuse(); return store(input) })
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await Promise.race([h.pending(), sending])
        await choosing
        expect(getEffectivePresetId()).toBe(chosen)
        expect(getDatabase().aiModel).toBe(plain)
        const { effectivePresetId, host } = h.reserveRequests.at(-1)!
        expect(effectivePresetId).toBe(pressed)
        expect(host.plugins?.provider).toMatchObject({ name: 'synthetic-pressed', registered: true })
        await h.finish()
        await expect(sending).resolves.toBe(true)
    })

    it('takes the model that its own preset has when the store is free again', async () => {
        const h = await fixture({ messageCount: 2 })
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        h.options.onHostExchange = () => ({ state: 'closed' })
        pluginV2.providers.set('synthetic-edited', async () => ({ success: true, content: 'Synthetic' }))
        onTestFinished(() => { pluginV2.providers.delete('synthetic-edited') })
        h.options.onReserve = () => {
            if (h.database.aiModel === 'custom') return
            Object.assign(h.database, { aiModel: 'custom', currentPluginProvider: 'synthetic-edited' })
            throw admissionBusy()
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await Promise.race([h.pending(), sending])
        expect(h.reserveRequests.map(request => request.host.plugins?.provider?.name)).toEqual([undefined, 'synthetic-edited'])
        await h.finish()
        await expect(sending).resolves.toBe(true)
    })

    it('is accepted on the revision of a commit that came between its pause and its reservation', async () => {
        const h = await fixture({ messageCount: 2 })
        let left: number | undefined
        h.options.onReserve = async () => {
            const expected = h.reserveRequests.at(-1)!.expectedRevision
            if (left === undefined) {
                left = (await h.current.raw.commit({ expectedRevision: expected, unitMutations: [
                    { type: 'set', key: '["root","statics"]', value: { ...h.database.statics, messages: 41 } }] })).revision
            }
            if (expected !== left) throw { code: 'revision-conflict', message: 'revision conflict', expected, actual: left }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(h.reserveRequests.map(request => request.expectedRevision)).toEqual([left! - 1, left])
    })

    it.each([
        { name: 'a commit that is still finishing', refusal: admissionBusy, waits: true },
        { name: 'a locked library', refusal: libraryLocked, waits: true },
        { name: 'a full disk', refusal: () => Object.assign(new Error('database or disk is full'), { code: 'store-error', kind: 'localStorageFull' }), waits: false },
        { name: 'a newer change of the same data', refusal: undefined, waits: false },
    ])('waits with the save in front of a send only for another writer ($name)', async ({ refusal, waits }) => {
        const h = await fixture({ messageCount: 2 })
        const { RevisionConflictError } = await import('../storage/persistentDataStore')
        h.database.globalNote = 'Edited before the send'
        h.runtime.markPersistentDataDirty(1)
        const error = refusal?.() ?? new RevisionConflictError(h.runtime.revision, h.runtime.revision)
        const store = h.runtime.store.commit.bind(h.runtime.store)
        let refused = 0
        vi.spyOn(h.runtime.store, 'commit').mockImplementation(async input => {
            if (waits && refused === 3) return store(input)
            refused++
            throw error
        })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        if (waits) {
            await h.pending()
            expect((await h.current.raw.readRoot()).value.globalNote).toBe('Edited before the send')
            await h.finish()
            await expect(sending).resolves.toBe(true)
        } else {
            await expect(sending).rejects.toBe(error)
            expect(refused).toBe(1)
        }
        expect(h.reserveRequests).toHaveLength(waits ? 1 : 0)
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(waits ? 1 : 0)
    })

    it.each(['reservation', 'save'] as const)('ends the wait of a refused %s when the person leaves the chat', async kind => {
        const h = await fixture({ messageCount: 2 })
        const { doingChat } = await import('./generationState')
        const refused = deferred<void>()
        let tries = 0
        const refuse = () => {
            if (++tries === 2) refused.resolve()
            throw admissionBusy()
        }
        if (kind === 'reservation') h.options.onReserve = refuse
        else {
            h.database.globalNote = 'Edited before the send'
            h.runtime.markPersistentDataDirty(1)
            vi.spyOn(h.runtime.store, 'commit').mockImplementation(async () => refuse())
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        const ended = expect(sending).rejects.toMatchObject({ name: 'PersistentMutationFencedError' })
        await refused.promise
        h.current.stores.selectedCharID.set(-1)
        await ended
        expect(get(doingChat)).toBe(false)
        expect(h.commands).not.toContain('native_generation_execute')
        h.current.stores.selectedCharID.set(0)
        vi.mocked(h.runtime.store.commit).mockRestore?.()
    })

    it.each((['the save in front of it', 'the input stage', 'the input stage with a script', 'the reservation'] as const).flatMap(place =>
        (['the store is free', 'Stop', 'the limit'] as const).map(until => ({ place, until }))),
    )('keeps one question of a press while $place is refused, until $until', async ({ place, until }) => {
        const h = await fixture({ messageCount: 2, ...(place === 'the input stage with a script' && {
            customscript: [{ comment: '', in: 'never written', out: '', type: 'editinput', ableFlag: false }] }) })
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { doingChat } = await import('./generationState')
        const { language } = await import('../../lang')
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const screen = document.createElement('div')
        document.body.append(screen)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target: screen })
        const field = () => screen.querySelector<HTMLTextAreaElement>('textarea.input-text')!
        const type = async (text: string) => {
            field().value = text
            field().dispatchEvent(new Event('input', { bubbles: true }))
            await h.current.svelte.tick()
        }
        let refusing = true
        let tries = 0
        const composed: string[] = []
        const elapsed = vi.spyOn(performance, 'now')
        const refuse = () => {
            if (!refusing) return
            tries++
            composed.push(field().value)
            if (tries === 3) {
                if (until === 'the store is free') refusing = false
                if (until === 'Stop') screen.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')!.click()
                if (until === 'the limit') {
                    const now = performance.now.bind(performance)
                    const late = now() + 30_000
                    elapsed.mockImplementation(() => late)
                }
            }
            throw place === 'the save in front of it' ? libraryLocked() : admissionBusy()
        }
        const question = 'Synthetic question beside a writer'
        await type(question)
        if (place === 'the save in front of it') {
            const store = h.runtime.store.commit.bind(h.runtime.store)
            vi.spyOn(h.runtime.store, 'commit').mockImplementation(async input => { refuse(); return store(input) })
            h.database.globalNote = 'Edited before the question'
            h.runtime.markPersistentDataDirty(1)
        } else if (place === 'the reservation') h.options.onReserve = refuse
        else h.options.onInput = refuse
        screen.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
        // The question leaves the composer once it is stored, which only the reservation comes after.
        const kept = place !== 'the reservation' && until !== 'the store is free'
        if (!kept) {
            await vi.waitFor(() => expect(field().value).toBe(''))
            await type('Synthetic text typed while it waits')
        }
        if (until === 'the store is free') {
            await h.pending()
            await h.finish()
        }
        await vi.waitFor(() => expect(get(doingChat)).toBe(false))
        elapsed.mockRestore()
        refusing = false
        expect(tries).toBe(3)
        if (place !== 'the reservation') expect(composed).toEqual([question, question, question])
        // A plain question is appended as it is, and one that a script can change goes through the whole stage.
        if (place === 'the input stage') expect(h.inputRequests[0].phase).toBe('append')
        if (place === 'the input stage with a script') expect(h.inputRequests[0].phase).toBeUndefined()
        expect(get(alerts)).toMatchObject(until === 'the limit'
            ? { type: 'error', msg: language.risuNest.nativeGeneration.storeBusy } : { type: 'none' })
        expect(field().value).toBe(kept ? question : 'Synthetic text typed while it waits')
        const stored = async () => (await h.current.raw.readConversation(characterId, conversationId))!.value.message.slice(2)
        if (!kept) await h.runtime.flushPendingDataLocally('test-question')
        expect((await stored()).map(row => [row.role, row.data])).toEqual([...kept ? [] : [['user', question]],
            ...until === 'the store is free' ? [['char', 'Synthetic native reply']] : []])
        if (until === 'the store is free') return
        // The next press asks for the reply. The question is not typed again.
        alerts.set({ type: 'none', msg: '' })
        if (!kept) await type('')
        await vi.waitFor(() => expect(screen.querySelector<HTMLButtonElement>('.button-icon-send')).toMatchObject({ disabled: false }))
        screen.querySelector<HTMLButtonElement>('.button-icon-send')!.click()
        await h.pending()
        await h.finish()
        await vi.waitFor(() => expect(get(doingChat)).toBe(false))
        expect((await stored()).map(row => [row.role, row.data])).toEqual([['user', question], ['char', 'Synthetic native reply']])
        expect(new Set((await stored()).map(row => row.chatId)).size).toBe(2)
        expect(field().value).toBe('')
    })

    it.each((['complete', 'limited', 'windowed'] as const).flatMap(history => (['ordinary', 'continue'] as const).map(intent => ({ history, intent }))),
    )('ends an unfinished reroll and keeps its edited reply before it reserves $intent ($history)', async ({ history, intent }) => {
        const h = await fixture(history === 'windowed' ? {} : { messageCount: 2 })
        if (history === 'limited') {
            const device = await import('../storage/deviceSettings')
            device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        }
        const lease = await h.runtime.acquireCompleteConversation('test-unfinished-reroll')
        let edited: Message, start: number
        try {
            const chat = h.current.selected().chats[h.current.selected().chatPage]
            start = chat.message.length - 1
            edited = safeStructuredClone(chat.message[start])
            chat.rerollRecovery = {
                attemptId: 'synthetic-attempt', phase: 'generating', startIndex: start, anchorId: chat.message[start - 1].chatId,
                original: [{ role: 'char', data: 'Synthetic former reply', chatId: 'former' }], responseCount: 1,
                outputs: { [edited.chatId!]: { ...edited, data: 'Synthetic unfinished reply' } },
                firstOutput: { id: edited.chatId!, offset: 0 },
            }
            await h.runtime.flushPendingDataLocally('test-unfinished-reroll')
        } finally { lease.release() }
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.conversation.rerollRecovery).toBeDefined()

        let reserved: Chat | undefined
        h.options.onReserve = async () => { reserved = (await h.current.raw.readConversation(characterId, conversationId))!.value }
        const released = deferred<'released'>()
        const held = vi.spyOn(h.runtime, 'waitForNativeGenerationTarget').mockReturnValueOnce(released.promise)
        const loads = vi.spyOn(h.runtime, 'acquireCompleteConversation')
        const holder = history === 'complete' ? await h.runtime.acquireCompleteConversation('test-holding-caller') : null
        loads.mockClear()
        const onConversationCommit = vi.fn()
        const sending = h.sendChat({ nativeIntent: 'ordinary', historyLimit: history !== 'complete', continue: intent === 'continue', onConversationCommit })
        await vi.waitFor(() => expect(held).toHaveBeenCalled())
        await h.runtime.flushPendingDataLocally('test-held-conversation')
        // Native can still store its reply beside the record.
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.conversation.rerollRecovery).toBeDefined()
        released.resolve('released')
        await h.pending()

        expect(reserved!.rerollRecovery).toBeUndefined()
        expect(reserved!.message).toHaveLength(start + 1)
        const kept = reserved!.message[start]
        expect(kept.data).toBe(edited.data)
        expect(kept.responseVariants!.candidates.map(candidate => candidate.messages.map(row => row.data)))
            .toEqual([['Synthetic former reply'], [edited.data]])
        // A caller that holds the chat takes the change for its own.
        if (holder) expect(onConversationCommit).toHaveBeenCalled()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        holder?.release()
        expect(loads).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBe('Synthetic native reply')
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

    it('keeps a completed send when the receives deferred for it cannot be applied', async () => {
        const h = await fixture()
        const events = await observeChatOutput()
        const reported = vi.spyOn(console, 'error').mockImplementation(() => {})
        const failure = new Error('Synthetic deferred receive failure')
        vi.spyOn(h.runtime, 'drainLwwDeferred').mockRejectedValue(failure)
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(events).toHaveLength(1)
        expect(await h.visibleReply()).toBe('Synthetic native reply')
        expect(reported).toHaveBeenCalledWith(failure)
    })

    it.each(['buffered', 'streamed', 'unread effects', 'before the request'])('ends a send whose reply cannot be stored and holds only its own chat (%s)', async kind => {
        const h = await fixture({ messageCount: 2 })
        const { changeChatTo } = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        const { doingChat } = await import('./generationState')
        const { getNativeLiveReply, watchNativeLiveReplyTarget } = await import('./nativeLiveReply.svelte')
        onTestFinished(watchNativeLiveReplyTarget(characterId, conversationId))
        const { language } = await import('../../lang')
        const { unsupportedReplyMessage } = await import('./nativeRefusalMessage')
        const { title, codeIntentQuarantinedHelp } = language.risuNest.dataHealth
        const preparing = kind === 'before the request'
        // Only a stored request can have a reply that the next start stores.
        const refusal = preparing ? `${title}: ${codeIntentQuarantinedHelp}` : language.risuNest.nativeGeneration.replyNotStored
        const shown = () => getNativeLiveReply(characterId, conversationId)?.text
        const text = 'Synthetic streamed text'
        const streamed = kind === 'streamed'
        const unread = kind === 'unread effects'
        if (unread) {
            h.options.proofFailure = true
            h.options.onIssued = async () => h.stall()
        }
        if (preparing) h.options.onPreparation = async () => {
            h.stall(false)
            throw new Error('Synthetic refused preparation commit')
        }
        if (streamed) {
            h.database.useStreaming = true
            h.options.onStream = async have => have === undefined
                ? { sequence: '1', keep: 0, append: text, closed: false } : new Promise(() => {})
        }
        const provider = h.stubProvider()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        if (!unread && !preparing) await h.pending()
        if (streamed) await vi.waitFor(() => expect(shown()).toBe(text))
        if (!unread && !preparing) h.stall()
        await expect(sending).resolves.toBe(false)
        h.options.proofFailure = false
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: refusal })
        h.current.stores.alertStore.set({ type: 'none', msg: '' })
        expect(get(doingChat)).toBe(false)
        expect(h.cancelReasons).toEqual([])
        expect(shown()).toBe(streamed ? text : undefined)
        await expect(h.runtime.waitForStalledNativeRecovery({ characterId, conversationId })).resolves.toBe(preparing ? 'stalled' : 'stalled-reply')
        // The page still reads what the send had stored before its request.
        if (unread) await vi.waitFor(async () => expect(h.runtime.revision).toBe((await h.current.raw.readRoot()).revision))
        // The next send of the chat, which writes no input, is refused for the same reason.
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow(refusal)

        await expect(changeChatTo(other)).resolves.toBe(true)
        h.options.unsupported = 'synthetic'
        await expect(h.sendChat()).resolves.toBe(false)
        // The send of the other chat reaches the reservation, so nothing holds it.
        expect(h.reserveRequests.at(-1)).toMatchObject({ characterId, conversationId: other })
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: unsupportedReplyMessage('synthetic') })
        expect(provider).not.toHaveBeenCalled()

        const released = h.runtime.waitForNativeGenerationTarget({ characterId, conversationId })
        await h.finish('stale', false)
        await released
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        expect(shown()).toBeUndefined()
    })

    it.each(['before the exit', 'on the cancel of the exit'])('lets the app exit after native gave up storing a reply %s', async given => {
        const h = await fixture({ messageCount: 2 })
        const { nativeGenerationReleased } = await import('./generationState')
        const { createSyncExitCoordinator } = await import('../storage/syncExitCoordinator')
        const { retainableReplacementFence } = await import('../storage/retainableReplacementFence')
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        // Native cannot cancel a send whose commit it gave up.
        h.options.onCancel = () => {
            h.stall()
            throw new Error('Synthetic busy commit')
        }
        if (given === 'before the exit') {
            h.stall()
            await expect(sending).resolves.toBe(false)
        }
        h.database.username = 'Edited before the exit'
        h.runtime.markPersistentDataDirty(1)
        const close = () => h.runtime.closeNativeGenerations(300)
        const phases: string[] = []
        const exit = createSyncExitCoordinator({
            async acquireEditFence() {
                await close()
                await nativeGenerationReleased(5_000)
                const token = await h.runtime.capturePersistentMutationToken('normal-exit-fence', { publishOfficial: false })
                return retainableReplacementFence(await h.runtime.acquireDestructiveReplacementFence(token))
            },
            async flushLocal() {
                await close()
                await h.runtime.flushPendingDataLocally('normal-exit')
            },
            checkpointLocal: async () => {},
            captureTarget: async () => ({ revision: h.runtime.revision, libraryEpoch: '1', selectionEpoch: '1', selectionId: 'none:1' }),
            selectedDrain: () => null,
        })
        exit.subscribe(state => {
            phases.push(state.phase)
            // A dialog would wait for the person here.
            if (state.phase === 'edit-blocked' || state.phase === 'local-failed') queueMicrotask(() => exit.decide('cancel-exit'))
        })
        await expect(exit.requestExit()).resolves.toBe('exit')
        await expect(sending).resolves.toBe(false)
        expect(phases).not.toContain('edit-blocked')
        expect(phases).not.toContain('local-failed')
        expect((await h.current.raw.readRoot()).value.username).toBe('Edited before the exit')
        expect(h.runtime.pendingWorkingSetRefreshRevision).toBeNull()
        expect(h.runtime.getNativeGenerationGuards()).toMatchObject([{ state: 'holding' }])
    })

    it('takes saves again after a refresh when native gave up a send whose proof the page could not read', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.proofFailure = true
        // Native gives the reply up only after the page saw the failure.
        h.options.onCancel = () => {
            h.stall()
            throw new Error('Synthetic busy commit')
        }
        await h.sendChat({ nativeIntent: 'ordinary' }).catch(() => {})
        h.options.proofFailure = false
        expect(h.runtime.pendingWorkingSetRefreshRevision).not.toBeNull()
        await expect(h.runtime.retryCommittedWorkingSetRefresh()).resolves.toMatchObject({ projection: 'applied' })
        expect(h.runtime.pendingWorkingSetRefreshRevision).toBeNull()
        ;(await import('../stores.svelte')).DBState.db.username = 'Edited after the refresh'
        h.runtime.markPersistentDataDirty(1)
        await h.runtime.flushPendingDataLocally('synthetic-edit')
        expect((await h.current.raw.readRoot()).value.username).toBe('Edited after the refresh')
    })

    it('refuses input in the chat of a send that native had given up before the page started, without waiting for a change', async () => {
        const h = await fixture({ messageCount: 2 })
        h.stall()
        await h.restoreRunningTicketWithLuaNotices()
        const refused = h.runtime.waitForStalledNativeRecovery({ characterId, conversationId })
        await expect(Promise.race([refused, h.pending().then(() => 'waits for a change')])).resolves.toBe('stalled-reply')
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

    it.each([false, true])('shares streamed emotion history across unchanged text, checkpoint and terminal status (first record fails=%s)', async failing => {
        const { h, history } = await processEmotionFixture()
        const { acknowledgeNativeLiveReply, getNativeLiveReply, watchNativeLiveReplyTarget } = await import('./nativeLiveReply.svelte')
        const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const unwatch = watchNativeLiveReplyTarget(characterId, conversationId)
        h.database.useStreaming = true
        const first = { count: 1, names: ['Sad'] }
        const third = { count: 3, names: ['Sad', 'Happy', 'Sad'] }
        const seen: (number | undefined)[] = []
        h.options.onStream = async (_, seenEmotions) => {
            seen.push(seenEmotions)
            if (failing && seen.length === 1) vi.spyOn(h.current.stores.CharEmotion, 'set').mockImplementationOnce(() => {
                throw new Error('Synthetic emotion display failure')
            })
            if (seen.length === 1) return { sequence: '1', keep: 0, append: 'A', closed: false, streamEmotions: first }
            return { sequence: '1', keep: 1, append: '', closed: seen.length >= 3, streamEmotions: third }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(getNativeLiveReply(characterId, conversationId)?.text).toBe('A'))
            expect(seen).toEqual([0])
            expect(history()).toEqual(['Happy', 'Happy', 'Sad'])
            acknowledgeNativeLiveReply(characterId, conversationId, h.ticket, '1')
            await vi.waitFor(() => expect(seen).toEqual([0, 1, 3]))
            const beforeCommit = ['Happy', 'Happy', 'Sad', 'Happy', 'Sad']
            expect(history()).toEqual(beforeCommit)
            h.setStreamEmotions(third)
            await h.publishCheckpoint('A')
            await h.pending()
            expect(history()).toEqual(beforeCommit)
            h.setStreamEmotions({ count: 7, names: ['Sad', 'Sad', 'Happy', 'Happy', 'Sad'] })
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(history()).toEqual(['Sad', 'Sad', 'Happy', 'Happy', 'Sad'])
        } finally {
            unwatch()
            visibility.mockRestore()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each(['completed', 'stopped'])('applies streamed emotions without a foreground reader on a %s Send', async phase => {
        const { h, history } = await processEmotionFixture()
        const controller = new AbortController()
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        h.options.onIssued = async () => {
            h.setStreamEmotions({ count: 2, names: ['Sad', 'Sad'] })
            if (phase === 'stopped') controller.abort()
            else await h.finish()
        }
        await expect(h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })).resolves.toBe(phase === 'completed')
        expect(history()).toEqual(['Happy', 'Happy', 'Sad', 'Sad'])
    })

    it.each(['running', 'completed', 'stopped'])('shows editprocess emotions once before output on a %s Send', async phase => {
        const { h, history } = await processEmotionFixture()
        const controller = new AbortController()
        h.options.emotions = ['Sad']
        if (phase === 'completed') h.options.onIssued = () => h.finish()
        if (phase === 'stopped') h.options.onIssued = async () => { controller.abort() }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            if (phase === 'running') {
                await h.pending()
                expect(history()).toEqual(['Happy', 'Happy'])
                await h.finish()
            }
            await expect(sending).resolves.toBe(phase !== 'stopped')
            expect(history()).toEqual(phase === 'stopped' ? ['Happy', 'Happy'] : ['Happy', 'Happy', 'Sad'])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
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

    it('lists page tools only after adopting preparation', async () => {
        const h = await fixture({ messageCount: 2 })
        const { registerMCPModule, unregisterMCPModule } = await import('./mcp/pluginmcp')
        const entry = 'plugin:synthetic-list'
        const seen: number[] = []
        await registerMCPModule({ identifier: entry, name: entry, version: '1', description: '' }, async () => {
            seen.push(h.current.database.getDatabase().statics.messages)
            return []
        }, async () => [])
        const watcher = deferred<NativeHostExchange>()
        const delivered = deferred<void>()
        const calls: NativeHostExchange[] = [
            { state: 'call', id: '1', call: { kind: 'mcp', entry, action: 'initialize' } },
            { state: 'call', id: '2', call: { kind: 'mcp', entry, action: 'list' } },
        ]
        h.options.pageCalls = true
        h.options.onHostExchange = ({ serve }) => {
            if (serve) return calls.shift() ?? { state: 'closed' }
            delivered.resolve()
            return watcher.promise
        }
        h.options.onProof = async () => {
            await delivered.promise
            await vi.dynamicImportSettled()
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(seen).toEqual([73]))
        } finally {
            watcher.resolve({ state: 'closed' })
            await unregisterMCPModule(entry)
            if (h.status().phase === 'running') await h.finish()
            await expect(sending).resolves.toBe(true)
        }
    })

    it.each([
        ['AI Access', 'internal:aiaccess', { name: 'runLLM', arguments: { model: 'normal', messages: [{ role: 'user', content: 'synthetic' }] } }],
        ['GraphMem', 'internal:graphmem', { name: 'writeMemory', arguments: { name: 'tide', summary: 'low' } }],
    ])('rejects a delayed %s tool after chat navigation', async (title, entry, tool) => {
        const h = await fixture({ messageCount: 2 })
        const { changeChatTo } = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        const provider = h.stubProvider()
        const watcher = deferred<NativeHostExchange>()
        const navigate = deferred<void>()
        const answers: unknown[] = []
        const calls: NativeHostExchange[] = [
            { state: 'call', id: '1', call: { kind: 'mcp', entry, action: 'initialize' } },
            { state: 'call', id: '2', call: { kind: 'mcp', entry, action: 'list' } },
            { state: 'call', id: '3', call: { kind: 'mcp', entry, action: 'call', ...tool } },
        ]
        h.options.pageCalls = true
        h.options.onHostExchange = async ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (answer) answers.push(JSON.parse(answer.text))
            if (answer?.id === '2') await navigate.promise
            return calls.shift() ?? { state: 'closed' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(2))
            await expect(changeChatTo(other)).resolves.toBe(true)
            navigate.resolve()
            await vi.waitFor(() => expect(answers).toHaveLength(3))
            expect(answers[2]).toEqual({ ok: false, message: `Error: ${title} conversation changed` })
            expect(provider).not.toHaveBeenCalled()
            expect((await h.current.raw.readConversation(characterId, other))!.value.scriptstate ?? {}).toEqual({})
        } finally {
            navigate.resolve()
            watcher.resolve({ state: 'closed' })
            if (h.status().phase === 'running') await h.finish()
            await expect(sending).resolves.toBe(true)
        }
    })

    it.each<{ script: string, mark: { preparing?: true, followUp?: true } }>([
        { script: 'a start trigger', mark: { preparing: true } },
        { script: 'an output script', mark: { followUp: true } },
    ])('stores the memory of $script beside the memory that is stored', async ({ mark }) => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const known = { name: 'known', summary: 'tide table', connections: [] }
        const entry = 'internal:graphmem'
        const written = { name: 'tide', summary: 'low', connections: [] }
        const watcher = deferred<NativeHostExchange>()
        const answers: unknown[] = []
        const calls: NativeHostExchange[] = [
            { state: 'call', id: '1', call: { kind: 'mcp', entry, action: 'initialize', ...mark } },
            { state: 'call', id: '2', call: { kind: 'mcp', entry, action: 'list', ...mark } },
            { state: 'call', id: '3', call: { kind: 'mcp', entry, action: 'call', ...mark, name: 'writeMemory', arguments: written } },
        ]
        const saved = async () => (await h.current.raw.readConversation(characterId, conversationId))!
        const graphs: unknown[] = []
        h.options.pageCalls = true
        if (mark.preparing) h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = async ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (answer) answers.push(JSON.parse(answer.text))
            if (answers.length === 2 && mark.followUp) {
                // The status poll has not told the page of the reply and its memory.
                const { revision, value } = await saved()
                await h.current.raw.commit({ expectedRevision: revision, unitMutations: [{ type: 'set',
                    key: JSON.stringify(['conversation', characterId, conversationId, 'scriptstate']),
                    value: { ...value.scriptstate, $graphmem_graph: JSON.stringify([known]) } }] })
                await h.finish('checkpoint', true, 'Synthetic native reply')
            }
            // The core reads the store again before it adds more.
            if (answers.length === 3) {
                graphs.push(JSON.parse((await saved()).value.scriptstate!.$graphmem_graph as string))
                prepared.resolve()
            }
            return calls.shift() ?? { state: 'closed' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(3))
            expect(answers[2]).toMatchObject({ ok: true })
            await vi.waitFor(() => expect(graphs).toEqual([mark.followUp ? [known, written] : [written]]))
        } finally {
            prepared.resolve()
            watcher.resolve({ state: 'closed' })
            if (h.status().phase === 'running') await h.finish(false, !!mark.preparing)
            await expect(sending).resolves.toBe(true)
        }
    })

    it('ends the wait for a held MCP on page loss after Stop', async () => {
        const h = await fixture({ messageCount: 2 })
        const { registerMCPModule, unregisterMCPModule } = await import('./mcp/pluginmcp')
        const entry = 'plugin:synthetic-held'
        const entered = deferred<void>()
        const release = deferred<void>()
        await registerMCPModule({ identifier: entry, name: entry, version: '1', description: '' },
            async () => [{ name: 'hold', description: 'Hold', inputSchema: { type: 'object' } }],
            async () => {
                entered.resolve()
                await release.promise
                return [{ type: 'text', text: 'late' }]
            })
        const calls: NativeHostExchange[] = [
            { state: 'call', id: '1', call: { kind: 'mcp', entry, action: 'initialize' } },
            { state: 'call', id: '2', call: { kind: 'mcp', entry, action: 'list' } },
            { state: 'call', id: '3', call: { kind: 'mcp', entry, action: 'call', name: 'hold', arguments: {} } },
        ]
        const watcher = deferred<NativeHostExchange>()
        h.options.pageCalls = true
        h.options.holdCancellation = true
        h.options.onHostExchange = ({ serve }) => serve ? calls.shift() ?? { state: 'closed' } : watcher.promise
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await entered.promise
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            window.dispatchEvent(new Event('pagehide'))
            await vi.waitFor(() => expect(h.releases()).toBe(1))
            expect(h.cancelReasons).toEqual(['user'])
        } finally {
            h.options.holdCancellation = false
            h.releaseCancellation()
            release.resolve()
            watcher.resolve({ state: 'closed' })
            await unregisterMCPModule(entry)
            await expect(sending).resolves.toBe(false)
        }
    })

    it('releases the deselected file grant on native Send without a page host', async () => {
        const h = await fixture({ messageCount: 2 })
        const { createNativeMCPDispatch, MCPs, releaseUnselectedFileMCP } = await import('./mcp/mcp')
        vi.stubGlobal('showDirectoryPicker', async () => ({ name: 'synthetic' }))
        const dispatch = createNativeMCPDispatch(new AbortController().signal)
        const entry = 'internal:fs'
        await dispatch({ kind: 'mcp', entry, action: 'initialize' })
        expect(MCPs[entry]).toBeDefined()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            expect(MCPs[entry]).toBeUndefined()
        } finally {
            releaseUnselectedFileMCP([])
            if (h.status().phase === 'running') await h.finish()
            await expect(sending).resolves.toBe(true)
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
            await h.mcpAnswered
            expect(h.mcpAnswers).toEqual([answer, answer, answer, answer])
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

    it.each(['match', 'miss', 'error', 'lost', 'stop', 'pagehide', 'away'] as const)('finishes the native emotion view once after speech and listeners (%s)', async outcome => {
        const h = await fixture({ messageCount: 2, emotionImages: [['happy', 'assets/happy.png']],
            extraCharacters: outcome === 'away' ? [{ characterId: 'other', conversationId: 'other-chat' }] : [] })
        const { CharEmotion, alertStore } = h.current.stores
        alertStore.set({ type: 'none', msg: '' })
        const log: string[] = []
        const controller = new AbortController()
        h.database.ttsAutoSpeech = true
        h.database.inlayErrorResponse = false
        await stubSpeech(h, log)
        const recent = ['old', 'calm', 'calm', 'removed', 'sad']
        await observeChatOutput('current', () => {
            log.push('listener')
            CharEmotion.set({ [characterId]: recent.map((name, i) => [name, 'assets/prior.png', i]), other: [['other', 'else.png', 0]] })
        })
        const requests: unknown[] = []
        h.options.onEmotion = async (ticket, names) => {
            log.push('emotion')
            requests.push({ ticket, names })
            if (outcome === 'lost') throw new Error('lost emotion response')
            if (outcome === 'stop') { controller.abort(); return { cancelled: true } }
            if (outcome === 'pagehide') { window.dispatchEvent(new Event('pagehide')); return { name: 'happy' } }
            if (outcome === 'error') return { error: 'synthetic emotion failure' }
            return outcome === 'match' || outcome === 'away' ? { name: 'happy' } : {}
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        await h.pending()
        if (outcome === 'away') {
            const other = h.current.database.getDatabase().characters.findIndex(value => value.chaId === 'other')
            await expect(h.current.characters.changeChar(other)).resolves.toBe(true)
        }
        await h.finish(false, true, 'Primary', undefined, [{ text: 'Primary', streamed: false }])
        await expect(sending).resolves.toBe(true)
        expect(log).toEqual(outcome === 'away' ? ['listener', 'emotion'] : ['speak Primary', 'listener', 'emotion'])
        if (outcome === 'away') expect(h.runtime.captureSelectedConversationTarget()?.characterId).toBe('other')
        expect(requests).toEqual([{ ticket: h.ticket, names: recent }])
        const expected: unknown[] = recent.map((name, i) => [name, 'assets/prior.png', i]).slice(1)
        if (outcome === 'match' || outcome === 'away') expected.push(['happy', 'assets/happy.png', expect.any(Number)])
        expect(get(CharEmotion)).toEqual({ [characterId]: expected, other: [['other', 'else.png', 0]] })
        if (outcome === 'stop') expect(h.cancelReasons).toEqual(['user'])
        if (outcome === 'pagehide') expect(h.cancelReasons).toEqual(['lifecycle'])
        if (outcome === 'lost' || outcome === 'error') {
            expect(get(alertStore)).toMatchObject({ type: 'error', msg: outcome === 'lost' ? 'lost emotion response' : 'synthetic emotion failure' })
        }
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
        expect(await h.storedReply()).toBe('Primary')
    })

    it('stores an image that the model of an emotion view answers with', async () => {
        const h = await fixture({ messageCount: 2, emotionImages: [['happy', 'assets/happy.png']] })
        const { configureActiveBlobStore } = await import('../storage/platformBlobStore')
        const { createStorageMutationGate } = await import('../storage/storageMutationGate')
        const stored: [string, string][] = []
        configureActiveBlobStore(createStorageMutationGate(), {
            putNewInlayImage: async (key: string, data: Uint8Array) => { stored.push([key, Buffer.from(data).toString('base64')]); return {} },
        } as unknown as BlobStore)
        h.options.onEmotion = async () => ({ name: 'happy', images: [{ key: 'drawn', data: 'AQID' }] })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(stored).toEqual([['drawn', 'AQID']])
        expect(get(h.current.stores.CharEmotion)[characterId].at(-1)).toEqual(['happy', 'assets/happy.png', expect.any(Number)])
    })

    it.each(['none', 'listener', 'prompt', 'image', 'endpoint', 'retry', 'template', 'kei', 'UI', 'pagehide'] as const)('generates a view image only for the adopted reply (edit during %s)', async edit => {
        const h = await fixture({ messageCount: 2 })
        await enableImageView(h)
        if (edit === 'kei') {
            h.database.sdProvider = 'kei'
            localStorage.setItem('fallbackRisuToken', JSON.stringify({ token: 'synthetic', id: 'test' }))
            onTestFinished(() => localStorage.removeItem('fallbackRisuToken'))
        }
        const { CharEmotion } = h.current.stores
        const prior: [string, string, number][] = [['prior', 'assets/prior.png', 1]]
        CharEmotion.set({ [characterId]: structuredClone(prior), other: [['other', 'else.png', 0]] })
        const replace = async () => {
            const lease = await h.runtime.acquireCompleteConversation('edit-image-reply')
            try {
                lease.session.replaceRange(lease.session.positionAt(2), 1, [{ chatId: h.status().messageId, role: 'char', data: 'Edited.' }])
                await h.runtime.flushPendingDataLocally('edit-image-reply')
            } finally { lease.release() }
        }
        if (edit === 'listener') await observeChatOutput('current', replace)
        const claims: unknown[] = []
        const images: unknown[] = []
        const image = 'data:image/png;base64,YQ=='
        h.options.onEmotion = async (ticket, names) => {
            claims.push({ ticket, names })
            if (edit === 'prompt') await replace()
            if (edit === 'UI') {
                const db = h.current.database.getDatabase()
                db.showMemoryLimit = !db.showMemoryLimit
                await h.current.svelte.tick()
            }
            if (edit === 'retry') {
                h.current.database.getDatabase().webUiUrl = 'https://edited.invalid'
                await h.current.svelte.tick()
            }
            return names === null ? {} : { image: { prompt: 'blue sky', negative: 'fog' } }
        }
        h.options.onImage = async request => {
            const { prompt, negative, returnSdData } = request
            images.push({ prompt, negative, returnSdData })
            if (edit === 'endpoint') h.current.database.getDatabase().webUiUrl = 'https://edited.invalid'
            if (edit === 'image') await replace()
            if (edit === 'pagehide') window.dispatchEvent(new Event('pagehide'))
            return { done: { outcome: { returned: '' }, alerts: [], emotion: { image, time: 42 } } }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        if (edit === 'template') {
            const character = h.current.selected()
            character.newGenData ??= { prompt: '', negative: '', instructions: '', emotionInstructions: '' }
            character.newGenData.prompt = 'Edited {{slot}}'
        }
        await h.finish()
        await expect(sending).resolves.toBe(edit !== 'listener')
        expect(claims).toEqual([{ ticket: h.ticket, names: edit === 'listener' || edit === 'template' ? null : [] }])
        if (edit === 'retry') expect(h.cancelReasons).toEqual(['user'])
        const publish = edit === 'none' || edit === 'kei' || edit === 'UI'
        expect(images).toEqual(publish || edit === 'image' || edit === 'endpoint' || edit === 'pagehide'
            ? [expect.objectContaining({ prompt: 'blue sky', negative: 'fog', returnSdData: '' })] : [])
        expect(get(CharEmotion)).toEqual({
            [characterId]: publish ? [[image, image, 42]] : prior, other: [['other', 'else.png', 0]],
        })
        const tail = await h.current.raw.readConversationWindow({ characterId, conversationId, limit: 1 })
        expect(tail!.value.messages[0].data).toBe(['listener', 'prompt', 'image'].includes(edit) ? 'Edited.' : 'Synthetic native reply')
    })

    it('keeps the reply without retrying a lost image dispatch before the session id arrives', async () => {
        const h = await fixture({ messageCount: 2 })
        await enableImageView(h)
        h.database.webUiUrl = 'https://synthetic.invalid'
        h.database.usePlainFetch = false
        h.current.stores.alertStore.set({ type: 'none', msg: '' })
        vi.mocked(tauriFetch).mockImplementation(async () => Response.json({ images: ['YQ=='] }))
        h.options.onEmotion = async () => ({ image: { prompt: 'sky', negative: 'fog' } })
        h.options.onImage = async () => { throw new Error('Lost image response') }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        expect(h.commands.filter(command => command === 'native_image_start')).toHaveLength(1)
        expect(tauriFetch).not.toHaveBeenCalled()
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: 'Image generation failed' })
        expect(await h.storedReply()).toBe('Synthetic native reply')
    })

    it('keeps an emotion failure off a replacement reply', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.inlayErrorResponse = true
        h.current.stores.alertStore.set({ type: 'none', msg: '' })
        h.options.onEmotion = async () => {
            const lease = await h.runtime.acquireCompleteConversation('replace-during-emotion')
            try {
                lease.session.replaceRange(lease.session.positionAt(2), 1, [{ chatId: 'replacement', role: 'char', data: 'Another reply.' }])
                await h.runtime.flushPendingDataLocally('replace-during-emotion')
            } finally { lease.release() }
            return { error: 'Synthetic classification failure' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        await h.runtime.flushPendingDataLocally('after-emotion')
        const tail = await h.current.raw.readConversationWindow({ characterId, conversationId, limit: 1 })
        expect(tail!.value.messages[0]).toMatchObject({ chatId: 'replacement', data: 'Another reply.' })
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: 'Synthetic classification failure' })
    })

    it('does not notify success when a stopped embedding fails after adoption', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.notification = true
        const controller = new AbortController()
        h.options.onEmotion = async () => {
            controller.abort()
            return { error: 'Synthetic embedding failure', thrown: true }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        await h.pending()
        await h.finish()
        await expect(sending).resolves.toBe(false)
        expect(await h.storedReply()).toBe('Synthetic native reply')
        expect(boundary.invoke.mock.calls.some(([command]) => command === 'desktop_notify')).toBe(false)
    })

    it('propagates an embedding rejection after native reply adoption', async () => {
        const h = await fixture({ messageCount: 2, emotionImages: [['happy', 'assets/happy.png']] })
        h.options.onEmotion = async () => ({ error: 'Synthetic embedding failure', thrown: true })
        const sending = expect(h.sendChat({ nativeIntent: 'ordinary' })).rejects.toThrow('Synthetic embedding failure')
        await h.pending()
        await h.finish()
        await sending
        expect(await h.storedReply()).toBe('Synthetic native reply')
        expect(await h.visibleReply()).toBe('Synthetic native reply')
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
    })

    it('serves the native emotion view on its own MiniLM port after adoption', async () => {
        const h = await fixture({ messageCount: 2, emotionImages: [['happy', 'assets/happy.png']] })
        const watcher = deferred<NativeHostExchange>()
        const answer = deferred<void>()
        let embedding: unknown
        const ports: unknown[] = []
        transformer.pipeline.mockResolvedValue(async () => ({ data: new Float32Array([1, 0]) }))
        stubEmbeddingCache()
        h.options.emotionLocalEmbedding = true
        h.options.onEmotion = async () => { await answer.promise; return { name: 'happy' } }
        h.options.onHostExchange = ({ emotion, preparation, serve, answer: part }) => {
            if (!serve) return watcher.promise
            if (part) {
                embedding = JSON.parse(part.text)
                answer.resolve()
                return { state: 'closed' }
            }
            ports.push({ emotion, preparation, guards: h.runtime.getNativeGenerationGuards() })
            return { state: 'call', id: '1', call: { kind: 'embed', model: 'MiniLM', texts: ['emotion:happy'], finishOnStop: true } }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await h.finish()
            await vi.waitFor(() => expect(ports).toEqual([{ emotion: true, preparation: false, guards: [] }]))
            await vi.waitFor(() => expect(embedding).toEqual({ ok: true, value: { dimensions: 2, data: 'AACAPwAAAAA=' } }))
            await expect(sending).resolves.toBe(true)
            expect(get(h.current.stores.CharEmotion)[characterId].at(-1)).toEqual(['happy', 'assets/happy.png', expect.any(Number)])
        } finally {
            answer.resolve()
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
        }
    })

    it.each<{ name: string, image?: true, leave?: 'Stop' | 'switch' | 'close', lostCancels?: number, shown: boolean }>([
        { name: 'the expression', shown: true }, { name: 'the image prompt', image: true, shown: true },
        { name: 'the expression after Stop', leave: 'Stop', shown: false },
        { name: 'the expression when the first cancels are lost', lostCancels: 3, shown: true },
        { name: 'the expression of a chat the user left', leave: 'switch', shown: false },
        { name: 'the expression on a closing page', leave: 'close', shown: false },
    ])('keeps the reply when the core refuses the exchange for $name (shown=$shown)', async ({ image, leave, lostCancels = 0, shown }) => {
        const h = await fixture({ messageCount: 2, emotionImages: [['happy', 'assets/happy.png']] })
        if (image) await enableImageView(h)
        const { changeChatTo } = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: string[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type === 'error') seen.push(alert.msg) })
        const controller = new AbortController()
        const left = deferred<void>()
        let refused = false
        h.options.emotionLocalEmbedding = true
        h.options.onEmotion = async () => {
            if (leave === 'Stop') controller.abort()
            h.options.rejectCancellations = lostCancels
            left.resolve()
            await vi.waitFor(() => expect(h.cancelReasons.at(-1)).toBe('authority'), { timeout: 5_000 })
            if (leave === 'close') window.dispatchEvent(new Event('pagehide'))
            return { cancelled: true }
        }
        h.options.onHostExchange = async ({ emotion, serve }) => {
            if (!serve) return new Promise<never>(() => {})
            if (!emotion) return { state: 'closed' }
            await left.promise
            refused = true
            throw { code: 'validation', message: 'native-generation:host-consumer-limit' }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            if (leave === 'switch') await expect(changeChatTo(other)).resolves.toBe(true)
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(refused).toBe(true)
            expect(await h.storedReply()).toBe('Synthetic native reply')
            expect(seen).toEqual(shown ? [await interruptedText('native-generation:host-consumer-limit')] : [])
        } finally {
            unsubscribe()
            left.resolve()
            await sending.catch(() => {})
        }
    })

    it.each([
        { name: 'and reports it', shown: true }, { name: 'and reports nothing after Stop', stop: true },
        { name: 'and cancels a send that would wait for the model, also when the first cancels are lost', stuck: true, shown: true },
    ])('ends the send when the core refuses the exchange for a local summary $name', async ({ stop, stuck, shown }: {
        name: string, stop?: boolean, stuck?: boolean, shown?: boolean }) => {
        const h = await fixture({ messageCount: 2 })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: string[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type === 'error') seen.push(alert.msg) })
        const controller = new AbortController()
        const prepared = deferred<void>()
        h.options.localSummary = true
        if (stuck) h.options.rejectCancellations = 3
        h.options.onEmbeddingPreparation = () => prepared.promise
        h.options.onHostExchange = async ({ serve, releasePreparation, releaseBanUpdates }) => {
            if (releaseBanUpdates) return { state: 'closed' }
            if (releasePreparation) {
                if (stuck) {
                    void vi.waitFor(() => expect(h.cancelReasons).toEqual(['authority']), { timeout: 5_000 }).then(() => prepared.resolve(), () => {})
                    throw { code: 'validation', message: 'native-generation:store-unavailable' }
                }
                h.options.preparationLost = true
                if (stop) controller.abort()
                prepared.resolve()
                return { state: 'closed' }
            }
            if (!serve) return new Promise<never>(() => {})
            throw { code: 'validation', message: 'native-generation:store-unavailable' }
        }
        try {
            await expect(h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })).resolves.toBe(false)
            expect(h.status()).toMatchObject({ phase: 'cancelled', dispatch: 'none' })
            expect(seen).toEqual(shown ? [await interruptedText('native-generation:store-unavailable')] : [])
        } finally {
            unsubscribe()
            prepared.resolve()
        }
    })

    it.each([
        { name: 'and reports it', shown: true }, { name: 'and reports nothing after Stop', leave: 'Stop' },
        { name: 'and reports nothing in a chat the user left', leave: 'chat' },
        { name: 'and reports nothing on a closing page', leave: 'close' },
    ])('ends a send the core gave up while its page was silent $name', async ({ leave, shown }: {
        name: string, leave?: string, shown?: boolean }) => {
        const h = await fixture({ messageCount: 2 })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: string[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type === 'error') seen.push(alert.msg) })
        const controller = new AbortController()
        const preparing = deferred<void>()
        const lost = deferred<void>()
        h.options.localSummary = true
        h.options.preparationLost = true
        h.options.onEmbeddingPreparation = () => {
            preparing.resolve()
            return lost.promise
        }
        h.options.onHostExchange = ({ serve }) => serve ? new Promise<never>(() => {}) : { state: 'closed' }
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await preparing.promise
            if (leave === 'chat') h.current.stores.selectedCharID.set(-1)
            if (leave === 'close') window.dispatchEvent(new Event('pagehide'))
            if (leave === 'Stop') controller.abort()
            lost.resolve()
            await expect(sending).resolves.toBe(false)
            expect(h.status()).toMatchObject({ phase: 'cancelled', dispatch: 'none' })
            expect(seen).toEqual(shown ? [await interruptedText('interrupted')] : [])
        } finally {
            unsubscribe()
            lost.resolve()
            await sending.catch(() => {})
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

    it('draws what the scripts of a send asked for once, after their writes are adopted', async () => {
        const h = await fixture({ messageCount: 2 })
        const { ReloadChatPointer, ScriptDisplayRebuildPointer } = h.current.stores
        const rows = () => ({ ...get(ReloadChatPointer) }) as Record<string, number>
        const [all, before] = [get(ScriptDisplayRebuildPointer), rows()]
        const drawn = (index: string) => (rows()[index] ?? 0) - (before[index] ?? 0)
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            h.setRedraws({ count: 3, rows: ['7', 900] })
            h.refreshStatus()
            await h.pending()
            expect([drawn('7'), drawn('900')]).toEqual([1, 1])
            expect(h.observedRedraws()).toBe(3)
            const adopted: number[] = []
            const unsubscribe = ReloadChatPointer.subscribe(() => {
                if (drawn('901')) adopted.push(h.runtime.getActiveConversationViewportSource()!.snapshot().totalMessages)
            })
            // The row the page drew before comes again, behind a new one.
            h.setRedraws({ count: 5, rows: ['7', 901, 900] })
            await h.finish()
            await expect(sending).resolves.toBe(true)
            unsubscribe()
            expect([drawn('7'), drawn('900'), drawn('901')]).toEqual([1, 2, 1])
            expect(adopted[0]).toBe(3)
            expect(get(ScriptDisplayRebuildPointer)).toBe(all)
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        { phase: 'stale', result: false, message: 'generationConversationChanged', choices: true },
        // The output trigger of a reply without choices removed the last message.
        { phase: 'stale', result: false, message: null, choices: false },
        { phase: 'interrupted', result: 'interrupted', message: null, choices: true },
    ] as const)('shows a native run that ended $phase without sending again (choices=$choices)', async ({ phase, result, message, choices }) => {
        const h = await fixture()
        const { language } = await import('../../lang')
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const provider = h.stubProvider()
        const sending = h.sendChat({ nativeIntent: 'ordinary' }).catch((error: Error) => error.message)
        await h.pending()
        if (choices) await h.finish(phase, false)
        else h.finishEmptyChoices(undefined, 'stale')
        // TS alerts a reply the conversation lost and returns false; an interrupted run has no TS counterpart.
        expect(await sending).toBe(result && await interruptedText(result))
        expect(get(alerts)).toMatchObject(message ? { type: 'error', msg: language[message] } : { type: 'none' })
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    })

    // The provider is paid, so the core keeps the reply and fails the one step it asked this page for.
    it.each([
        { name: 'a plugin handler', plugin: true, shown: true },
        { name: 'the page calls of a script', shown: true },
        { name: 'the page calls of a script when the first release is lost', lostReleases: 3, shown: true },
        { name: 'the page calls of a script when no release arrives', lostReleases: 6, shown: true },
        { name: 'a request that leaves just after the page asked', unseen: 'late', shown: true },
        { name: 'a request whose status the page cannot read', unseen: 'unreadable', shown: true },
        { name: 'a request that the core cannot be asked about', unseen: 'unreadable', lostCancels: 6, shown: true },
        { name: 'the page calls of the IGP prompt', field: 'renderer', shown: true },
        { name: 'a reply that needs nothing more from the page', completes: true, shown: false },
        { name: 'a send that Stop ended', leave: 'Stop', shown: false },
        { name: 'a chat the user left', leave: 'switch', shown: false },
        { name: 'a closing page', leave: 'close', shown: false },
        { name: 'a closing page that hears of the lost step first', leave: 'close', early: true, shown: false },
    ] as const)('keeps the paid reply when the core refuses the exchange for $name (shown=$shown)', async ({ plugin, leave, lostReleases = 0, lostCancels = 0, completes, early, unseen, field = 'lost', shown }: {
        name: string, plugin?: true, leave?: 'Stop' | 'switch' | 'close', lostReleases?: number, lostCancels?: number, completes?: true, early?: true,
        unseen?: 'late' | 'unreadable', field?: 'lost' | 'renderer', shown: boolean }) => {
        const h = await fixture({ messageCount: 2 })
        const { changeChatTo } = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: string[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type === 'error') seen.push(alert.msg) })
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const replacer = (messages: OpenAIChat[]) => messages
        if (plugin) api.addRisuReplacer('afterRequest', replacer)
        else h.options.pageCalls = true
        const left = deferred<void>()
        let refusals = 0
        h.options.onHostExchange = async ({ serve }) => {
            if (!serve) return new Promise<never>(() => {})
            await left.promise
            refusals++
            if (leave !== 'switch') throw { code: 'validation', message: 'native-generation:host-consumer-limit' }
            return { state: 'call', id: '1', call: { kind: 'luaAvatar', avatar: 'character', characterId, preparing: true } }
        }
        h.options.onReleasePlugins = () => { if (h.releases() <= lostReleases) throw new Error('Synthetic lost release') }
        h.options.failure = field === 'lost'
            ? { category: 'plugin', stage: 'output', field, httpStatus: null, sdkMessage: 'Plugin sandbox terminated' }
            : { category: 'interrupted', stage: 'igp', field, httpStatus: null, sdkMessage: null }
        const observed = deferred<void>()
        if (unseen) {
            h.options.onIssued = () => observed.promise
            h.options.rejectCancellations = lostCancels
            h.options.onStatus = () => {
                if (unseen === 'late') return { ...h.status(), dispatch: 'none' }
                throw new Error('Synthetic unreadable status')
            }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            if (unseen) await vi.waitFor(() => expect(h.status().dispatch).toBe('issued'))
            else await h.pending()
            if (leave === 'switch') await expect(changeChatTo(other)).resolves.toBe(true)
            if (leave === 'Stop') {
                h.options.holdCancellation = true
                controller.abort()
                await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            }
            if (leave === 'close') window.dispatchEvent(new Event('pagehide'))
            left.resolve()
            // The next document takes over from a closing page. The core gives up a page whose release never arrives.
            if (leave === 'close') await vi.waitFor(() => expect(refusals).toBe(early ? 1 : 3))
            else await vi.waitFor(() => expect(h.releases()).toBe(Math.min(lostReleases + 1, 6)), { timeout: 5_000 })
            expect(h.cancelReasons).toEqual(leave === 'Stop' ? ['user'] : [])
            h.options.onStatus = undefined
            observed.resolve()
            if (unseen) await h.pending()
            if (leave !== 'Stop') await h.finish(!completes)
            h.options.holdCancellation = false
            h.releaseCancellation()
            await expect(sending).resolves.toBe(!!completes)
            expect(seen).toEqual(shown ? [await interruptedText('native-generation:host-consumer-limit')] : [])
            if (leave !== 'Stop') expect(await h.storedReply()).toBe('Synthetic native reply')
            if (leave === 'close') expect(h.releases()).toBe(0)
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
        } finally {
            unsubscribe()
            h.options.onStatus = undefined
            observed.resolve()
            left.resolve()
            h.options.holdCancellation = false
            h.releaseCancellation()
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            api.removeRisuReplacer('afterRequest', replacer)
        }
    })

    it.each([true, false])('Stop cancels without fallback (before execute=%s)', async before => {
        const h = await fixture()
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const events = await observeChatOutput()
        const controller = new AbortController()
        if (before) h.options.onReserve = () => controller.abort()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        if (!before) {
            await h.pending()
            h.options.rejectCancellations = 2
            controller.abort()
            try {
                await vi.waitFor(() => expect(h.commands.filter(command => command === 'native_generation_cancel')).toHaveLength(2))
                h.refreshStatus()
                await vi.waitFor(() => expect(h.status().cancelDecision, 'Stop did not reach the owner after status refresh').toBe('user'))
            } finally {
                if (h.status().phase === 'running') await h.finish('interrupted', false)
                await sending.catch(() => {})
            }
        }
        await expect(sending).resolves.toBe(false)
        expect(h.cancelReasons).toContain('user')
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(before ? 0 : 1)
        expect(await h.storedReply()).toBeUndefined()
        expect(events).toEqual([])
        expect(get(alerts).type).toBe('none')
    })

    it.each([false, true])('a Stop tells where its chat was at the press, also when it is sent again (left before=%s)', async left => {
        const h = await fixture()
        const { watchNativeLiveReplyTarget } = await import('./nativeLiveReply.svelte')
        vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const unwatch = watchNativeLiveReplyTarget(characterId, conversationId)
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await h.pending()
            h.options.rejectCancellations = 2
            const sent: unknown[] = []
            h.options.onCancel = ({ reason, onScreen }) => {
                sent.push({ reason, onScreen })
                unwatch()
            }
            if (left) unwatch()
            controller.abort()
            await vi.waitFor(() => expect(sent).toHaveLength(2))
            h.refreshStatus()
            await vi.waitFor(() => expect(sent).toHaveLength(3))
            const press = { reason: 'user', onScreen: !left }
            expect(sent).toEqual([press, press, press])
        } finally {
            unwatch()
            h.refreshStatus()
            await sending.catch(() => {})
        }
    })

    it('closes a running native owner and clears its navigation allowance after settlement', async () => {
        const h = await fixture()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        await h.pending()
        const closing = h.runtime.closeNativeGenerations(CLOSE_BOUND)
        await expect(sending).resolves.toBe(false)
        await expect(closing).resolves.toMatchObject({ fenced: [] })
        expect(h.cancelReasons).toEqual(['lifecycle'])
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    })

    it.each(['requested', 'absent', 'hidden'] as const)('resends a native output trigger once while its page owns the send (%s)', async mode => {
        const h = await fixture({ messageCount: 2 })
        h.database.notification = true
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        const resend = mode === 'requested'
        const emotionRequests: [string, boolean][] = []
        h.options.onEmotion = async (ticket, names) => { emotionRequests.push([ticket.sequence, names !== null]); return {} }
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
            expect(emotionRequests).toEqual(resend ? [['1', false], ['2', true]] : [['1', mode === 'absent']])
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

    it.each([false, true])('completes one chat-screen Send through two native Continue rounds (HypaV3=%s)', async hypaV3 => {
        const h = await fixture({ messageCount: 2, realChat: true, hypaV3 })
        h.database.autoContinueMinTokens = 20
        h.database.autoContinueChat = true
        h.database.notification = true
        h.database.ttsAutoSpeech = true
        const spoken: string[] = []
        await stubSpeech(h, spoken)
        const emotionRequests: [string, boolean][] = []
        h.options.onEmotion = async (ticket, names) => { emotionRequests.push([ticket.sequence, names !== null]); return {} }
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
            expect(emotionRequests).toEqual([['1', false], ['2', false], ['3', true]])
            expect(h.reserveRequests.map(request => request.host.emotionMiniLM)).toEqual([true, true, true])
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
        h.database.aiModel = 'claude-sonnet-4-6'
        h.database.useStreaming = false
        const provider = stubClaudeProvider()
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
            expect(provider).not.toHaveBeenCalled()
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
        { streaming: false, speech: true, stored: 'Stored by the trigger.', order: ['speak Scripted reply.', 'speak Second reply.', 'trigger', 'listener Stored by the trigger.'], change: 'waiting trigger' },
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
        const spoken = streaming ? [{ text: 'Raw reply.', streamed: true }]
            : [{ text: 'Scripted reply.', streamed: false }, { text: 'Second reply.', streamed: false }]
        if (change === 'waiting trigger') {
            await h.publishCheckpoint('Scripted reply.', spoken)
            await vi.waitFor(() => expect(log).toHaveLength(2))
            await h.pending()
            log.push('trigger')
        }
        await h.finish(change === 'failure', true, streaming ? 'Scripted reply.' : 'Stored by the trigger.', undefined, spoken)
        if (change === 'failure') await expect(sending).rejects.toThrow('Synthetic provider failure')
        else await expect(sending).resolves.toBe(true)
        expect(await h.storedReply()).toBe(stored)
        expect(log).toEqual(order)
        expect((await leftOutNotice())?.items).toEqual(change === 'navigation' ? ['speech'] : undefined)
    })

    // Both routes speak a stream after a chat output listener that edits another row through the plugin API and keeps
    // the reply row, and neither speaks once the stored reply row was replaced during the listeners.
    it.each([
        { route: 'native', edit: 'none' },
        { route: 'native', edit: 'other' }, { route: 'IGP', edit: 'other' },
        { route: 'native', edit: 'replaced' },
    ] as const)('speaks a streamed $route reply after a listener that edits the chat (edit=$edit)', async ({ route, edit }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = true
        h.database.ttsAutoSpeech = true
        const log: string[] = []
        await stubSpeech(h, log)
        const runtime = h.runtime
        const emotionRuns: boolean[] = []
        if (route === 'native') h.options.onEmotion = async (_, names) => { emotionRuns.push(names !== null); return {} }
        const access = await pluginAccess(h, 'speech-listener')
        await observeChatOutput('current', async event => {
            log.push(`listener ${event.chat.message[event.messageIndex].data}`)
            if (edit === 'replaced') {
                // Another writer than the plugin.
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
                await access.setChatToIndex(index, page, chat, call)
            }
        })
        try {
            h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
            const deliver = route === 'IGP' ? holdIgp(h) : undefined
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            const speech = [{ text: 'Raw reply.', streamed: true }]
            await deliver?.('Raw reply.', speech)
            await h.finish(false, true, 'Raw reply.', undefined, speech)
            const sent = await sending
            await runtime.flushPendingDataLocally('speech-listener')
            const stored = (await h.current.raw.readConversation(characterId, conversationId))!.value.message
            expect(log).toEqual(edit === 'replaced' ? ['listener Raw reply.'] : ['listener Raw reply.', 'speak Raw reply.'])
            expect(stored.at(-1)).toMatchObject(edit === 'replaced' ? { chatId: 'replacement' } : { role: 'char', data: 'Raw reply.' })
            if (route === 'native') expect(emotionRuns).toEqual([edit !== 'replaced'])
            if (edit !== 'replaced') expect(sent).toBe(true)
            expect(stored[0].data).toBe(edit === 'other' ? 'Edited by the listener.' : 'Synthetic interaction row 0')
            expect(h.cancelReasons).toEqual([])
        } finally {
            access.closeReadBaselines()
        }
    })

    // Everything that follows a reply is on. A reply names what of it did not run after its chat was left.
    it.each<{ name: string; items: string[]; to?: 'back' | 'stays' | 'home' | 'character' | 'mobile'; earlier?: true; provider?: string; followUp?: 'continue' | 'done'; resend?: true; image?: true; suggestions?: true; reported?: false; held?: true; failed?: true; stop?: true }>([
        { name: 'automatic Continue, the picture and the suggestions', followUp: 'continue', image: true, suggestions: true, items: ['continue', 'image', 'suggestions'] },
        { name: 'the resend of a trigger', resend: true, items: ['resend'] },
        { name: 'the picture and the suggestions', image: true, suggestions: true, items: ['image', 'suggestions'] },
        { name: 'the suggestions of a finished Continue', followUp: 'done', suggestions: true, items: ['suggestions'] },
        { name: 'the suggestions behind another character', to: 'character', suggestions: true, items: ['suggestions'] },
        { name: 'no suggestions that the chat asks for when it opens from the home screen', to: 'home', suggestions: true, items: [] },
        { name: 'no suggestions that the chat asks for when it opens in the mobile layout', to: 'mobile', suggestions: true, items: [] },
        { name: 'the suggestions that earlier ones keep away', to: 'home', suggestions: true, earlier: true, items: ['suggestions'] },
        { name: 'automatic Continue alone behind the home screen', to: 'home', followUp: 'continue', suggestions: true, items: ['continue'] },
        { name: 'no picture without a provider', image: true, provider: '', items: [] },
        { name: 'nothing that the open chat still gets', to: 'back', suggestions: true, items: [] },
        { name: 'nothing that this send never gets', suggestions: true, reported: false, items: [] },
        { name: 'nothing without follow-up work', items: [] },
        { name: 'nothing after a failure', failed: true, image: true, suggestions: true, held: true, items: [] },
        { name: 'nothing after a Stop', stop: true, followUp: 'continue', image: true, suggestions: true, held: true, items: [] },
        { name: 'nothing while the chat stays open', to: 'stays', image: true, suggestions: true, items: [] },
    ])('names $name when the chat was left during the reply', async ({ items, to, earlier, provider, followUp, resend, image, suggestions, reported = true, held, failed, stop }) => {
        const otherCharacter = 'synthetic-navigation-owner'
        const h = await fixture({ messageCount: 2, extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        h.database.autoContinueChat = !!followUp
        h.database.useAutoSuggestions = !!suggestions
        if (image) {
            await enableImageView(h)
            if (provider !== undefined) h.database.sdProvider = provider
            h.options.onEmotion = async () => ({})
        }
        const { changeChatTo } = await import('../globalApi.svelte')
        const { MobileGUI } = await import('../gui/mobileGui')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        MobileGUI.set(to === 'mobile')
        onTestFinished(() => MobileGUI.set(false))
        const { name, chats, chatPage } = h.current.selected()
        if (earlier) chats[chatPage].suggestMessages = ['Synthetic earlier suggestion']
        const chat = chats[chatPage].name
        const { beginGenerationEndRun } = await import('./generationEnd')
        const run = beginGenerationEndRun({ characterId, conversationId })
        if (held) onTestFinished((await import('./leftFollowUps')).holdFollowUp('autopilot'))
        const controller = new AbortController()
        const send = () => h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        const sending = (reported ? run.capture(send) : send()).catch((error: Error) => error)
        await h.pending()
        // The home button is closed during a reply. Another device can remove the character that was opened meanwhile.
        if (to === 'home') h.current.stores.selectedCharID.set(-1)
        else if (to === 'character') {
            const index = h.current.database.getDatabase().characters.findIndex(value => value.chaId === otherCharacter)
            await expect(h.current.characters.changeChar(index)).resolves.toBe(true)
        } else if (to !== 'stays') await expect(changeChatTo(other)).resolves.toBe(true)
        if (to === 'back') await expect(changeChatTo(conversationId)).resolves.toBe(true)
        if (stop) {
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
        }
        if (h.status().phase === 'running') await h.finish(!!failed, !failed, undefined,
            followUp && { kind: 'continue', usedContinueTokens: 8, unfinished: followUp === 'continue' }, undefined, resend)
        await sending
        expect(h.reserveRequests).toHaveLength(1)
        expect(await leftOutNotice()).toEqual(items.length ? { name: `${name} · ${chat}`, items } : null)
    })

    it.each([
        { reply: 'kept', items: ['speech', 'resend', 'image'] },
        { reply: 'replaced', items: undefined },
    ])('names what follows a reply that a listener has $reply after its chat was left', async ({ reply, items }) => {
        const otherCharacter = 'synthetic-navigation-owner'
        const h = await fixture({ messageCount: 2, extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        h.database.useStreaming = true
        h.database.ttsAutoSpeech = true
        await stubSpeech(h, [])
        await enableImageView(h)
        h.options.onEmotion = async () => ({})
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const indexOf = (id: string) => h.current.database.getDatabase().characters.findIndex(value => value.chaId === id)
        const access = await pluginAccess(h, 'left-listener')
        let heard = 0
        await observeChatOutput('current', async event => {
            heard++
            if (reply === 'kept') return
            const call = { pluginName: 'left-listener', signal: new AbortController().signal }
            const index = indexOf(characterId)
            const chat = (await access.getChatFromIndex(index, 0, call))!
            chat.message[event.messageIndex] = { chatId: 'replacement', role: 'char', data: 'Another reply.' }
            await access.setChatToIndex(index, 0, chat, call)
        })
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            await expect(h.current.characters.changeChar(indexOf(otherCharacter))).resolves.toBe(true)
            await h.finish(false, true, 'Raw reply.', undefined, [{ text: 'Raw reply.', streamed: true }], true)
            await expect(sending).resolves.toBe(false)
            expect(heard).toBe(1)
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message.at(-1)?.chatId === 'replacement').toBe(reply === 'replaced')
            expect((await leftOutNotice())?.items).toEqual(items)
        } finally {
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
            expect((await leftOutNotice())?.items).toEqual(reason === 'navigation' ? ['continue'] : undefined)
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('continues the message an output trigger left after the reply', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await h.finish('checkpoint', true, 'Synthetic unfinished reply')
            await h.appendRow({ chatId: 'trigger-row', role: 'char', data: 'Added by the trigger' })
            await h.finish(false, false, undefined, { kind: 'continue', usedContinueTokens: 8, unfinished: true })
            await Promise.race([h.pending(), sending])
            expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' },
                { kind: 'continue', usedContinueTokens: 8, parentTicket: { epoch: '1', sequence: '1' } }])
            await h.finish(false, true, 'Added by the trigger and continued.')
            await expect(sending).resolves.toBe(true)
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it('goes on with an unfinished reply when a commit comes between the pause and the look at its message', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        const read = h.runtime.store.readConversationWindow.bind(h.runtime.store)
        let left: number | undefined
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            vi.spyOn(h.runtime.store, 'readConversationWindow').mockImplementation(async input => {
                if (left === undefined && input.limit === 1 && input.before === 0 && input.after === 0) {
                    left = (await h.current.raw.commit({ expectedRevision: h.runtime.revision, unitMutations: [
                        { type: 'set', key: '["root","statics"]', value: { ...h.database.statics, messages: 41 } }] })).revision
                }
                return read(input)
            })
            await h.finish(false, true, 'Synthetic unfinished reply', { kind: 'continue', usedContinueTokens: 8, unfinished: true })
            await Promise.race([h.pending(), sending])
            expect(left).toBeDefined()
            expect(h.reserveRequests.map(request => request.intent.kind)).toEqual(['ordinary', 'continue'])
            expect(h.reserveRequests[1].expectedRevision).toBe(left)
            await h.finish(false, true, 'Synthetic unfinished reply that goes on.')
            await expect(sending).resolves.toBe(true)
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each(['refused', 'stale', 'failed', 'failed after a Claude override', 'stopped'] as const)('keeps native ownership boundaries when the next round is %s', async outcome => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        h.database.notification = true
        const controller = new AbortController()
        const { unsupportedReplyMessage } = await import('./nativeRefusalMessage')
        const provider = h.stubProvider()
        const switched = outcome === 'failed after a Claude override'
        if (switched) {
            stubClaudeProvider()
            await observeChatOutput('current', () => {
                const db = h.current.database.getDatabase()
                db.useStreaming = false
                db.seperateModelsForAxModels = true
                Object.assign(db.seperateModels, { model: 'claude-sonnet-4-6' })
            })
        }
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
            if (outcome === 'failed' || switched) {
                await Promise.race([h.pending(), sending])
                expect(h.status().phase).toBe('running')
                await h.finish(true, false)
                if (switched) {
                    await expect(sending).resolves.toBe(false)
                    expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: 'Synthetic provider failure' })
                    expect(tauriFetch).not.toHaveBeenCalled()
                } else await expect(sending).rejects.toThrow('Synthetic provider failure')
            } else {
                if (outcome === 'stopped') {
                    await h.pending()
                    controller.abort()
                }
                await expect(sending).resolves.toBe(false)
            }
            expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' },
                { kind: 'continue', usedContinueTokens: 8, parentTicket: { epoch: '1', sequence: '1' } }])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(
                outcome === 'refused' || outcome === 'stale' ? 1 : 2,
            )
            expect(h.cancelReasons).toEqual(outcome === 'stopped' ? ['user'] : [])
            if (outcome === 'refused') expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: unsupportedReplyMessage('sendMode.continue') })
            expect(provider).not.toHaveBeenCalled()
            expect(await h.lastStoredMessage()).toMatchObject({ data: base })
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify')).toEqual([])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        { changed: 'id', resend: true },
        { changed: 'text', resend: true },
        { changed: 'id', resend: false },
    ] as const)('sends nothing more when a callback changes the committed tail (changed=$changed, resend=$resend)', async ({ changed, resend }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.autoContinueChat = true
        const provider = h.stubProvider()
        const before = h.runtime.getNavigationGeneration()
        let changedAt: number | undefined
        const base = 'Synthetic unfinished reply'
        const replacement = { chatId: changed === 'id' ? 'replacement-tail' : 'native-answer', data: 'Another reply.', role: 'char' } satisfies Message
        await observeChatOutput('current', async event => {
            if (event.chat.message[event.messageIndex].chatId !== 'native-answer') return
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
            await expect(sending).resolves.toBe(false)
            expect(changedAt).toBe(before)
            expect(h.reserveRequests).toHaveLength(1)
            expect(provider).not.toHaveBeenCalled()
            expect(await h.lastStoredMessage()).toMatchObject(replacement)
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
    ] as const)('ends a refused $mode from the chat screen and keeps the chat (composer=$composer)', async ({ mode, composer }) => {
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

        await h.whenSent('native_generation_reserve_ollama')
        await whenStore(doingChat, busy => !busy)
        expect(provider).not.toHaveBeenCalled()
        await expectRefused(h, h.options.unsupported)
        expect(h.reserveRequests.map(request => JSON.parse(JSON.stringify(request.intent)))).toEqual([
            { kind: mode === 'continue' ? 'continue' : 'ordinary' },
        ])
        expect(rerollPhaseAtReservation).toBe(mode === 'reroll' ? 'generating' : undefined)
        expect(h.commands).toEqual([...composer ? ['native_script_input'] : [], 'native_generation_host_init', 'native_generation_reserve_ollama'])
        const output = await h.lastStoredMessage()
        if (mode === 'continue') {
            expect(countsAtReservation).not.toContain('Synthetic interaction row 1')
        }
        expect(output).toMatchObject(composer ? { data: composer, role: 'user' } : { data: 'Synthetic interaction row 1', role: 'char' })
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.conversation.rerollRecovery).toBeUndefined()
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))?.value.totalMessages).toBe(composer ? 3 : 2)
    })

    it.each([
        { commit: false, frames: true, earlier: false },
        { commit: true, frames: true, earlier: false },
        { commit: true, frames: false, earlier: false },
        { commit: true, frames: false, earlier: true },
        { commit: true, frames: 'terminal', earlier: false },
    ])('keeps the last message editor and its draft while acknowledging hidden Continue frames (windowed commit=$commit, frames=$frames, earlier=$earlier)', async ({ commit, frames, earlier }) => {
        const h = await fixture({ messageCount: 2, realChat: true })
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { startNativeLiveReply } = await import('./nativeLiveReply.svelte')
        vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const target = document.createElement('div')
        document.body.append(target)
        const base = await h.lastStoredMessage()
        const lease = commit ? null : await h.runtime.acquireCompleteConversation('test-complete-selection', h.runtime.captureSelectedConversationTarget()!)
        const { doingChat } = await import('./generationState')
        const first = deferred<NativeGenerationStreamUpdate>()
        const closed = { sequence: '0', keep: 0, append: '', closed: true } satisfies NativeGenerationStreamUpdate
        let acknowledged: string | undefined | null = null
        const acknowledgedAll = deferred<string>()
        const read = async (have: string | undefined): Promise<NativeGenerationStreamUpdate> => {
            acknowledged = have
            if (!have) return first.promise
            if (have === '1') return { sequence: '2', keep: 0, append: base.data + ' again', closed: false }
            acknowledgedAll.resolve(have)
            return closed
        }
        let release: (() => void) | undefined
        try {
            h.database.useSayNothing = false
            h.database.useStreaming = true
            const device = await import('../storage/deviceSettings')
            device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
            mounted = h.current.svelte.mount(DefaultChatScreen, { target })
            if (commit) {
                if (frames === 'terminal') h.options.terminalOnlyContinue = true
                else h.options.onStream = read
                await clickContinue(target)
                await h.pending()
                expect(h.runtime.getActiveConversationSession()).toBeNull()
            } else {
                release = startNativeLiveReply({
                    ticket: h.ticket, characterId, conversationId, messageId: base.chatId!, continuedMessageId: base.chatId!,
                    time: 42, deferDisplay: false,
                }, 'off', (_ticket, have) => read(have))
            }
            if (frames === 'terminal') {
                expect(h.status()).toMatchObject({ streaming: false, messageId: base.chatId, continuedMessageId: base.chatId })
            } else await vi.waitFor(() => expect(acknowledged).toBeUndefined())
            const row = await vi.waitFor(() => {
                const element = target.querySelector<HTMLElement>(`.risu-chat[data-chat-id="${earlier ? 'interaction-0' : base.chatId}"]`)
                expect(element?.querySelector('.button-icon-edit')).toBeTruthy()
                return element!
            })
            const edit = () => row.querySelector<HTMLButtonElement>('.button-icon-edit')!.click()
            row.querySelector<HTMLButtonElement>('.button-icon-edit')!.focus()
            edit()
            await h.current.svelte.tick()
            const editor = row.querySelector<HTMLTextAreaElement>('textarea')!
            editor.value = 'Draft typed before the first frame'
            editor.dispatchEvent(new Event('input', { bubbles: true }))
            if (frames === true) {
                first.resolve({ sequence: '1', keep: 0, append: base.data + ' continued', closed: false })
                expect(await acknowledgedAll.promise).toBe('2')
            }
            expect(editor.isConnected).toBe(true)
            expect(editor.value).toBe('Draft typed before the first frame')
            if (commit) {
                const final = base.data + ' again'
                await h.finish(false, true, final)
                await vi.waitFor(() => expect(get(doingChat)).toBe(false))
                if (frames === 'terminal') expect(h.commands).not.toContain('native_generation_stream')
                await vi.waitFor(() => expect(h.runtime.getActiveConversationViewportSource()?.snapshot().rowAt(1)?.message.data).toBe(final))
                expect(editor.isConnected).toBe(true)
                if (!earlier) {
                    edit()
                    const { language } = await import('../../lang')
                    await vi.waitFor(() => expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'toast', msg: language.chatMessageActionFailed }))
                }
                expect(editor.isConnected).toBe(true)
                expect(editor.value).toBe('Draft typed before the first frame')
                expect(await h.lastStoredMessage()).toMatchObject({ chatId: base.chatId, data: final })
                return
            }
            release!()
            await h.current.svelte.tick()
            edit()
            await vi.waitFor(() => expect(editor.isConnected).toBe(false))
            expect(await h.lastStoredMessage()).toMatchObject({ chatId: base.chatId, data: 'Draft typed before the first frame' })
        } finally {
            first.resolve(closed)
            release?.()
            lease?.release()
            if (commit && h.status().phase === 'running') await h.finish(true, false)
        }
    })

    it.each([
        { to: 'chat', from: 'the first text', end: 'stored' },
        { to: 'chat', from: 'no text yet', end: 'stored' },
        { to: 'chat', from: 'the first text', end: 'stopped' },
        { to: 'character', from: 'the first text', end: 'stored' },
        // A send that outlived its page cannot mark the new page busy while a file picker is open.
        { to: 'chat', from: 'a restored page', end: 'stored' },
    ] as const)('shows a streamed reply again after the user left its chat for another $to (left at $from, $end)', async ({ to, from, end }) => {
        const otherCharacter = 'synthetic-navigation-owner'
        const h = await fixture({ messageCount: 6, realChat: true, extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        Object.assign(h.database, { useStreaming: true, streamingDisplayOptimizationMode: 'balanced' })
        vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const { changeChatTo } = await import('../globalApi.svelte')
        const { doingChat } = await import('./generationState')
        const { withLibraryFileSelection } = await import('../storage/libraryFileOperation')
        const { isConversationSummaryStub } = await import('../storage/conversationResidency')
        const { isCatalogCharacterStub } = await import('../storage/workingSetCatalog')
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const otherConversation = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)

        const texts = ['', 'Streamed one', 'Streamed one two', 'Streamed one two three']
        let sequence = 0
        let written = deferred<void>()
        h.options.onStream = async have => {
            if (Number(have ?? 0) >= sequence) await written.promise
            return { sequence: String(sequence), keep: 0, append: texts[sequence], closed: false }
        }
        const write = () => {
            sequence++
            written.resolve()
            written = deferred<void>()
        }
        const characters = () => h.current.database.getDatabase().characters
        const open = (id: string) => h.current.characters.changeChar(characters().findIndex(value => value.chaId === id))
        const leave = async () => {
            expect(await (to === 'chat' ? changeChatTo(otherConversation) : open(otherCharacter))).toBe(true)
            // The page must not hold the history of a chat that is no longer open.
            const owner = characters().find(value => value.chaId === characterId)!
            if (to === 'chat') expect(isConversationSummaryStub(owner.chats.find(chat => chat.id === conversationId)!)).toBe(true)
            else expect(isCatalogCharacterStub(owner)).toBe(true)
        }
        const back = async () => expect(await (to === 'chat' ? changeChatTo(conversationId) : open(characterId))).toBe(true)
        const target = document.createElement('div')
        document.body.append(target)
        const tail = () => target.querySelector<HTMLElement>('.risu-chat[data-chat-index="6"]')?.textContent
        const controller = new AbortController()
        const picked = deferred<void>()
        const restored = from === 'a restored page'
        const picking = restored ? withLibraryFileSelection(() => picked.promise) : undefined
        let sending: Promise<unknown> | undefined
        try {
            if (from !== 'no text yet') write()
            if (restored) {
                await h.restoreRunningTicketWithLuaNotices()
                expect(await open(characterId)).toBe(true)
                expect(await changeChatTo(conversationId)).toBe(true)
            } else sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
            mounted = h.current.svelte.mount(DefaultChatScreen, { target })
            await h.pending()
            expect(get(doingChat)).toBe(!restored)
            if (from !== 'no text yet') await vi.waitFor(() => expect(tail()).toContain('Streamed one'))
            await leave()
            write()
            await back()
            await vi.waitFor(() => expect(tail()).toContain(texts[sequence]))
            write()
            await vi.waitFor(() => expect(tail()).toContain(texts[sequence]))
            await leave()
            if (end === 'stopped') controller.abort()
            else await h.finish(false, true, 'Stored reply')
            await expectGenerationReleased(h)
            await sending
            await back()
            if (end === 'stopped') {
                await vi.waitFor(() => expect(target.querySelector('.risu-chat[data-chat-index="5"]')).not.toBeNull())
                expect(tail()).toBeUndefined()
            } else await vi.waitFor(() => expect(tail()).toContain('Stored reply'))
            expect(target.textContent).not.toContain('Streamed')
            await leave()
        } finally {
            picked.resolve()
            await picking
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending?.catch(() => {})
        }
    })

    it('opens request info for the delivered character reply during windowed Continue', async () => {
        const h = await fixture({ messageCount: 2, realChat: true })
        const base = await h.lastStoredMessage()
        const generationInfo = { model: 'ollama-hosted', generationId: 'original-request', inputTokens: 71 }
        const editor = await h.runtime.captureWindowedMessageMutation(h.runtime.captureSelectedConversationTarget()!, 1, base)
        try {
            expect(editor!.applyRange(0, 1, [{ ...base, generationInfo }], 'edit')).toBe(true)
        } finally { editor?.release() }
        await h.runtime.flushPendingDataLocally('continue-request-info')
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1.5 })
        Object.assign(h.database, { theme: '', requestInfoInsideChat: true, useSayNothing: false,
            useStreaming: true, streamingDeferDisplayProcessing: true })
        vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { alertGenerationInfoStore } = await import('../alert')
        const { getModelInfo } = await import('../model/modellist')
        const { capitalize } = await import('../util')
        const { doingChat } = await import('./generationState')
        const delivered = base.data + ' continued'
        h.options.onStream = async () => ({ sequence: '1', keep: 0, append: delivered, closed: true })
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        try {
            await clickContinue(target)
            await h.pending()
            const row = await vi.waitFor(() => {
                const live = target.querySelector<HTMLElement>(`[data-native-live-reply="${base.chatId}"] .risu-chat`)
                expect(live?.textContent).toContain(delivered)
                return live!
            })
            expect(h.runtime.getSelectedConversationMode()).toBe('windowed')
            const label = capitalize(getModelInfo(generationInfo.model).shortName)
            const info = [...row.querySelectorAll('button')].find(button => button.textContent?.trim() === label)
            info!.click()
            expect(get(alertGenerationInfoStore)).toMatchObject({
                idx: 1, genInfo: generationInfo, message: { ...base, generationInfo, data: delivered },
            })
            expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'requestdata', msg: generationInfo.generationId })
        } finally {
            h.current.stores.alertStore.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish(false, true, delivered)
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
        }
    })

    it('streams manual and automatic Continue in the same user row and keeps the partial on Stop', async () => {
        const h = await fixture({ messageCount: 2, realChat: true })
        h.database.useSayNothing = false
        h.database.username = 'Synthetic speaker'
        h.database.useStreaming = true
        h.database.streamingDisplayOptimizationMode = 'balanced'
        h.database.streamingDeferDisplayProcessing = false
        h.database.autoContinueMinTokens = 20
        vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
        const provider = h.stubProvider()
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { doingChat } = await import('./generationState')
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        // The menu continues a user row only when it also submits the draft that creates the row.
        const draft = 'Synthetic Continue input'
        const input = target.querySelector<HTMLTextAreaElement>('textarea.input-text')!
        input.value = draft
        input.dispatchEvent(new Event('input', { bubbles: true }))
        let base!: Message
        const first = draft + ' continued'
        const partial = first + ' again'
        const raw = partial + ' {{random::today::tomorrow}}'
        const prepared = partial + ' today'
        const close = deferred<NativeGenerationStreamUpdate>()
        let acknowledged: string | undefined
        h.options.onStream = async have => {
            if (have) {
                acknowledged = have
                return close.promise
            }
            const manual = h.status().ticket.sequence === '1'
            return { sequence: manual ? '1' : '7', keep: 0, append: manual ? first : raw, closed: manual }
        }
        const invoke = boundary.invoke.getMockImplementation()!
        const frames: { context: unknown, text?: string, live?: boolean, result?: unknown }[] = []
        let preparation: Record<string, unknown> | undefined
        boundary.invoke.mockImplementation(async (command, args) => {
            if (command === 'render_display_epoch') return 17
            if (command === 'render_display_resume') {
                const { session, reply } = args
                const frame = frames[session - 1]
                if (!frame) return invoke(command, args)
                if (reply.kind === 'runScripts') {
                    frame.live = reply.live
                    return { session, step: { kind: 'scriptStep', value: {
                        kind: 'done', text: frame.text ?? first, edits: [], emotions: [], reads: [], untracked: false,
                    } } }
                }
                frame.result = reply
                return { session: null, step: { kind: 'done', trim: false, registrations: [],
                    html: reply.text ?? first, styleHistory: false } }
            }
            const request = args?.request
            if (!request?.context?.live) return invoke(command, args)
            if (command === 'render_display_prepare') {
                if (preparation) return { text: partial + ' tomorrow', reads: [], untracked: false }
                preparation = request
                // Reload the same stored row while its replacement is waiting for the first CBS pass.
                await h.runtime.getActiveConversationViewportSource()!.ensureRange({ startIndex: 2, limit: 1, reason: 'viewport' })
                return { text: prepared, reads: [], untracked: false }
            }
            if (command === 'render_display_start') {
                const session = frames.push({ context: request.context, text: request.text })
                return { session, step: { kind: 'scripts', text: request.text ?? first } }
            }
            return invoke(command, args)
        })
        const delivery = (sequence: string) => ({
            characterId, conversationId, chatId: base.chatId, totalMessages: 3, index: 2,
            live: { ticket: h.status().ticket, sequence, replaceTail: true },
        })
        const row = () => target.querySelector<HTMLElement>(`.risu-chat[data-chat-id="${base.chatId}"]`)
        try {
            const displayed = (text: string) => vi.waitFor(() => {
                expect(target.querySelectorAll('.risu-chat[data-chat-index="2"]')).toHaveLength(1)
                expect(target.querySelector('.risu-chat[data-chat-index="3"]')).toBeNull()
                expect(row()?.dataset.chatIndex).toBe('2')
                expect(row()?.textContent).toContain('Synthetic speaker')
                expect(row()?.textContent).toContain(text)
                expect(row()?.textContent?.split(base.data)).toHaveLength(2)
            })
            await clickContinue(target)
            await h.pending()
            base = await h.lastStoredMessage()
            expect(base).toMatchObject({ role: 'user', data: draft })
            await displayed(first)
            expect(frames[0]).toMatchObject({ context: delivery('1'), live: false, result: { kind: 'scripts' } })
            expect(frames[0].context).not.toHaveProperty('transient')
            expect(frames[0].text).toBeUndefined()
            expect(frames[0].result).not.toHaveProperty('text')
            await h.finish(false, true, first, { kind: 'continue', usedContinueTokens: 8, unfinished: true })
            await vi.waitFor(() => expect(acknowledged).toBe('7'))
            await displayed(prepared)
            expect(preparation?.context).toMatchObject(delivery('7'))
            expect(preparation?.context).not.toHaveProperty('transient')
            expect(preparation).not.toHaveProperty('text')
            expect(frames.at(-1)).toMatchObject({ context: delivery('7'), text: prepared, live: false,
                result: { kind: 'scripts', text: prepared } })
            expect(frames.at(-1)?.context).not.toHaveProperty('transient')
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message.at(-1)).toMatchObject({
                chatId: base.chatId, role: 'user', data: first,
            })
            expect(h.reserveRequests.map(request => request.intent)).toEqual([
                { kind: 'continue' },
                { kind: 'continue', usedContinueTokens: 8, parentTicket: h.ticket },
            ])
            await h.finish('checkpoint', true, raw)
            target.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')!.click()
            close.resolve({ sequence: '0', keep: 0, append: '', closed: true })
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            expect(h.cancelReasons).toEqual(['user'])
            // The live row stays on the screen until its stored row is drawn.
            await vi.waitFor(() => expect(target.querySelector('[data-native-live-reply]')).toBeNull())
            await displayed(partial)
            expect(await h.lastStoredMessage()).toMatchObject({ chatId: base.chatId, role: 'user', data: raw })
            expect(provider).not.toHaveBeenCalled()
        } finally {
            close.resolve({ sequence: '0', keep: 0, append: '', closed: true })
            if (h.status().phase === 'running') await h.finish(true, false)
        }
    })

    it.each([
        { outcome: 'completed', fast: false, saysNothing: false, historyLimit: true, composer: '' },
        { outcome: 'completed', fast: true, saysNothing: false, historyLimit: true, composer: '', hypaV3: true },
        { outcome: 'completed', fast: true, saysNothing: true, historyLimit: false, composer: '' },
        { outcome: 'completed', fast: true, saysNothing: true, historyLimit: true, composer: '' },
        { outcome: 'completed', fast: true, saysNothing: false, historyLimit: true, composer: 'Synthetic Continue input' },
        { outcome: 'aborted', fast: false, saysNothing: false, historyLimit: false, composer: '' },
        { outcome: 'failed', fast: false, saysNothing: false, historyLimit: false, composer: '' },
    ] as const)('handles manual buffered native Continue ($outcome, fast=$fast, windowed=$historyLimit, saysNothing=$saysNothing, composer=$composer)', async scenario => {
        const { outcome, fast, saysNothing, historyLimit, composer } = scenario
        const hypaV3 = 'hypaV3' in scenario && scenario.hypaV3
        const h = await fixture({ messageCount: historyLimit ? 6 : 2, realChat: true, hypaV3, hypaV3Summary: hypaV3 })
        h.database.useSayNothing = saysNothing
        h.database.notification = true
        const device = await import('../storage/deviceSettings')
        device.updateDeviceSettings({ generationHistoryLimitEnabled: historyLimit, generationHistoryLimitMultiplier: 1.5 })
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { doingChat, isNativeGenerationNavigationAllowed } = await import('./generationState')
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
                    expect(rendered[0].textContent).toContain(finalText)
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
        { model: null, historyLimit: false, outcome: 'resend', streaming: false },
        { model: null, historyLimit: true, outcome: 'lost acknowledgement', streaming: false },
        { model: null, historyLimit: true, outcome: 'disabled auto-Continue', streaming: false },
        { model: null, historyLimit: false, outcome: 'refused auto-Continue', streaming: false },
        { model: null, historyLimit: true, outcome: 'Stop during presentation', streaming: false },
        { model: null, historyLimit: false, outcome: 'Stop during IGP', streaming: false },
        { model: null, historyLimit: false, outcome: 'pagehide during checkpoint', streaming: false },
        { model: null, historyLimit: false, outcome: 'pagehide before terminal', streaming: false },
        { model: null, historyLimit: true, outcome: 'persisted pagehide during presentation', streaming: false },
        { model: null, historyLimit: false, outcome: 'aborted', streaming: false },
        { model: null, historyLimit: true, outcome: 'failed', streaming: false },
        { model: null, historyLimit: false, outcome: 'reply that cannot be stored', streaming: false },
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
            h.database.streamingDeferDisplayProcessing = false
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
        const resend = outcome === 'resend'
        const refused = outcome === 'refused auto-Continue'
        const disableContinue = outcome === 'disabled auto-Continue'
        const stopInListener = outcome === 'Stop during presentation'
        const stopInIgp = outcome === 'Stop during IGP'
        const hideAtCheckpoint = outcome === 'pagehide during checkpoint'
        const hideBeforeTerminal = outcome === 'pagehide before terminal'
        const cached = outcome === 'persisted pagehide during presentation'
        const nativeCommit = outcome === 'completed' || resend || refused || disableContinue || cached || outcome === 'lost acknowledgement'
        const success = nativeCommit || outcome === 'invalid IGP'
        const provider = h.stubProvider()
        if (resend || refused || disableContinue) h.database.autoContinueChat = true
        h.options.loseRerollReply = outcome === 'lost acknowledgement'
        const generated = resend ? 'Second ends.' : 'Synthetic committed reroll reply'
        const deliverIgp = outcome === 'invalid IGP' || stopInIgp ? holdIgp(h) : undefined
        const { doingChat, isNativeGenerationNavigationAllowed } = await import('./generationState')
        const { subscribeGenerationEnd } = await import('./generationEnd')
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { language } = await import('../../lang')
        const alerts = h.current.stores.alertStore
        const records: GenerationEndRecord[] = []
        const ended = deferred<void>()
        const stop = subscribeGenerationEnd(record => {
            records.push(record)
            ended.resolve()
        })
        const target = document.createElement('div')
        const clickStop = () => {
            const button = target.querySelector<HTMLButtonElement>('button[aria-labelledby="cancel"]')
            expect(button).toBeTruthy()
            button!.click()
        }
        const resumeListener = deferred<void>()
        const transition = (type: 'pagehide' | 'pageshow') =>
            window.dispatchEvent(Object.assign(new Event(type), { persisted: cached }))
        const presentation: string[] = []
        const views: (string[] | null)[] = []
        if (hideBeforeTerminal || cached) {
            h.database.ttsAutoSpeech = true
            await stubSpeech(h, presentation)
            await observeChatOutput('current', () => {
                presentation.push('listener')
                if (cached) transition('pagehide')
            })
            if (hideBeforeTerminal) h.options.onEmotion = async (_, names) => { views.push(names); return {} }
        }
        if (stopInListener) await observeChatOutput('current', async () => {
            clickStop()
            await resumeListener.promise
        })
        if (disableContinue) await observeChatOutput('current', () => {
            h.current.database.getDatabase().autoContinueChat = false
        })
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
            if (hideAtCheckpoint) {
                const commit = h.runtime.store.commit.bind(h.runtime.store)
                const checkpointed = deferred<void>()
                let hidden = false
                vi.spyOn(h.runtime.store, 'commit').mockImplementation(async request => {
                    const receipt = await commit(request)
                    const stored = await h.current.raw.readConversationMetadata(characterId, conversationId)
                    if (!hidden && stored?.value.conversation.rerollRecovery?.phase === 'prepared') {
                        hidden = true
                        transition('pagehide')
                        checkpointed.resolve()
                    }
                    return receipt
                })
                reroll.click()
                await checkpointed.promise
                await vi.waitFor(() => expect(!get(doingChat) || h.reserveRequests.length > 0).toBe(true))
                expect(h.reserveRequests).toEqual([])
                expect(provider).not.toHaveBeenCalled()
                expect(records).toEqual([])
                const saved = (await h.current.raw.readConversation(characterId, conversationId))!.value
                expect(saved.message).toMatchObject(previous.message)
                return
            }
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
            if (outcome === 'reply that cannot be stored') {
                const { default: ChatBindingLifecycle } = await import('../../lib/SideBars/ChatBindingLifecycle.svelte')
                const lifecycle = h.current.svelte.mount(ChatBindingLifecycle, { target: document.createElement('div') })
                onTestFinished(() => h.current.svelte.unmount(lifecycle))
                h.stall()
                await ended.promise
                expect(records).toMatchObject([{ status: 'failed', reroll: true }])
                expect(get(doingChat)).toBe(false)
                const { replyNotStored } = language.risuNest.nativeGeneration
                expect(get(alerts)).toMatchObject({ type: 'error', msg: replyNotStored })
                expect(h.commands).not.toContain('native_generation_finish_reroll')
                // The reply that native stores later still belongs beside the original.
                const waiting = { message: generating.message, rerollRecovery: generating.rerollRecovery }
                expect((await h.current.raw.readConversation(characterId, conversationId))!.value).toMatchObject(waiting)
                alerts.set({ type: 'none', msg: '' })
                await expect(h.sendChat({ nativeIntent: 'ordinary', continue: true })).resolves.toBe(false)
                expect(get(alerts)).toMatchObject({ type: 'error', msg: replyNotStored })
                await h.runtime.flushPendingDataLocally('test-refused-send')
                expect((await h.current.raw.readConversation(characterId, conversationId))!.value).toMatchObject(waiting)
                expect(h.reserveRequests).toHaveLength(1)
                // Without a reply the original comes back.
                await h.finish('stale', false)
                await vi.waitFor(async () => {
                    const settled = (await h.current.raw.readConversation(characterId, conversationId))!.value
                    expect(settled.message).toMatchObject(previous.message)
                    expect(settled.rerollRecovery).toBeUndefined()
                })
                return
            }
            if (streaming) {
                // The live reply takes the place of the reply being rerolled.
                const streamed = 'Synthetic streamed reroll preview'
                const read = (index: number) => vi.waitFor(() => {
                    expect(reads).toHaveLength(index + 1)
                    return reads[index]
                })
                const first = await read(0)
                expect(first.have).toBeUndefined()
                const invoke = boundary.invoke.getMockImplementation()!
                const liveText = () => target.querySelector('[data-native-live-reply="native-answer"]')?.textContent
                const frames: { sequence: string, text?: string, live?: boolean, result?: unknown }[] = []
                let prepared = false
                let preparedSequence: string | undefined
                boundary.invoke.mockImplementation(async (command, args) => {
                    if (command === 'render_display_epoch') return 17
                    if (command === 'render_display_resume') {
                        const { session, reply } = args
                        const frame = frames[session - 1]
                        if (!frame) return invoke(command, args)
                        if (reply.kind === 'runScripts') {
                            frame.live = reply.live
                            return { session, step: { kind: 'scriptStep', value: {
                                kind: 'done', text: frame.text ?? streamed, edits: [], emotions: [], reads: [], untracked: false,
                            } } }
                        }
                        frame.result = reply
                        return { session: null, step: { kind: 'done', trim: false, registrations: [],
                            html: frame.sequence === '1' ? streamed : 'Rendered native preview', styleHistory: false } }
                    }
                    const request = args?.request
                    const live = request?.context?.live
                    if (!live) return invoke(command, args)
                    if (command === 'render_display_prepare') {
                        // A passive viewport load while CBS is pending must not draw a new random value.
                        if (prepared) return { text: 'Rerolled preview', reads: [], untracked: false }
                        prepared = true
                        await h.runtime.getActiveConversationViewportSource()!.ensureRange({ startIndex: 0, limit: 1, reason: 'viewport' })
                        preparedSequence = live.sequence
                        return { text: 'Prepared native preview', reads: [], untracked: false }
                    }
                    if (command === 'render_display_start') {
                        const session = frames.push({ sequence: live.sequence, text: request.text })
                        if (live.sequence === '3') return { declined: 'display-live' }
                        return { session, step: { kind: 'scripts', text: request.text ?? streamed } }
                    }
                    return invoke(command, args)
                })
                first.resolve({ sequence: '1', keep: 0, append: streamed, closed: false })
                const second = await read(1)
                expect(second.have).toBe('1')
                expect(liveText()).toContain(streamed)
                expect(carrier()).toBeNull()
                expect(frames[0]).toEqual({ sequence: '1', text: undefined, live: false, result: { kind: 'scripts' } })
                second.resolve({ sequence: '2', keep: 0, append: '{{random::Prepared native preview::Rerolled preview}}', closed: false })
                const third = await read(2)
                expect(third.have).toBe('2')
                expect(preparedSequence).toBe('2')
                expect(frames[1]?.text).toBe('Prepared native preview')
                expect(frames[1]).toMatchObject({ live: false, result: { kind: 'scripts', text: 'Prepared native preview' } })
                expect(liveText()).toContain('Rendered native preview')
                third.resolve({ sequence: '3', keep: 0, append: 'Superseded preview', closed: false })
                const closing = await read(3)
                expect(closing.have).toBe('3')
                expect(liveText()).toContain('Rendered native preview')
                expect(frames.map(frame => frame.sequence)).toEqual(['1', '2', '3'])
                closing.resolve({ sequence: '0', keep: 0, append: '', closed: true })
            }

            if (outcome === 'aborted') {
                clickStop()
            } else {
                if (resend) {
                    await h.finish(false, true, 'First.', undefined, undefined, true)
                    await h.pending()
                    await h.finish(false, true, 'Second', { kind: 'continue', usedContinueTokens: 1, unfinished: true })
                    await h.pending()
                    expect(h.reserveRequests.map(request => request.intent)).toEqual([
                        { kind: 'ordinary' }, { kind: 'ordinary' },
                        { kind: 'continue', usedContinueTokens: 1, parentTicket: { epoch: '1', sequence: '2' } },
                    ])
                }
                if (hideBeforeTerminal || cached) {
                    if (hideBeforeTerminal) transition('pagehide')
                    await h.finish(false, true, generated, undefined, [{ text: generated, streamed: false }])
                    if (cached) {
                        try {
                            await vi.waitFor(() => expect(presentation).toContain('listener'))
                            expect(h.commands).not.toContain('native_generation_finish_reroll')
                            expect(records).toEqual([])
                        } finally {
                            transition('pageshow')
                        }
                    }
                } else if (refused || disableContinue) {
                    if (refused) h.options.unsupported = 'sendMode.continue'
                    await h.finish(false, true, generated, { kind: 'continue', usedContinueTokens: 1, unfinished: true })
                } else if (deliverIgp) {
                    await deliverIgp(generated)
                    if (stopInIgp) clickStop()
                    else {
                        h.options.failure = invalidIgp
                        await h.finish(true, false)
                    }
                } else await h.finish(outcome === 'failed', true, generated)
            }
            if (stopInListener) {
                await h.whenSent('native_generation_finish_reroll')
                resumeListener.resolve()
            }
            await ended.promise
            expect(records).toHaveLength(1)
            expect(records[0]).toMatchObject({ status: success ? 'completed' : outcome === 'failed' || hideBeforeTerminal ? 'failed' : 'aborted', reroll: true })
            expect(get(doingChat)).toBe(false)
            expect(provider).not.toHaveBeenCalled()
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(resend ? 3 : 1)
            expect(h.cancelReasons).toEqual(outcome === 'aborted' || stopInIgp ? ['user'] : [])
            const finishes = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_finish_reroll')
                .map(([, args]) => args.request)
            const finish = { ticket: h.status().ticket, document: h.reserveRequests[0].document, action: nativeCommit ? 'commit' : 'release' }
            expect(finishes).toEqual(outcome === 'lost acknowledgement' ? [finish, finish]
                : nativeCommit || stopInListener ? [finish] : [])
            const notifications = boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify')
            const saved = (await h.current.raw.readConversation(characterId, conversationId))!.value
            if (hideBeforeTerminal) {
                expect(presentation).toEqual([])
                expect(views).toEqual([null])
                expect(notifications).toEqual([])
                expect(saved.message).toMatchObject([previous.message[0], { chatId: h.status().messageId, data: generated }])
                expect(saved.rerollRecovery).toMatchObject({ phase: 'generating', original: [originalReply],
                    outputs: { [h.status().messageId]: saved.message[1] } })
                return
            }
            if (cached) expect(presentation).toEqual([`speak ${generated}`, 'listener'])
            expect(saved.rerollRecovery).toBeUndefined()
            expect(saved.message).toHaveLength(resend ? 3 : 2)
            expect(saved.message[0]).toEqual(previous.message[0])
            if (success) {
                if (deliverIgp) {
                    expect(h.status().phase).toBe('failed')
                    expect(get(alerts)).toMatchObject({ type: 'error', msg: invalidIgp.sdkMessage })
                    alerts.set({ type: 'none', msg: '' })
                }
                if (refused) {
                    const { unsupportedReplyMessage } = await import('./nativeRefusalMessage')
                    expect(get(alerts)).toMatchObject({ type: 'error', msg: unsupportedReplyMessage('sendMode.continue') })
                    alerts.set({ type: 'none', msg: '' })
                }
                expect(notifications.map(([, args]) => args.body)).toEqual([generated])
                const selected = saved.message.at(-1)!
                const variants = selected.responseVariants!
                expect(selected).toMatchObject({ chatId: originalReply.chatId, data: generated })
                const reply = resend ? ['First.', generated] : [generated]
                expect(saved.message.slice(1).map(row => row.data)).toEqual(reply)
                expect(variants.candidates.map(candidate => candidate.messages.map(row => row.data))).toEqual([[originalReply.data], reply])
                expect(variants.candidates[1].messages.at(-1)!.chatId).toBe(h.status().messageId)
                expect(variants.selectedId).toBe(variants.candidates[1].id)
                if (nativeCommit) expect(variants.selectedId).toBe('synthetic-native-selection')
                await vi.waitFor(() => expect(carrier()?.querySelector(`[aria-label="${language.responseCandidates}"]`)?.textContent).toBe('2/2'))
                const storedReply = async () => (await h.current.raw.readConversation(characterId, conversationId))!.value.message.slice(1)
                carrier()!.querySelector<HTMLButtonElement>('.button-icon-unreroll')!.click()
                await vi.waitFor(async () => expect(await storedReply()).toMatchObject([{
                    data: originalReply.data, responseVariants: { groupId: variants.groupId, selectedId: variants.candidates[0].id },
                }]))
                await vi.waitFor(() => expect(carrier()?.querySelector(`[aria-label="${language.responseCandidates}"]`)?.textContent).toBe('1/2'))
                carrier()!.querySelector<HTMLButtonElement>(`button[title="${language.nextResponseCandidate}"]`)!.click()
                // Leaving a candidate stores the rows it showed, and the last shown row carries the group's ID.
                const revisited = structuredClone(saved.message.slice(1))
                revisited.at(-1)!.responseVariants!.candidates[1].messages.at(-1)!.chatId = variants.groupId
                await vi.waitFor(async () => expect(await storedReply()).toMatchObject(revisited))
                expect(h.reserveRequests).toHaveLength(resend ? 3 : refused ? 2 : 1)
                expect(provider).not.toHaveBeenCalled()
                expect(records).toHaveLength(1)
            } else {
                expect(notifications).toEqual([])
                expect(saved.message[1]).toMatchObject({ chatId: originalReply.chatId, data: originalReply.data })
                if (outcome === 'failed') expect(get(alerts)).toMatchObject({ type: 'error', msg: 'Synthetic provider failure' })
            }
        } finally {
            resumeListener.resolve()
            stop()
            if (h.status().phase === 'running') await h.finish(true, false)
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
            if (alerts.dialogVisible()) alerts.set({ type: 'none', msg: '' })
        }
    })

    const previewImage = { kind: 'assetImage', path: 'synthetic.png' } as const
    const previewEmbedding: NativeHostCall = { kind: 'embed', model: 'MiniLM', texts: ['synthetic query'], finishOnStop: true }

    it('serves media and MiniLM during Continue preview and closes its own port', async () => {
        const h = await fixture({ messageCount: 2 })
        const profile = await import('../runtimePerformanceProfile')
        const previous = profile.getRuntimePerformanceProfile()
        const answers: unknown[] = []
        stubEmbeddingCache()
        transformer.pipeline.mockResolvedValue(async () => ({ data: new Float32Array([1, 0]) }))
        previewPort(h, previewImage, answer => {
            answers.push(JSON.parse(answer.text))
            if (answer.id === '1') return previewEmbedding
            return { prompt: [] }
        })
        const { readFile } = await import('@tauri-apps/plugin-fs')
        vi.mocked(readFile).mockResolvedValueOnce(Uint8Array.of(1, 2, 3))
        profile.setRuntimePerformanceProfile('low-spec')
        try {
            await expect(h.sendChat({ continue: true, preview: true })).resolves.toBe(true)
            const { operation, host, intent } = h.previewRequests[0]
            expect(intent).toEqual({ kind: 'continue' })
            expect(host).toMatchObject({ pageCalls: true, lowSpec: true, localMiniLM: true })
            expect(answers).toEqual([
                { ok: true, value: 'data:image/png;base64,AQID' },
                { ok: true, value: { dimensions: 2, data: 'AACAPwAAAAA=' } },
            ])
            expect(h.previewPorts.at(-1)).toMatchObject({ operation, close: true })
        } finally {
            profile.setRuntimePerformanceProfile(previous)
        }
    })

    it('serves media and MiniLM on one ordinary preview port with editprocess', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const { readFile } = await import('@tauri-apps/plugin-fs')
        vi.mocked(readFile).mockResolvedValueOnce(Uint8Array.of(1, 2, 3))
        stubEmbeddingCache()
        transformer.pipeline.mockResolvedValue(async () => ({ data: new Float32Array([1, 0]) }))
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const script = (text: string) => text + ' processed'
        const answers: unknown[] = []
        previewPort(h, previewImage, answer => {
            const reply = JSON.parse(answer.text)
            answers.push(reply)
            if (answer.id === '1') return previewEmbedding
            if (answer.id === '2') return { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }
            return { body: JSON.stringify({ content: reply.value }) }
        })
        api.addRisuScriptHandler('editprocess', script)
        try {
            await expect(h.sendChat({ previewPrompt: true })).resolves.toBe(true)
            expect(h.previewRequests).toMatchObject([{
                kind: 'body', intent: { kind: 'ordinary' }, host: { pageCalls: true, localMiniLM: true, plugins: { editProcess: 1 } },
            }])
            expect(answers).toEqual([
                { ok: true, value: 'data:image/png;base64,AQID' },
                { ok: true, value: { dimensions: 2, data: 'AACAPwAAAAA=' } },
                { ok: true, value: 'Synthetic row processed' },
            ])
            expect(new Set(h.previewPorts.map(port => port.operation))).toEqual(new Set([h.previewRequests[0].operation]))
            expect(h.previewPorts.at(-1)?.close).toBe(true)
            expect(JSON.parse(send.previewBody)).toEqual({ content: 'Synthetic row processed' })
        } finally { api.removeRisuScriptHandler('editprocess', script) }
    })

    it.each(['command', 'observer', 'stop'] as const)('finishes a preview while detached MiniLM is pending (%s first)', async first => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const previous = send.previewBody
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const script = (text: string) => text + ' processed'
        const after = vi.fn((text: string) => text + ' edited')
        const started = deferred<void>()
        const inference = deferred<{ data: Float32Array }>()
        const port = previewPort(h, previewEmbedding, answer => {
            if (answer.id === '1') return { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }
            return { body: JSON.parse(answer.text).value }
        })
        stubEmbeddingCache()
        transformer.pipeline.mockResolvedValue(() => {
            started.resolve()
            return inference.promise
        })
        pluginV2.editprocess.add(script)
        pluginV2.replacerafterRequest.add(after)
        const outcome = h.sendChat({ previewPrompt: true }).catch(error => error)
        try {
            await Promise.race([started.promise, outcome])
            expect(h.previewPorts.at(-1)).toMatchObject({ serve: false, holding: '1' })
            if (first === 'observer') port.detach('1')
            else if (first === 'stop') port.complete({ stopped: true })
            else port.complete({ body: 'Synthetic body' })
            await vi.waitFor(() => expect(h.previewPorts.at(-1)?.close).toBe(true))
            if (first === 'stop') {
                expect(await outcome).toBe(false)
                expect(send.previewBody).toBe(previous)
                expect(after).not.toHaveBeenCalled()
                return
            }
            expect(await outcome).toBe(true)
            expect(send.previewBody).toBe(first === 'observer' ? 'Synthetic row processed edited' : 'Synthetic body edited')
            expect(after).toHaveBeenCalledOnce()
        } finally {
            inference.resolve({ data: new Float32Array([1, 0]) })
            port.complete({ stopped: true })
            await outcome
            pluginV2.editprocess.delete(script)
            pluginV2.replacerafterRequest.delete(after)
        }
    })

    it.each([
        { action: 'target loss', error: 'PersistentMutationFencedError' },
        { action: 'settings edit', error: 'PersistentMutationFencedError' },
        { action: 'observer close', error: 'AbortError' },
        { action: 'pagehide', error: 'AbortError' },
    ])('drops the MiniLM preview answer after $action', async ({ action, error }) => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const previous = send.previewFormated
        previewPort(h, previewEmbedding, () => ({ prompt: [] }))
        if (action === 'observer close') {
            const exchange = h.options.onHostExchange!
            h.options.onHostExchange = request => request.serve ? exchange(request) : { state: 'closed' }
        }
        stubEmbeddingCache()
        transformer.pipeline.mockResolvedValue(async () => {
            if (action === 'pagehide') window.dispatchEvent(new Event('pagehide'))
            if (action === 'target loss') h.current.stores.selectedCharID.set(-1)
            if (action === 'settings edit') {
                h.database.username = 'Edited during preview'
                h.runtime.markPersistentDataDirty(1)
            }
            return { data: new Float32Array([1, 0]) }
        })
        await expect(h.sendChat({ preview: true })).rejects.toMatchObject({ name: error })
        expect(h.previewPorts.some(port => port.answer)).toBe(false)
        expect(h.previewPorts.at(-1)?.close).toBe(true)
        expect(send.previewFormated).toBe(previous)
    })

    it('rejects the preview refusal after MiniLM without replay', async () => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        const send = await import('./index.svelte')
        const previous = send.previewFormated
        previewPort(h, previewEmbedding, () => ({ unsupported: 'memory-local-embedding' }))
        stubEmbeddingCache()
        transformer.pipeline.mockResolvedValue(async () => ({ data: new Float32Array([1, 0]) }))
        await expect(h.sendChat({ preview: true })).rejects.toThrow('Native preview refused after preparation started')
        expect(h.previewRequests).toMatchObject([{ kind: 'prompt', host: { localMiniLM: true } }])
        expect(h.previewPorts.some(port => port.answer && JSON.parse(port.answer.text).ok)).toBe(true)
        expect(send.previewFormated).toBe(previous)
        expect(provider).not.toHaveBeenCalled()
    })

    it.each<NativeGenerationPreviewReply>([
        { unsupported: 'preview-limit' },
        { failure: { category: 'limit', stage: null, field: 'text-units', httpStatus: null, sdkMessage: null } },
        { failure: { category: 'unsupported', stage: 'preparation', field: 'lua-request-limit', httpStatus: null, sdkMessage: null } },
    ])('says that a preview is too large after a page step: %j', async reply => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        previewPort(h, previewEmbedding, () => reply)
        stubEmbeddingCache()
        transformer.pipeline.mockResolvedValue(async () => ({ data: new Float32Array([1, 0]) }))
        await expect(h.sendChat({ preview: true })).resolves.toBe(false)
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: language.errors.previewTooLarge })
    })

    it('serves both kinds of local summaries during a Continue preview', async () => {
        const h = await fixture({ messageCount: 2 })
        const unload = vi.fn(async () => {})
        webllm.CreateMLCEngine.mockReset().mockResolvedValue({
            chat: { completions: { create: async () => ({ choices: [{ message: { content: 'Synthetic chat summary' } }] }) } },
            interruptGenerate() {}, unload,
        })
        transformer.pipeline.mockResolvedValue(Object.assign(async () => [{ summary_text: 'Synthetic summary' }], { dispose: async () => {} }))
        stubEmbeddingCache()
        const answers: unknown[] = []
        previewPort(h, { kind: 'localSummary', text: 'Synthetic history', finishOnStop: true }, answer => {
            answers.push(JSON.parse(answer.text))
            return answer.id === '1' ? { kind: 'localSummary', model: 'synthetic-chat', messages: [{ role: 'user', content: 'Synthetic history' }] }
                : { prompt: [] }
        })
        await expect(h.sendChat({ preview: true, continue: true })).resolves.toBe(true)
        expect(h.previewRequests[0].host.localDistilBart).toBe(true)
        expect(answers).toEqual([{ ok: true, value: 'Synthetic summary' }, { ok: true, value: 'Synthetic chat summary' }])
        await vi.waitFor(() => expect(unload).toHaveBeenCalledOnce())
    })

    it.each([
        {
            name: 'Echo', model: 'echo_model', escapeOutput: true,
            raw: 'Echo \uE9BAMessage\uE9BB\n```\nend',
            markdown: '### Prompt\n```\nEcho (Message)\n\\`\\`\\`\nend\n```\n',
        },
        {
            name: 'escapeOutput', model: 'ollama-hosted', escapeOutput: true,
            raw: '\uE9B8"body":\uE9B8"model":"synthetic \uE9BAmodel\uE9BB"\uE9B9\uE9B9',
            markdown: '### Prompt\n```json\n{\n  "body": {\n    "model": "synthetic (model)"\n  }\n}\n```\n',
        },
    ])('displays the $name preview without changing the raw reply', async ({ model, escapeOutput, raw, markdown }) => {
        const h = await fixture({ escapeOutput, messageCount: 2 })
        h.database.aiModel = model
        h.options.onPreview = async () => ({ body: raw })
        const send = await import('./index.svelte')
        const { showChatPreview } = await import('./chatPreview')
        await showChatPreview()
        expect(send.previewBody).toBe(raw)
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'markdown', msg: markdown })
    })

    it('ignores the preview shortcut on Home without counting a message or opening a dialog', async () => {
        const h = await fixture({ messageCount: 2 })
        const { showChatPreview } = await import('./chatPreview')
        h.current.stores.selectedCharID.set(-1)
        const before = h.database.statics.messages
        await showChatPreview()
        expect(h.current.database.getDatabase().statics.messages).toBe(before)
        expect(get(h.current.stores.alertStore).type).toBe('none')
    })

    it('shows the error of a preview that fails', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.onPreview = async (): Promise<NativeGenerationPreview> => ({
            failure: { category: 'sdk', stage: 'prepare', field: null, httpStatus: null, sdkMessage: 'Synthetic preview failure' },
        })
        const { showChatPreview } = await import('./chatPreview')
        await showChatPreview()
        expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: expect.stringContaining('Synthetic preview failure') })
        expect(get((await import('./index.svelte')).doingChat)).toBe(false)
    })

    it('clears the preview dialog on target loss before publication', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const previous = send.previewBody
        h.options.onPreview = async () => { h.current.stores.selectedCharID.set(-1) }
        const { showChatPreview } = await import('./chatPreview')
        await showChatPreview()
        expect(h.previewRequests).toMatchObject([{ kind: 'body', intent: { kind: 'ordinary' } }])
        expect(send.previewBody).toBe(previous)
        expect(get(h.current.stores.alertStore).type).toBe('none')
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
        { name: 'Custom API Responses request', args: { continue: true, previewPrompt: true }, kind: 'body', format: LLMFormat.OpenAIResponseAPI },
    ])('previews the $name from the native reply without generating a reply', async ({ args, kind, format }) => {
        const { h, history } = await processEmotionFixture()
        if (format !== undefined) Object.assign(h.database, { aiModel: 'reverse_proxy', customAPIFormat: format, useStreaming: false })
        const provider = h.stubProvider()
        const send = await import('./index.svelte')
        const previous = await h.lastStoredMessage()
        await expect(h.sendChat(args)).resolves.toBe(true)
        expect(history()).toEqual(['Happy', 'Happy'])
        if (kind === 'prompt') expect(send.previewFormated).toEqual([{ role: 'user', content: 'Synthetic native prompt' }])
        else expect(JSON.parse(send.previewBody)).toEqual({ url: 'synthetic-native-url', body: { messages: [] } })
        expect(h.previewRequests).toEqual([expect.objectContaining({ characterId, conversationId, kind, intent: { kind: 'continue' } })])
        expect(h.previewRequests[0].host.cbs).toMatchObject({ screenWidth: window.innerWidth, screenHeight: window.innerHeight })
        if (kind === 'body') expect(h.previewRequests[0].host.monthNames).toEqual(expectedMonthNames())
        expect(await h.lastStoredMessage()).toEqual(previous)
        expect(provider).not.toHaveBeenCalled()
        expectPreviewCommands(h)
    })

    it('shows the errors and the time limit of the scripts of a native preview', async () => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('src/lang')
        const alerts = h.current.stores.alertStore
        const dismiss = () => alerts.set({ type: 'none', msg: '' })
        dismiss()
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type !== 'none') seen.push([alert.type, alert.msg]) })
        const errors = [`Lua (start)\n${luaError('start')}`, `Lua (editRequest)\n${luaError('request')}`]
        h.options.onPreview = async (): Promise<NativeGenerationPreview> => ({ body: '{}', scripts: { errors, timedOut: true } })
        try {
            await expect(h.sendChat({ previewPrompt: true })).resolves.toBe(true)
            for (let shown = 0; alerts.hasDialogs(); shown++) {
                await vi.waitFor(() => expect(alerts.dialogVisible()).toBe(true))
                dismiss()
            }
            expect(seen.filter(([type]) => type === 'error')).toEqual(errors.map(msg => ['error', msg]))
            expect(seen).toContainEqual(['toast', language.risuNest.scriptTimeout])
        } finally {
            unsubscribe()
            alerts.clearStatus()
        }
    })

    it('shows editprocess emotions when a native preview fails after processing', async () => {
        const { h, history } = await processEmotionFixture()
        const previous = await h.lastStoredMessage()
        h.options.onPreview = async (): Promise<NativeGenerationPreview> => ({
            processEmotions: ['Happy', 'Sad'],
            failure: { category: 'sdk', stage: 'prepare', field: null, httpStatus: null, sdkMessage: 'Synthetic preview failure' },
        })
        await expect(h.sendChat({ previewPrompt: true })).rejects.toThrow('Synthetic preview failure')
        expect(history()).toEqual(['Happy', 'Sad'])
        expect(await h.lastStoredMessage()).toEqual(previous)
    })

    it.each(['success', 'stop', 'invalid', 'igp-resend', 'streamed Continue with a duplicate ID'] as const)('presents the committed reply before IGP exactly once (%s)', async outcome => {
        const h = await fixture({ messageCount: 2 })
        const resend = outcome === 'igp-resend'
        const continued = outcome === 'streamed Continue with a duplicate ID'
        if (continued) {
            const lease = await h.runtime.acquireCompleteConversation('test-duplicate-id')
            try {
                lease.session.replaceRange(lease.session.positionAt(0), 1, [
                    { role: 'user', data: 'Earlier message.', chatId: 'interaction-1' },
                ])
                await h.runtime.flushPendingDataLocally('test-duplicate-id')
            } finally { lease.release() }
            h.database.useStreaming = true
            h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        }
        h.database.notification = true
        h.database.ttsAutoSpeech = true
        const primary = 'Stored by the trigger.'
        const speech = [{ text: 'Scripted reply.', streamed: continued }]
        const appended = primary + '[night]'
        const viewClaims: (string | null)[] = []
        if (outcome === 'success' || continued || resend) {
            await enableImageView(h)
            h.options.onEmotion = async (_, names) => {
                const tail = await h.current.raw.readConversationWindow({ characterId, conversationId, limit: 1 })
                viewClaims.push(names === null ? null : tail!.value.messages[0].data)
                return {}
            }
        }
        const spoken: string[] = []
        await stubSpeech(h, spoken)
        const alerts = h.current.stores.alertStore
        let alertAtOutput: string | undefined
        const full = await observeChatOutput(undefined, () => { alertAtOutput = get(alerts).msg })
        const current = await observeChatOutput('current')
        const deliver = holdIgp(h)
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', continue: continued, signal: controller.signal })
        try {
            await h.pending()
            // The IGP host can receive a committed reply before the pending status poll returns.
            if (outcome === 'success') h.options.toolAlerts = ['Synthetic tool alert before IGP']
            await deliver(primary, speech)
            if (outcome === 'success') expect(alertAtOutput).toBe('Synthetic tool alert before IGP')
            expect(continued ? (await h.visibleTail())?.data : await h.visibleReply()).toBe(primary)
            expect(spoken).toEqual(['speak Scripted reply.'])
            expect(viewClaims).toEqual([])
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
                expect(viewClaims).toEqual([resend ? null : appended])
                if (resend) {
                    expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }, { kind: 'ordinary' }])
                    expect(h.status()).toMatchObject({ stopped: true, dispatch: 'none' })
                }
            }
            const stored = outcome === 'success' || resend || continued ? appended : primary
            if (continued) {
                expect((await h.current.raw.readConversation(characterId, conversationId))!.value.message).toMatchObject([
                    { chatId: 'interaction-1', data: 'Earlier message.' },
                    { chatId: 'interaction-1', data: stored },
                ])
                expect((await h.visibleTail())?.data).toBe(stored)
            } else {
                expect(await h.storedReply()).toBe(stored)
                expect(await h.visibleReply()).toBe(stored)
            }
            expect(spoken).toEqual(['speak Scripted reply.'])
            expect(current).toHaveLength(1)
            expect(full).toHaveLength(1)
            expect(boundary.invoke.mock.calls.filter(([command]) => command === 'desktop_notify').map(([, args]) => args.body))
                .toEqual(outcome === 'success' || continued ? ['Scripted reply.'] : [])
        } finally {
            if (outcome === 'success') alerts.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') controller.abort()
            await sending.catch(() => {})
        }
    })

    it('says why the app does not send, and reports no end of a generation', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.unsupported = 'memory'
        const provider = h.stubProvider()
        const end = await import('./generationEnd')
        const { generatingConversations } = await import('../storage/generatingConversationRegistry')
        const records: GenerationEndRecord[] = []
        const stop = end.subscribeGenerationEnd(record => { records.push(record) })
        try {
            const run = end.beginGenerationEndRun({ characterId, conversationId })
            await expect(run.capture(() => h.sendChat({ nativeIntent: 'ordinary' }))).resolves.toBe(false)
            run.finish('failed')
            expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
            await expectRefused(h, 'memory')
            expect(provider).not.toHaveBeenCalled()
            expect((await h.lastStoredMessage()).data).toBe('Synthetic interaction row 1')
            expect(generatingConversations.snapshot()).toEqual([])
            expect(records).toEqual([])
        } finally { stop() }
    })

    it('sends nothing when no preset is selected', async () => {
        const h = await fixture({ messageCount: 2 })
        h.database.botPresetsId = -1
        const provider = h.stubProvider()
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
        await expectRefused(h, 'preset')
        expect(provider).not.toHaveBeenCalled()
        expect(h.commands).toEqual([])
        expect((await h.lastStoredMessage()).data).toBe('Synthetic interaction row 1')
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

    it('finishes a send that stores between any two calls of the page', async () => {
        const h = await fixture({ messageCount: 2 })
        const { store } = h.runtime
        const readRevision = store.readRevision
        // The revision a call answers is old by the time the page sends the next one.
        vi.spyOn(store, 'readRevision').mockImplementation(async () => {
            const expectedRevision = await readRevision()
            // Where another commit has come first, the head has moved as well.
            await h.current.raw.commit({ expectedRevision, unitMutations: [
                { type: 'set', key: '["root","statics"]', value: { ...h.database.statics, messages: expectedRevision } }] })
                .catch(error => { if (error.name !== 'RevisionConflictError') throw error })
            return expectedRevision
        })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await Promise.race([h.pending(), sending])
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(h.cancelReasons).toEqual([])
            expect(await h.storedReply()).toBe('Synthetic native reply')
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
        }
    })

    it.each([
        ['character', undefined], ['conversation', undefined], ['character', 'other chat'], ['conversation', 'other character'],
        ['character', 'open chat'], ['conversation', 'open character'],
    ] as const)('finishes a %s switch that the end of a native reply interrupts, or the newer one (%s)', async (kind, newer) => {
        const otherCharacter = 'synthetic-navigation-owner'
        const h = await fixture({ messageCount: 4, extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        const { changeChatTo } = await import('../globalApi.svelte')
        const { doingChat, isNativeGenerationNavigationAllowed } = await import('./generationState')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const otherConversation = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        const { store } = h.runtime
        const [ended, released, reading, read] = [deferred<void>(), deferred<void>(), deferred<void>(), deferred<void>()]
        let answered = false
        const drain = h.runtime.drainLwwDeferred.bind(h.runtime)
        vi.spyOn(h.runtime, 'drainLwwDeferred').mockImplementation(async (...args) => {
            // The reply has ended, and the send still holds the conversation.
            if (answered && get(doingChat) && !isNativeGenerationNavigationAllowed()) {
                ended.resolve()
                await released.promise
            }
            return drain(...args)
        })
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(isNativeGenerationNavigationAllowed()).toBe(true))
            answered = true
            const hold = async <T>(result: Promise<T>) => {
                const value = await result
                reading.resolve()
                await read.promise
                return value
            }
            const readCharacter = store.readCharacter.bind(store)
            const readMetadata = store.readConversationMetadata.bind(store)
            if (kind === 'character') vi.spyOn(store, 'readCharacter').mockImplementationOnce((...args) => hold(readCharacter(...args)))
            else vi.spyOn(store, 'readConversationMetadata').mockImplementationOnce((...args) => hold(readMetadata(...args)))
            const otherIndex = h.current.database.getDatabase().characters.findIndex(value => value.chaId === otherCharacter)
            const switching = kind === 'character' ? h.current.characters.changeChar(otherIndex) : changeChatTo(otherConversation)
            await reading.promise
            await h.finish()
            await ended.promise
            read.resolve()
            const waited = new Promise<string>(resolve => setTimeout(resolve, 60, 'waits'))
            expect(await Promise.race([switching, waited])).toBe('waits')
            const openIndex = h.current.database.getDatabase().characters.findIndex(value => value.chaId === characterId)
            const replacing = newer === 'other chat' ? changeChatTo(otherConversation) : newer === 'open chat' ? changeChatTo(conversationId)
                : newer ? h.current.characters.changeChar(newer === 'other character' ? otherIndex : openIndex) : undefined
            // Without the send's release only a click on what is open can end.
            if (newer?.startsWith('open')) await expect(replacing).resolves.toBe(true)
            released.resolve()
            // The waiting chat belongs to the open character.
            await expect(switching).resolves.toBe(!newer || newer === 'open character')
            if (newer) await expect(replacing).resolves.toBe(true)
        } finally {
            read.resolve()
            released.resolve()
            await expect(sending).resolves.toBe(true)
        }
        const shown = newer && newer !== 'open character' ? newer : `other ${kind === 'character' ? 'character' : 'chat'}`
        expect(h.runtime.captureSelectedConversationTarget()).toMatchObject(shown === 'other character'
            ? { characterId: otherCharacter } : { characterId, conversationId: shown === 'other chat' ? otherConversation : conversationId })
    })

    it.each([false, true])('keeps the original reply owner through real conversation and character navigation (history window=%s)', async windowed => {
        const otherCharacter = 'synthetic-navigation-owner'
        const h = await fixture({ messageCount: 4, extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        const navigation = await import('../globalApi.svelte')
        const lease = await h.runtime.acquireCompleteConversation('test-duplicate-id')
        try {
            lease.session.replaceRange(lease.session.positionAt(0), 1, [
                { role: 'user', data: 'Earlier message.', chatId: 'native-answer' },
            ])
            await h.runtime.flushPendingDataLocally('test-duplicate-id')
        } finally { lease.release() }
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
        const wholeReads = vi.spyOn(h.runtime.store, 'readConversation').mockClear()
        await h.finish()
        await expect(sending).resolves.toBe(true)
        // The event pages the history in itself, so the send must not hold another whole copy.
        expect(wholeReads).not.toHaveBeenCalled()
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

    it.each([
        ['chat', 'before'], ['chat', 'after'], ['character', 'before'], ['character', 'after'],
    ] as const)('pages in another %s opened during a reply, and opens the answered chat again %s its end', async (kind, moment) => {
        const otherCharacter = 'synthetic-navigation-owner'
        const sibling = Array.from({ length: 200 }, (_, index) => (
            { role: index % 2 ? 'char' : 'user', data: `Sibling row ${index}`, chatId: `sibling-${index}` } as const))
        const h = await fixture({ messageCount: 300, sibling, extraCharacters: [{ characterId: otherCharacter, conversationId: 'synthetic-navigation-chat' }] })
        const { changeChatTo } = await import('../globalApi.svelte')
        const wholeReads = vi.spyOn(h.runtime.store, 'readConversation')
        const open = async (which: 'other' | 'answered') => {
            const owner = which === 'other' ? otherCharacter : characterId
            const index = h.current.database.getDatabase().characters.findIndex(value => value.chaId === owner)
            await expect(kind === 'character' ? h.current.characters.changeChar(index)
                : changeChatTo(which === 'other' ? interactionSiblingId : conversationId)).resolves.toBe(true)
        }
        const scrollUp = async () => {
            const source = h.runtime.getActiveConversationViewportSource()!
            const rows: (string | undefined)[] = []
            for (const startIndex of [150, 0]) {
                await source.ensureRange({ startIndex, limit: 20, reason: 'viewport' })
                rows.push(source.snapshot().rowAt(startIndex)?.message.data)
            }
            return { rows, total: source.snapshot().totalMessages }
        }
        const answered = { rows: ['Synthetic interaction row 150', 'Synthetic interaction row 0'], total: 300 }
        const expectOther = async () => {
            expect(h.runtime.getSelectedConversationMode()).toBe('windowed')
            expect(wholeReads).not.toHaveBeenCalled()
            if (kind === 'chat') await expect(scrollUp()).resolves.toEqual({ rows: ['Sibling row 150', 'Sibling row 0'], total: 200 })
        }

        const sending = h.sendChat({ nativeIntent: 'ordinary', historyLimit: true })
        await h.pending()
        await open('other')
        await expectOther()
        if (moment === 'before') {
            await open('answered')
            await expect(scrollUp()).resolves.toEqual(answered)
        }
        await h.finish()
        await expect(sending).resolves.toBe(true)
        if (moment === 'after') {
            await expectOther()
            await open('answered')
            expect(wholeReads).not.toHaveBeenCalled()
        }
        await expect(h.visibleReply()).resolves.toBe('Synthetic native reply')
        await expect(scrollUp()).resolves.toEqual({ ...answered, total: 301 })
        await expect(h.visibleReply()).resolves.toBe('Synthetic native reply')
        await vi.waitFor(() => expect(h.runtime.getSelectedConversationMode()).toBe('windowed'))
        expect(h.cancelReasons).toEqual([])
        const stored = (await h.current.raw.readConversation(characterId, conversationId))!.value.message
        expect(stored.map(row => row.data)).toEqual([
            ...Array.from({ length: 300 }, (_, index) => `Synthetic interaction row ${index}`), 'Synthetic native reply'])
        expect((await h.current.raw.readConversation(characterId, interactionSiblingId))!.value.message).toEqual(sibling)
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
        h.options.onExecute = () => { void h.runtime.closeNativeGenerations(CLOSE_BOUND) }
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(false)
        expect(h.cancelReasons).toEqual(['lifecycle'])
        expect(h.status()).toMatchObject({ phase: 'cancelled', cancelDecision: null, dispatch: 'none', output: 'none', stopped: false })
        expect(diagnostics.events).toContainEqual(expect.objectContaining({ phase: 'settled', edge: 'exit', outcome: 'aborted' }))
        expect(diagnostics.events).not.toContainEqual(expect.objectContaining({ phase: 'settled', outcome: 'failed' }))
    })

    it('adopts preparation effects when failure happens before Issued', async () => {
        const { h, history } = await processEmotionFixture(5000)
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
        expect(history()).toEqual(['Happy', 'Happy'])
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
    { name: 'an HTTP error', body: '{"error":{"message":"Synthetic bad request."}}',
        failure: { category: 'http', stage: 'buffered-json', field: null, httpStatus: 400, sdkMessage: 'Synthetic bad request.', prefix: 'httpError' } },
    { name: 'a malformed body', body: emptyChoices,
        failure: { category: 'decode', stage: 'buffered-json', field: null, httpStatus: 200, sdkMessage: emptyChoices, prefix: 'httpError' } },
] satisfies { name: string; body: string; failure: NativeGenerationFailure }[]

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

    async function loadSendChatPlugin(permission: 'sendChat' | 'replacer' | 'replacerOnly' | 'provider' | 'sendChatWithProvider' = 'sendChat') {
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
        if (permission === 'sendChat' || permission === 'sendChatWithProvider') await permissions.grant(hash, 'sendChat')
        else for (const action of [permission === 'provider' ? 'provider' : 'replacer', 'dbWrite'] as const) {
            if (permission === 'replacerOnly' && action === 'dbWrite') continue
            await permissions.grant(hash, action)
            await permissions.recordGrant(plugin.name, action, Date.now())
        }
        if (permission === 'sendChatWithProvider') {
            await permissions.grant(hash, 'provider')
            await permissions.recordGrant(plugin.name, 'provider', Date.now())
        }
        installPluginPermissionStore(permissions)
        async function load(name: string) {
            boundary.native = false
            try { await v3.executePluginV3({ ...plugin, name }) } finally { boundary.native = true }
            return Reflect.get(v3.getV3PluginInstance(name)!.host, 'apiFactory') as import('../plugins/apiV3/v3.svelte').RisuaiAPIV3
        }
        const api = await load(plugin.name)
        return {
            api, name: plugin.name, load,
            sendChat(message: string) {
                settlePlugin()
                return api.sendChat(message)
            },
            async unload() {
                boundary.native = false
                try { await v3.loadV3Plugins([]) } finally { installPluginPermissionStore(null) }
            },
        }
    }

    function streamOutputCalls(h: Harness, onAnswer?: () => void, continued?: Message) {
        const answers: unknown[] = []
        const closed = deferred<void>()
        const prefix = continued?.data ?? ''
        const transient = continued
            ? { index: 2, chatId: continued.chatId!, saying: characterId, time: 123, replaceTail: true as const }
            : { index: 3, chatId: 'native-answer', saying: characterId, time: 123 }
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise<never>(() => {})
            if (!answer) return { state: 'call', id: '1', call: {
                kind: 'script', mode: 'editoutput', text: prefix + 'A', transient: { ...transient, data: prefix },
            } }
            const result = JSON.parse(answer.text)
            answers.push(result)
            onAnswer?.()
            if (answer.id === '1' && result.ok) return { state: 'call', id: '2', call: {
                kind: 'script', mode: 'editoutput', text: prefix + 'AB', transient: { ...transient, data: result.value },
            } }
            if (continued && answer.id === '2' && result.ok) return { state: 'call', id: '3', call: {
                kind: 'script', mode: 'editoutput', text: 'stale',
                transient: { ...transient, chatId: 'stale-id', data: result.value },
            } }
            closed.resolve()
            return { state: 'closed' }
        }
        return { answers, closed: closed.promise }
    }

    it.each([
        { mode: 'windowed', grant: true },
        { mode: 'complete', grant: true },
        { mode: 'windowed', grant: false },
    ])('holds streamed V3 editoutput for a stored translation patch ($mode, grant=$grant)', async ({ mode, grant }) => {
        const h = await fixture({ messageCount: 3 })
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const lease = mode === 'complete' ? await h.runtime.acquireCompleteConversation('stream-translation') : null
        const plugin = await loadSendChatPlugin('replacerOnly')
        const { alertStore } = h.current.stores
        const provider = h.stubProvider()
        const original = await h.lastStoredMessage()
        const patch = translationPatch()
        // The stored ID still resolves even if the old index now points to the preview.
        patch.messages[1].index = 3
        const outcomes: string[] = []
        const handler = async (text: string) => {
            if (text === 'A') {
                void plugin.api.risunestPatchConversation(patch).then(
                    result => outcomes.push(result.status), error => outcomes.push(String(error)))
            } else if (grant) {
                outcomes.push((await plugin.api.risunestPatchConversation(patch)).status)
                for (const target of [
                    { index: 1, messageId: 'native-answer', set: { __translation: 'preview' } },
                    { index: 3, messageId: null, set: { __translation: 'preview' } },
                    { index: 1, messageId: 'interaction-1', set: { data: 'rewrite' } },
                ]) {
                    const result = await plugin.api.risunestPatchConversation({
                        characterId, conversationId, mutationId: 'mixed-' + outcomes.length,
                        messages: [{ index: 0, messageId: 'interaction-0', set: { __translation: 'partial' } }, target],
                        chatVariables: [{ key: '$partial', value: true }],
                    })
                    outcomes.push(result.status)
                }
            }
            return text + '!'
        }
        const published: unknown[] = []
        const { answers, closed } = streamOutputCalls(h, () => published.push({ ...h.current.selected().chats[0].scriptstate }))
        await plugin.api.addRisuScriptHandler('editoutput', handler)
        settlePlugin()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await vi.waitFor(() => expect(get(alertStore).type).toBe('ask'))
            expect(answers).toEqual([])
            alertStore.set({ type: 'none', msg: grant ? 'yes' : 'no' })
            await closed
            expect(answers).toEqual([{ ok: true, value: 'A!' }, { ok: true, value: 'AB!' }])
            expect(outcomes).toEqual(grant ? ['applied', 'already-applied', 'busy', 'busy', 'busy'] : [expect.stringContaining('dbWrite')])
            const variables = grant ? { $bridge: 'on' } : {}
            expect(published).toEqual([variables, variables])
            expect(h.runtime.getSelectedConversationMode()).toBe(mode)
            const writes = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_request_patch')
            expect(writes.map(([, args]) => args.holding)).toEqual(grant ? ['1'] : [])
            if (grant) expect(await h.visibleTail()).toMatchObject({ ...original, __translation: 'latest' })
            await h.finish(false, true, 'AB!')
            await expect(sending).resolves.toBe(true)
            const rows = await storedRowsAfter(h, 0)
            expect(rows).toMatchObject([
                { chatId: 'interaction-0' }, { chatId: 'interaction-1', data: 'Synthetic interaction row 1' },
                original, { chatId: 'native-answer', data: 'AB!' },
            ])
            if (grant) {
                expect(rows[0]).toHaveProperty('__translation', { text: 'earlier', language: 'en' })
                expect(rows[2]).toHaveProperty('__translation', 'latest')
            } else {
                expect(rows[0]).not.toHaveProperty('__translation')
                expect(rows[2]).not.toHaveProperty('__translation')
            }
            expect(rows[3]).not.toHaveProperty('__translation')
            const stored = (await h.current.raw.readConversationMetadata(characterId, conversationId))!
            expect(stored.value.conversation.scriptstate ?? {}).toEqual(variables)
            expect(h.runtime.revision).toBe(stored.revision)
            expect(h.cancelReasons).toEqual([])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
            expect(provider).not.toHaveBeenCalled()
        } finally {
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            lease?.release()
            await plugin.api.removeRisuScriptHandler('editoutput', handler)
            await plugin.unload()
        }
    })


    it.each(['windowed', 'complete'] as const)('scopes previous streamed output to V3 editoutput parser reads (%s)', async mode => {
        const h = await fixture({
            messageCount: 3,
            customscript: [
                { type: 'editprocess', comment: '', in: 'replace transient', out: '@@inject', flag: 'g', ableFlag: true },
            ],
        })
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const original = await h.lastStoredMessage()
        const lease = mode === 'complete' ? await h.runtime.acquireCompleteConversation('stream-parser') : null
        const plugin = await loadSendChatPlugin('replacerOnly')
        const second = await plugin.load('synthetic-second-output')
        const { parseRisuChat } = await import('../plugins/parseRisuChat')
        const provider = h.stubProvider()
        const increment = '{{setvar::counter::{{calc::{{getvar::counter}}+1}}}}{{getvar::counter}}'
        const counters: string[][] = []
        const adopted: unknown[] = []
        const reads: string[][] = []
        const handler = async (text: string) => {
            const parse = plugin.api.parseRisuChat
            reads.push([
                await parse('{{lastmessageindex}}', { processRegex: true }),
                await parse('{{lastmessage}}|{{previouschatlog::3}}|{{previouscharchat}}'),
                await parse('{{previoususerchat}}', { messageIndex: 3 }),
                await parseRisuChat('{{lastmessageindex}}'),
                await parse('replace transient', { messageIndex: 3, processRegex: true })
                    .catch((error: Error) => error.name),
            ])
            const start = text === 'A' ? '{{setvar::counter::0}}' : ''
            counters.push(await Promise.all([
                parse(start + increment, { runVar: true }),
                parse(increment, { runVar: true }),
                parse('{{getvar::counter}}'),
            ]))
            await parse('{{setvar::counter::{{getvar::counter}}}}', { runVar: true })
            // The next plugin must see this write even though this handler returns immediately.
            void parse(`{{setvar::chunk::${text}}}`, { runVar: true }).catch(error => adopted.push(error))
            return text + '!'
        }
        const nextReads: string[][] = []
        const nextHandler = async (text: string) => {
            adopted.push({ ...h.current.selected().chats[0].scriptstate })
            const history = '{{lastmessageindex}}|{{lastmessage}}'
            nextReads.push([text, await second.parseRisuChat(history), await plugin.api.parseRisuChat(history),
                await second.parseRisuChat('{{getvar::counter}}|{{getvar::chunk}}'),
                await plugin.api.parseRisuChat('{{setvar::counter::99}}', { runVar: true }).then(() => 'allowed', () => 'blocked')])
            return text
        }
        const { answers, closed } = streamOutputCalls(h)
        await plugin.api.addRisuScriptHandler('editoutput', handler)
        await second.addRisuScriptHandler('editoutput', nextHandler)
        document.querySelectorAll<HTMLIFrameElement>('iframe[data-risu-plugin-frame]').forEach(frame => settlePlugin(frame))
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await closed
            expect(answers).toEqual([{ ok: true, value: 'A!' }, { ok: true, value: 'AB!' }])
            expect(reads).toEqual([
                ['3', '||', original.data, '2', 'PluginParserTargetChangedError'],
                ['3', 'A!|A!|A!', original.data, '2', 'PluginParserTargetChangedError'],
            ])
            expect(h.runtime.getSelectedConversationMode()).toBe(mode)
            expect(counters).toEqual([['1', '2', '2'], ['3', '4', '4']])
            const final = { $counter: '4', $chunk: 'AB' }
            expect(adopted).toEqual([{ $counter: '2', $chunk: 'A' }, final])
            expect(nextReads).toEqual([
                ['A!', '3|', '2|' + original.data, '2|A', 'blocked'],
                ['AB!', '3|A!', '2|' + original.data, '4|AB', 'blocked'],
            ])
            const writes = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_request_patch')
            expect(writes.map(([, args]) => args.holding)).toEqual(['1', '1', '1', '2', '2', '2'])
            expect(await plugin.api.parseRisuChat('{{lastmessageindex}}|{{lastmessage}}')).toBe('2|' + original.data)
            expect(await second.parseRisuChat('{{lastmessageindex}}|{{lastmessage}}')).toBe('2|' + original.data)
            expect((await reservedTail(h, 1)).rows).toEqual([original])
            await h.finish(false, true, 'AB!')
            await expect(sending).resolves.toBe(true)
            expect(await storedRowsAfter(h, 2)).toMatchObject([original, { chatId: 'native-answer', data: 'AB!' }])
            const stored = (await h.current.raw.readConversationMetadata(characterId, conversationId))!
            expect(stored.value.conversation.scriptstate).toEqual(final)
            expect(h.current.selected().chats[0].scriptstate).toEqual(final)
            expect(h.runtime.revision).toBe(stored.revision)
            expect(h.cancelReasons).toEqual([])
            expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
            expect(provider).not.toHaveBeenCalled()
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            lease?.release()
            await second.removeRisuScriptHandler('editoutput', nextHandler)
            await plugin.api.removeRisuScriptHandler('editoutput', handler)
            await plugin.unload()
        }
    })

    it.each(['windowed', 'complete'] as const)('scopes previous streamed Continue output to V3 editoutput parser reads (%s)', async mode => {
        const h = await fixture({ messageCount: 3 })
        h.database.useStreaming = true
        h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const original = await h.lastStoredMessage()
        const lease = mode === 'complete' ? await h.runtime.acquireCompleteConversation('continue-parser') : null
        if (lease) {
            lease.session.replaceRange(lease.session.positionAt(0), 1, [
                { role: 'user', data: 'Earlier message.', chatId: original.chatId },
            ])
            await h.runtime.flushPendingDataLocally('continue-duplicate-id')
        }
        const before = await storedRowsAfter(h, 0)
        const plugin = await loadSendChatPlugin('replacerOnly')
        const provider = h.stubProvider()
        const reads: string[] = []
        const handler = async (text: string) => {
            const parse = plugin.api.parseRisuChat
            if (text === 'stale') return parse('{{setvar::seen::stale}}', { runVar: true }).then(() => 'allowed', () => 'blocked')
            reads.push(await parse('{{lastmessageindex}}|{{lastmessage}}|{{previouschatlog::2}}|{{previouscharchat}}|{{previouschatlog::0}}'))
            await parse('{{setvar::seen::{{lastmessage}}}}', { runVar: true })
            return text + '!'
        }
        const { answers, closed } = streamOutputCalls(h, undefined, original)
        await plugin.api.addRisuScriptHandler('editoutput', handler)
        settlePlugin()
        const sending = h.sendChat({ nativeIntent: 'ordinary', continue: true })
        try {
            await h.pending()
            await closed
            const first = original.data + 'A!'
            const final = original.data + 'AB!'
            expect(answers).toEqual([{ ok: true, value: first }, { ok: true, value: final }, { ok: true, value: 'blocked' }])
            expect(reads).toEqual([original.data, first].map(data => ['2', data, data, before[1].data, before[0].data].join('|')))
            expect(h.runtime.getSelectedConversationMode()).toBe(mode)
            expect((await reservedTail(h, 3)).rows).toEqual(before)
            expect(await plugin.api.parseRisuChat('{{lastmessage}}|{{getvar::seen}}')).toBe(original.data + '|' + first)
            const writes = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_request_patch')
            expect(writes.map(([, args]) => args.holding)).toEqual(['1', '2'])
            await h.finish(false, true, final)
            await expect(sending).resolves.toBe(true)
            expect(await storedRowsAfter(h, 0)).toEqual([before[0], before[1], { ...original, data: final }])
            const stored = (await h.current.raw.readConversationMetadata(characterId, conversationId))!
            expect(stored.value.conversation.scriptstate).toEqual({ $seen: first })
            expect(h.cancelReasons).toEqual([])
            expect(provider).not.toHaveBeenCalled()
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            lease?.release()
            await plugin.api.removeRisuScriptHandler('editoutput', handler)
            await plugin.unload()
        }
    })

    it.each(['direct', 'V3', 'V3 Continue'] as const)('keeps committed editoutput variables and blocks pending and late writes on Stop during a plugin provider stream (%s)', async owner => {
        const h = await fixture({ messageCount: 3 })
        const continued = owner === 'V3 Continue' ? await h.lastStoredMessage() : null
        const chunk = continued ? continued.data + 'A!' : 'first'
        const name = 'synthetic-output-provider'
        Object.assign(h.database, { aiModel: 'custom', currentPluginProvider: name, useStreaming: !continued })
        if (!continued) h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const { parseRisuChat } = await import('../plugins/parseRisuChat')
        const { doingChat } = await import('./generationState')
        const controller = new AbortController()
        const acquisition = holdEditorRevision(h)
        const plugin = owner === 'direct' ? null : await loadSendChatPlugin(continued ? 'replacerOnly' : 'replacer')
        const translator = continued ? null : plugin
        const parse = plugin ? plugin.api.parseRisuChat : parseRisuChat
        const resumeHandler = deferred<void>()
        const late = deferred<string>()
        const patches: string[] = []
        let pending: Promise<string> | undefined
        const answers: NativeHostAnswerPart[] = []
        const handler = async (text: string) => {
            if (continued && !answers.length) return text + '!'
            if (translator) patches.push((await translator.api.risunestPatchConversation(translationPatch())).status)
            await parse(continued ? '{{setvar::chunk::{{lastmessage}}}}' : '{{setvar::chunk::first}}', { runVar: true })
            acquisition.hold()
            pending = parse('{{lastmessage}}{{setvar::chunk::late}}', { runVar: true })
            await pending.catch(() => {})
            await resumeHandler.promise
            if (translator) patches.push(await translator.api.risunestPatchConversation({
                ...translationPatch(), mutationId: 'late', chatVariables: [{ key: '$bridge', value: 'late' }],
            }).then(result => result.status, error => String(error)))
            late.resolve(await parse('{{setvar::chunk::after-stop}}', { runVar: true }).then(() => 'allowed', () => 'blocked'))
            return text
        }
        const preview = deferred<NativeHostExchange>()
        const terminal = deferred<NativeHostExchange>()
        const transient = continued
            ? { index: 2, chatId: continued.chatId!, saying: characterId, time: 123, replaceTail: true as const }
            : { index: 3, chatId: 'native-answer', saying: characterId, time: 123 }
        const text = (continued?.data ?? '') + 'A'
        let observing = false
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) {
                if (answer) {
                    answers.push(answer)
                    if (continued) terminal.resolve({ state: 'call', id: '3', call: {
                        kind: 'script', mode: 'editoutput', text,
                        transient: { ...transient, data: JSON.parse(answer.text).value },
                    } })
                    return { state: 'idle' }
                }
                if (observing) return new Promise<never>(() => {})
                observing = true
                return preview.promise
            }
            if (!answer) return { state: 'call', id: '1', call: { kind: 'provider', name, argument: {
                prompt_chat: [], mode: 'model', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
                presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
            } } }
            if (answer.index === 1) preview.resolve({ state: 'call', id: '2', call: {
                kind: 'script', mode: 'editoutput', text,
                transient: { ...transient, data: continued?.data ?? '' },
            } })
            if (continued && !answer.chunk) return terminal.promise
            return { state: 'more' }
        }
        const provider = vi.fn(async () => ({ success: true, content: new ReadableStream<string>({
            start(stream) {
                stream.enqueue('A')
                if (continued) stream.close()
            },
        }) }))
        pluginV2.providers.set(name, provider)
        if (plugin) {
            await plugin.api.addRisuScriptHandler('editoutput', handler)
            settlePlugin()
        } else pluginV2.editoutput.add(handler)
        const sending = h.sendChat({ nativeIntent: 'ordinary', continue: !!continued, signal: controller.signal })
        try {
            await acquisition.entered
            expect(pending).toBeDefined()
            if (continued) {
                expect(h.current.selected().chats[0].scriptstate?.$chunk).toBe(chunk)
                expect(h.status()).toMatchObject({ streaming: false, messageId: 'native-answer', continuedMessageId: continued.chatId })
                expect(answers.map(answer => JSON.parse(answer.text))).toEqual([{ ok: true, value: chunk }])
            }
            controller.abort()
            acquisition.resume()
            await expect(pending).rejects.toThrow()
            await expect(sending).resolves.toBe(false)
            expect(await parse('{{lastmessageindex}}|{{getvar::chunk}}')).toBe('2|' + chunk)
            if (plugin) await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
            resumeHandler.resolve()
            expect(await late.promise).toBe('blocked')
            expect(h.cancelReasons).toEqual(['user'])
            if (!continued) expect(answers).toEqual([])
            expect(provider).toHaveBeenCalledOnce()
            const writes = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_request_patch')
            expect(writes.map(([, args]) => args.holding)).toEqual(continued ? ['3'] : plugin ? ['2', '2'] : ['2'])
            expect(get(doingChat)).toBe(false)
            if (plugin) expect(await parse('{{getvar::chunk}}')).not.toBe('after-stop')
            await h.runtime.flushPendingDataLocally('stream-parser-stop')
            const stored = (await h.current.raw.readConversationMetadata(characterId, conversationId))!
            expect(stored.value.totalMessages).toBe(3)
            expect(stored.value.conversation.scriptstate).toEqual(translator ? { $bridge: 'on', $chunk: chunk } : { $chunk: chunk })
            if (translator) {
                expect(patches).toEqual(['applied', 'busy'])
                expect((await reservedTail(h, 1)).rows[0]).toHaveProperty('__translation', 'latest')
            }
            expect(h.runtime.revision).toBe(stored.revision)
            await parse('{{setvar::chunk::ordinary}}', { runVar: true })
            expect(await parse('{{getvar::chunk}}')).toBe('ordinary')
        } finally {
            controller.abort()
            acquisition.resume()
            resumeHandler.resolve()
            await sending.catch(() => {})
            if (plugin) {
                await plugin.api.removeRisuScriptHandler('editoutput', handler)
                await plugin.unload()
            } else pluginV2.editoutput.delete(handler)
            pluginV2.providers.delete(name)
        }
    })

    function translationPatch() {
        return {
            characterId, conversationId, mutationId: 'translate',
            messages: [
                { index: 0, messageId: 'interaction-0', set: { __translation: { text: 'earlier', language: 'en' } } },
                { index: 2, messageId: 'interaction-2', set: { __translation: 'latest' } },
            ],
            chatVariables: [{ key: '$bridge', value: 'on' }],
        }
    }

    function settlePlugin(frame = document.querySelector<HTMLIFrameElement>('iframe[data-risu-plugin-frame]')!) {
        window.dispatchEvent(new MessageEvent('message', { source: frame.contentWindow, data: { type: 'SCRIPT_SETTLED' } }))
    }

    it.each(['is replaced', 'loses its page'])('escalates a pending Stop when the preparing provider %s', async loss => {
        const h = await fixture({ messageCount: 2 })
        const name = 'synthetic-trigger'
        h.database.subModel = 'pluginmodel:::' + name
        const plugin = await loadSendChatPlugin('provider')
        const late = deferred<string>()
        const guest = vi.fn(async () => ({ success: true, content: await late.promise }))
        plugin.api.addProvider(name, guest)
        settlePlugin()
        const call = deferred<NativeHostExchange>()
        const watcher = deferred<NativeHostExchange>()
        const prepared = deferred<void>()
        const answers: NativeHostAnswerPart[] = []
        h.options.pageCalls = true
        h.options.holdCancellation = true
        h.options.onPreparation = () => prepared.promise
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return watcher.promise
            if (!answer) return call.promise
            answers.push(answer)
            return { state: 'closed' }
        }
        const controller = new AbortController()
        const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
        try {
            await vi.waitFor(() => expect(h.status().phase).toBe('running'))
            expect(h.reserveRequests[0].host.plugins?.scriptProviders).toContainEqual(expect.objectContaining({ name, registered: true }))
            controller.abort()
            await vi.waitFor(() => expect(h.cancelReasons).toEqual(['user']))
            if (loss === 'is replaced') plugin.api.addProvider(name, guest)
            call.resolve({ state: 'call', id: '1', call: { kind: 'provider', name, preparing: true, argument: {
                prompt_chat: [], mode: 'submodel', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
                presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
            } } })
            if (loss === 'loses its page') {
                await vi.waitFor(() => expect(guest).toHaveBeenCalledOnce())
                window.dispatchEvent(new Event('pagehide'))
            }
            await vi.waitFor(() => expect(h.cancelReasons, 'lost provider after Stop').toEqual(['user', 'authority']))
            if (loss === 'is replaced') expect(guest).not.toHaveBeenCalled()
        } finally {
            controller.abort()
            h.options.holdCancellation = false
            h.releaseCancellation()
            late.resolve('late')
            watcher.resolve({ state: 'closed' })
            call.resolve({ state: 'closed' })
            prepared.resolve()
            try { await expect(sending).resolves.toBe(false) }
            finally { await plugin.unload() }
        }
        expect(answers).toEqual([])
        expect(await h.storedReply()).toBeUndefined()
    })

    it.each([
        { kind: 'replacer', waits: true }, { kind: 'provider', waits: true }, { kind: 'none', waits: false },
        // The core alone decides whether the page has a part in the view.
        { kind: 'none', waits: true }, { kind: 'replacer', waits: false },
    ] as const)('serves the plugins of a native emotion view on its own port after adoption ($kind, waits=$waits)', async ({ kind, waits }) => {
        const h = await fixture({ messageCount: 2, emotionImages: [['happy', 'assets/happy.png']] })
        const name = 'synthetic-view'
        const plugin = kind === 'none' ? undefined : await loadSendChatPlugin(kind)
        const watcher = deferred<NativeHostExchange>()
        const answered = deferred<unknown>()
        const ports: unknown[] = []
        if (kind === 'replacer') await plugin!.api.addRisuReplacer('beforeRequest', (input: OpenAIChat[]) => [...input, { role: 'user', content: 'added' }])
        if (kind === 'provider') {
            plugin!.api.addProvider(name, async () => ({ success: true, content: 'happy' }))
            h.database.seperateModelsForAxModels = true
            h.database.seperateModels = { memory: '', emotion: 'pluginmodel:::' + name, translate: '', otherAx: '' }
        }
        if (plugin) settlePlugin()
        h.options.emotionPageCalls = waits
        h.options.onEmotion = async () => {
            if (waits) await answered.promise
            return { name: 'happy' }
        }
        h.options.onHostExchange = ({ emotion, preparation, serve, answer }) => {
            if (!emotion) return serve ? { state: 'closed' } : watcher.promise
            if (!serve) return watcher.promise
            if (answer) {
                answered.resolve(JSON.parse(answer.text))
                return { state: 'closed' }
            }
            ports.push({ preparation, guards: h.runtime.getNativeGenerationGuards() })
            return { state: 'call', id: '1', call: { followUp: true, ...(kind !== 'provider'
                ? { kind: 'replacerBeforeRequest', mode: 'emotion', messages: [{ role: 'user', content: 'classify' }] }
                : { kind: 'provider', name, argument: {
                    prompt_chat: [], mode: 'emotion', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
                    presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
                } }) } }
        }
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(ports).toEqual(waits ? [{ preparation: false, guards: [] }] : [])
            if (waits) expect(await answered.promise).toEqual({ ok: true, ...(plugin && { value: kind === 'provider'
                ? { kind: 'success', value: 'happy' } : [{ role: 'user', content: 'classify' }, { role: 'user', content: 'added' }] }) })
            expect(get(h.current.stores.CharEmotion)[characterId].at(-1)).toEqual(['happy', 'assets/happy.png', expect.any(Number)])
        } finally {
            answered.resolve(undefined)
            watcher.resolve({ state: 'closed' })
            await sending.catch(() => {})
            await plugin?.unload()
        }
    })

    it('keeps a complete history edit between a V3 request patch commit and its acknowledgement', async () => {
        const h = await fixture({ messageCount: 3 })
        h.database.useStreaming = false
        const { precomputedResponseVariants, responseEditReplacement } = await import('../responseVariants')
        const plugin = await loadSendChatPlugin('replacer')
        const lease = await h.runtime.acquireCompleteConversation('request-patch-edit')
        const tail = h.current.selected().chats[0].message[2]
        lease.session.edit(lease.session.locate(2), precomputedResponseVariants({ ...tail, role: 'char' }, [tail.data, 'Alternative']))
        await h.runtime.flushPendingDataLocally('request-patch-variants')
        const provider = h.stubProvider()
        const edited = 'Edited during translation'
        const editedTail = 'Edited latest message'
        h.options.onRequestPatchCommitted = () => {
            const session = h.runtime.getActiveConversationSession()!
            const rows = h.current.selected().chats[0].message
            session.edit(session.locate(1), { ...rows[1], data: edited })
            session.edit(session.locate(2), responseEditReplacement(rows, 2, { ...rows[2], data: editedTail })[0])
            session.updateChatVariables(new Map([['other', 'new']]))
        }
        const answered = deferred<void>()
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise<never>(() => {})
            if (answer) {
                answered.resolve()
                return { state: 'closed' }
            }
            return { state: 'call', id: '1', call: { kind: 'replacerBeforeRequest', mainRequest: true,
                mode: 'model', messages: [{ role: 'assistant', content: tail.data }] } }
        }
        await plugin.api.addRisuReplacer('beforeRequest', async (input: OpenAIChat[]) => {
            await plugin.api.risunestPatchConversation(translationPatch())
            return input
        })
        settlePlugin()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await answered.promise
            await h.finish()
            await expect(sending).resolves.toBe(true)
            await h.runtime.flushPendingDataLocally('request-patch-edit')
            expect(h.cancelReasons).toEqual([])
            expect(h.commands.filter(command => command === 'native_generation_request_patch')).toHaveLength(1)
            const stored = (await h.current.raw.readConversation(characterId, conversationId))!.value
            expect(stored.message).toMatchObject([
                { chatId: 'interaction-0', data: 'Synthetic interaction row 0', __translation: { text: 'earlier', language: 'en' } },
                { chatId: 'interaction-1', data: edited },
                { chatId: 'interaction-2', data: editedTail, __translation: 'latest' },
                { chatId: 'native-answer', data: 'Synthetic native reply' },
            ])
            const candidates = stored.message[2].responseVariants!.candidates
            expect(candidates[0].messages[0]).toMatchObject({ data: editedTail, __translation: 'latest' })
            expect(candidates[1].messages[0]).toMatchObject({ data: 'Alternative' })
            expect(candidates[1].messages[0]).not.toHaveProperty('__translation')
            expect(stored.scriptstate).toEqual({ $bridge: 'on', $other: 'new' })
            expect(provider).not.toHaveBeenCalled()
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            lease.release()
            await plugin.unload()
        }
    })

    it.each([
        { mode: 'complete', streaming: false, grant: true },
        { mode: 'windowed', streaming: false, grant: true },
        { mode: 'windowed', streaming: true, grant: true },
        { mode: 'windowed', streaming: true, grant: false },
        { mode: 'windowed', streaming: true, grant: 'after pagehide' },
    ] as const)('keeps V3 request patches and one native reply ($mode, streaming=$streaming, grant=$grant)', async ({ mode, streaming, grant }) => {
        const h = await fixture({ messageCount: 3 })
        h.database.useStreaming = streaming
        h.options.pageCalls = !streaming
        if (streaming) h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const plugin = await loadSendChatPlugin(streaming ? 'replacerOnly' : 'replacer')
        const lease = mode === 'complete' ? await h.runtime.acquireCompleteConversation('request-patch') : null
        const provider = h.stubProvider()
        const { alertStore } = h.current.stores
        const original = await h.lastStoredMessage()
        const patch = translationPatch()
        const messages = [{ role: 'user' as const, content: original.data }]
        const answers: unknown[] = []
        const closed = deferred<void>()
        const outcomes: string[] = []
        let beforeTail: Message | undefined
        let sameRevision = false
        const variablesAtAnswer: unknown[] = []
        const reply = 'Synthetic native reply'
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise<never>(() => {})
            if (!answer) return { state: 'call', id: '1',
                call: { kind: 'replacerBeforeRequest', mainRequest: true, mode: 'model', messages } }
            answers.push(JSON.parse(answer.text))
            variablesAtAnswer.push({ ...h.current.selected().chats[0].scriptstate })
            if (answer.id === '1' && !streaming) return { state: 'call', id: '2',
                call: { kind: 'replacerAfterRequest', mainRequest: true, mode: 'model', text: reply } }
            closed.resolve()
            return { state: 'closed' }
        }
        await plugin.api.addRisuReplacer('beforeRequest', async (input: OpenAIChat[]) => {
            if (streaming) {
                // Return before the permission dialog resolves. The host must still drain the write.
                void plugin.api.risunestPatchConversation(patch).then(
                    result => outcomes.push(result.status), error => outcomes.push(String(error)))
            } else {
                const refused = await plugin.api.risunestPatchConversation({
                    characterId, conversationId, mutationId: 'rewrite',
                    messages: [{ index: 2, messageId: 'interaction-2', set: { data: 'Blocked rewrite' } }],
                })
                const saved = await plugin.api.risunestPatchConversation(patch)
                beforeTail = await h.visibleTail()
                const reordered = await plugin.api.risunestPatchConversation({
                    characterId, conversationId, mutationId: 'reordered',
                    messages: [{ index: 0, messageId: 'interaction-0', set: { __translation: { language: 'en', text: 'earlier' } } }],
                })
                outcomes.push(refused.status, saved.status, reordered.status)
                sameRevision = saved.revision === reordered.revision
            }
            return input
        })
        if (!streaming) await plugin.api.addRisuReplacer('afterRequest', async (text: string) => {
            outcomes.push((await plugin.api.risunestPatchConversation(patch)).status)
            const saved = await plugin.api.risunestPatchConversation({
                characterId, conversationId, mutationId: 'summary',
                chatVariables: [{ key: '$summarized', value: true }],
            })
            outcomes.push(saved.status)
            return text
        })
        settlePlugin()
        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        try {
            await h.pending()
            if (streaming) {
                await vi.waitFor(() => expect(get(alertStore).type).toBe('ask'))
                expect(answers, 'the write permission decision precedes the host answer').toEqual([])
                if (grant === 'after pagehide') window.dispatchEvent(new Event('pagehide'))
                alertStore.set({ type: 'none', msg: grant ? 'yes' : 'no' })
            }
            await closed.promise
            expect(answers).toEqual([{ ok: true, value: messages }, ...(streaming ? [] : [{ ok: true, value: reply }])])
            const applied = grant === true
            const denied = grant === 'after pagehide' ? 'PersistentMutationFencedError' : 'dbWrite'
            expect(outcomes).toEqual(streaming ? [applied ? 'applied' : expect.stringContaining(denied)]
                : ['busy', 'applied', 'applied', 'already-applied', 'applied'])
            if (!streaming) expect(sameRevision, 'reordering translation keys keeps the revision').toBe(true)
            const before = applied ? { $bridge: 'on' } : {}
            const variables = streaming ? before : { $bridge: 'on', $summarized: true }
            expect(variablesAtAnswer, 'request variables are visible before native resumes').toEqual(streaming ? [before] : [before, variables])
            expect(h.runtime.getSelectedConversationMode()).toBe(mode)
            if (applied) expect(streaming ? await h.visibleTail() : beforeTail).toMatchObject({ ...original, __translation: 'latest' })
            const writes = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_request_patch')
            expect(writes.map(([, args]) => args.holding)).toEqual(!applied ? [] : streaming ? ['1'] : ['1', '2'])
            await h.finish(false, true, reply)
            await expect(sending).resolves.toBe(true)
            expect(h.cancelReasons).toEqual([])
            expect(provider).not.toHaveBeenCalled()
            await h.runtime.flushPendingDataLocally('request-patch')
            const stored = (await h.current.raw.readConversation(characterId, conversationId))!.value
            expect(stored.message).toMatchObject([
                { chatId: 'interaction-0' }, { chatId: 'interaction-1' }, original, { chatId: 'native-answer', data: reply },
            ])
            if (applied) {
                expect(stored.message[0]).toHaveProperty('__translation', { text: 'earlier', language: 'en' })
                expect(stored.message[2]).toHaveProperty('__translation', 'latest')
                expect(stored.scriptstate).toEqual(variables)
                expect(h.current.selected().chats[0].scriptstate).toEqual(variables)
            } else {
                expect(stored.message[0]).not.toHaveProperty('__translation')
                expect(stored.message[2]).not.toHaveProperty('__translation')
                expect(stored.scriptstate?.$bridge).toBeUndefined()
            }
        } finally {
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            if (h.status().phase === 'running') await h.finish(true, false)
            await sending.catch(() => {})
            lease?.release()
            await plugin.unload()
        }
    })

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
            settlePlugin()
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

    it('waits for a starting plugin and then uses what it registered', async () => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin('replacerOnly')
        const { doingChat } = await import('./generationState')
        const captured = () => [...h.reserveRequests, ...h.previewRequests].map(request => request.host.plugins)
        const started = expect.objectContaining({ settled: true, replacerAfterRequest: 1 })
        try {
            const preview = h.sendChat({ preview: true })
            await new Promise(resolve => setTimeout(resolve, 80))
            expect(captured()).toEqual([])
            await plugin.api.addRisuReplacer('afterRequest', (text: string) => text)
            settlePlugin()
            await expect(preview).resolves.toBe(true)
            expect(captured()).toEqual([started])

            // Another script starts while the first keeps its handlers. Stop ends the wait of a send.
            await plugin.load('synthetic-second-plugin')
            const stop = new AbortController()
            const stopped = h.sendChat({ nativeIntent: 'ordinary', signal: stop.signal })
            await new Promise(resolve => setTimeout(resolve, 80))
            stop.abort()
            await stopped
            expect(captured()).toEqual([started])
            document.querySelectorAll<HTMLIFrameElement>('iframe[data-risu-plugin-frame]').forEach(frame => settlePlugin(frame))
            h.options.onHostExchange = () => ({ state: 'closed' })
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            expect(captured()).toEqual([started, started])
            await h.finish()
            await expect(sending).resolves.toBe(true)
        } finally {
            await plugin.unload()
            await vi.waitFor(() => expect(get(doingChat)).toBe(false))
        }
    })

    it('preview summary saves an after-only Prompt patch', async () => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin('replacer')
        const send = await import('./index.svelte')
        const previous = await h.lastStoredMessage()
        const modes: string[] = []
        try {
            await plugin.api.addRisuReplacer('afterRequest', async (text: string, mode: string) => {
                modes.push(mode)
                const patch = await plugin.api.risunestPatchConversation({
                    characterId, conversationId, mutationId: 'summary', chatVariables: [{ key: '$summary', value: text }],
                })
                return text + ' ' + patch.status
            })
            settlePlugin()
            previewPort(h, { kind: 'replacerAfterRequest', preparing: true, mode: 'memory', text: 'Synthetic summary' },
                answer => ({ prompt: [{ role: 'system', content: JSON.parse(answer.text).value }] }))
            await expect(h.sendChat({ preview: true }), 'Prompt accepts a memory reply').resolves.toBe(true)
            expect(modes).toEqual(['memory'])
            expect(send.previewFormated).toEqual([{ role: 'system', content: 'Synthetic summary applied' }])
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.scriptstate).toEqual({ $summary: 'Synthetic summary' })
            expect(await h.lastStoredMessage()).toEqual(previous)
        } finally {
            await plugin.unload()
        }
    })

    function summaryProvider(name: string, messages: OpenAIChat[]): NativeHostCall {
        return {
            kind: 'provider', name, preparing: true, argument: {
                prompt_chat: messages, mode: 'memory', max_tokens: 20, bias: [], temperature: 1, frequency_penalty: 0,
                presence_penalty: 0, min_p: 0, top_k: 0, top_p: 1, repetition_penalty: 1,
            },
        }
    }

    it('preview summary rejects a provider replaced during permission lookup', async () => {
        const h = await fixture({ messageCount: 2 })
        const { getPluginPermissionStore, installPluginPermissionStore } = await import('../storage/nativePluginPermissions')
        const name = 'synthetic-memory'
        h.database.subModel = 'custom'
        h.database.currentPluginProvider = name
        const plugin = await loadSendChatPlugin('provider')
        const permissions = getPluginPermissionStore()
        const guests: string[] = []
        const provider = (id: string) => async () => {
            guests.push(id)
            return { success: true, content: id }
        }
        try {
            plugin.api.addProvider(name, provider('obsolete'))
            settlePlugin()
            installPluginPermissionStore({
                ...permissions,
                async lastGrantAt(owner, action) {
                    const granted = await permissions.lastGrantAt(owner, action)
                    if (action === 'provider') plugin.api.addProvider(name, provider('replacement'))
                    return granted
                },
            })
            previewPort(h, summaryProvider(name, [{ role: 'user', content: 'Synthetic' }]), () => ({ stopped: true }))
            const outcome = await h.sendChat({ preview: true }).catch(error => error)
            expect(guests.join(), 'Prompt never calls the obsolete provider').toBe('')
            expect(outcome, 'Prompt detects provider replacement').toMatchObject({ message: 'Native preview provider changed' })
        } finally {
            await plugin.unload()
        }
    })

    it.each([true, undefined])('preview reads a plugin stream to its end only for a reader (collectStream=%s)', async collectStream => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const name = 'synthetic-memory'
        h.database.subModel = 'custom'
        h.database.currentPluginProvider = name
        const plugin = await loadSendChatPlugin('provider')
        settlePlugin()
        const chunks = ['First', ' second']
        const cancelled = vi.fn()
        plugin.api.addProvider(name, async () => ({ success: true, content: new ReadableStream<string>({
            pull(controller) {
                if (chunks.length) controller.enqueue(chunks.shift()!)
                else controller.close()
            },
            cancel: cancelled,
        }, { highWaterMark: 0 }) }))
        const answers: unknown[] = []
        try {
            previewPort(h, { ...summaryProvider(name, [{ role: 'user', content: 'Synthetic' }]), collectStream } as NativeHostCall, answer => {
                answers.push([answer.index, answer.chunk, JSON.parse(answer.text).value])
                return answer.chunk ? 'more' : { body: '{"messages":[]}' }
            })
            await expect(h.sendChat({ previewPrompt: true })).resolves.toBe(true)
            expect(answers).toEqual(collectStream ? [
                [0, true, { kind: 'open' }], [1, true, { kind: 'delta', value: 'First' }],
                [2, true, { kind: 'delta', value: ' second' }], [3, undefined, { kind: 'end' }],
            ] : [[0, undefined, { kind: 'open' }]])
            expect(cancelled).toHaveBeenCalledTimes(collectStream ? 0 : 1)
            expect(JSON.parse(send.previewBody)).toEqual({ messages: [] })
        } finally {
            await plugin.unload()
        }
    })

    it('preview summary edits memory and Body messages in order', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const events: string[] = []
        const before = (messages: OpenAIChat[], mode: string) => {
            events.push('before:' + mode)
            return messages.map(message => ({ ...message, content: message.content + ' ' + mode }))
        }
        const after = (text: string, mode: string) => {
            events.push('after:' + mode)
            return mode === 'memory' ? text + ' summarized' : JSON.stringify({ ...JSON.parse(text), edited: true })
        }
        const name = 'synthetic-memory'
        h.database.subModel = 'custom'
        h.database.currentPluginProvider = name
        const plugin = await loadSendChatPlugin('provider')
        settlePlugin()
        plugin.api.addProvider(name, async ({ mode, prompt_chat }) => {
            events.push('provider:' + mode)
            const patch = await plugin.api.risunestPatchConversation({
                characterId, conversationId, mutationId: 'provider', chatVariables: [{ key: '$input', value: prompt_chat[0].content }],
            })
            return { success: true, content: 'Provider ' + patch.status }
        })
        pluginV2.replacerbeforeRequest.add(before)
        pluginV2.replacerafterRequest.add(after)
        try {
            previewPort(h, {
                kind: 'replacerBeforeRequest', preparing: true, mode: 'memory', messages: [{ role: 'user', content: 'Synthetic' }],
            }, answer => {
                const { value } = JSON.parse(answer.text)
                if (answer.id === '1') return summaryProvider(name, value)
                if (answer.id === '2') return { kind: 'replacerAfterRequest', preparing: true, mode: 'memory', text: value.value }
                if (answer.id === '3') return { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'system', content: value }] }
                return { body: JSON.stringify({ messages: value }) }
            })
            await expect(h.sendChat({ previewPrompt: true }), 'Body accepts memory and model edits').resolves.toBe(true)
            expect(events).toEqual(['before:memory', 'provider:v3', 'after:memory', 'before:model', 'after:model'])
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.scriptstate).toEqual({ $input: 'Synthetic memory' })
            expect(JSON.parse(send.previewBody)).toEqual({ messages: [{ role: 'system', content: 'Provider applied summarized model' }], edited: true })
        } finally {
            pluginV2.replacerbeforeRequest.delete(before)
            pluginV2.replacerafterRequest.delete(after)
            await plugin.unload()
        }
    })

    it.each(['bodyIntercepter', 'toolRoundIntercepter'] as const)('preview summary uses only the captured Prompt body interceptor (%s)', async kind => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin('replacer')
        const send = await import('./index.svelte')
        const late = vi.fn(() => ({ prompt: 'Late replacement' }))
        try {
            await plugin.api.registerBodyIntercepter(async (body: { prompt: string }, label: string) => {
                await plugin.api.registerBodyIntercepter(late)
                return { prompt: body.prompt + ' ' + label }
            })
            settlePlugin()
            previewPort(h, { kind, preparing: true, label: 'openai', body: { prompt: 'Synthetic' } }, answer => {
                const { value } = JSON.parse(answer.text)
                return { prompt: [{ role: 'system', content: (kind === 'toolRoundIntercepter' ? value.replacement : value).prompt }] }
            })
            await expect(h.sendChat({ preview: true }), 'Prompt accepts the captured interceptor').resolves.toBe(true)
            expect(send.previewFormated).toEqual([{ role: 'system', content: 'Synthetic openai' }])
            expect(late).not.toHaveBeenCalled()
        } finally {
            await plugin.unload()
        }
    })

    it.each(['input', 'question'] as const)('answers the page calls of a start trigger in a preview while plugins can still save (%s)', async dialog => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const send = await import('./index.svelte')
        h.database.characters[0].triggerscript = [{ comment: '', type: 'start', conditions: [], effect: [] }]
        const plugin = await loadSendChatPlugin('replacer')
        settlePlugin()
        const answers: unknown[] = []
        const calls = pageCalls()
        const order = [calls[dialog], { ...calls.avatar, characterId } as NativeHostCall, calls.image, calls.drawn]
        const stored: string[] = []
        const { configureActiveBlobStore } = await import('../storage/platformBlobStore')
        const { createStorageMutationGate } = await import('../storage/storageMutationGate')
        configureActiveBlobStore(createStorageMutationGate(), {
            putNewInlayImage: async (key: string) => { stored.push(key); return {} },
        } as unknown as BlobStore)
        previewPort(h, order[0], answer => {
            answers.push(JSON.parse(answer.text))
            return order[answers.length] ?? { prompt: [{ role: 'system', content: 'Synthetic' }] }
        })
        const preview = h.sendChat({ preview: true })
        void preview.catch(() => {})
        try {
            await vi.waitFor(() => expect(get(alertStore)).toMatchObject({ type: 'input', msg: 'Where?' }))
            await plugin.api._setPluginStorage('during', 'saved')
            alertStore.set({ type: 'none', msg: 'Typed name' })
            await expect(preview).resolves.toBe(true)
            // The synthetic character has no image, and no image provider is set.
            expect(answers).toEqual([{ ok: true, value: 'Typed name' }, { ok: true, value: '' }, { ok: true, value: 'null' }, { ok: true }])
            expect(stored).toEqual(['drawn'])
            expect(send.previewFormated).toEqual([{ role: 'system', content: 'Synthetic' }])
        } finally {
            if (alertStore.dialogVisible()) alertStore.set({ type: 'none', msg: '' })
            await preview.catch(() => {})
            await plugin.unload()
        }
    })

    it('serves the model request of a start trigger in a preview', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const name = 'synthetic-trigger'
        h.database.subModel = 'pluginmodel:::' + name
        const plugin = await loadSendChatPlugin('provider')
        const seen: unknown[] = []
        plugin.api.addProvider(name, async ({ prompt_chat }) => {
            seen.push(prompt_chat)
            return { success: true, content: 'Synthetic answer' }
        })
        const edit = (messages: OpenAIChat[], mode: string) => messages.map(message => ({ ...message, content: message.content + ' ' + mode }))
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        pluginV2.replacerbeforeRequest.add(edit)
        settlePlugin()
        try {
            previewPort(h, { kind: 'replacerBeforeRequest', preparing: true, mode: 'submodel', messages: [{ role: 'user', content: 'Ask' }] }, answer => {
                const { value } = JSON.parse(answer.text)
                if (answer.id === '2') return { prompt: [{ role: 'system', content: value.value }] }
                const call = summaryProvider(name, value) as Extract<NativeHostCall, { kind: 'provider' }>
                return { ...call, argument: { ...call.argument!, mode: 'submodel' } }
            })
            await expect(h.sendChat({ preview: true })).resolves.toBe(true)
            expect(h.previewRequests[0].host.plugins?.scriptProviders).toContainEqual(expect.objectContaining({ name, registered: true }))
            expect(seen).toEqual([[{ role: 'user', content: 'Ask submodel' }]])
            expect(send.previewFormated).toEqual([{ role: 'system', content: 'Synthetic answer' }])
        } finally {
            pluginV2.replacerbeforeRequest.delete(edit)
            await plugin.unload()
        }
    })

    it('lists the page tools of a Body preview while the listing plugin saves', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const { registerMCPModule, unregisterMCPModule } = await import('./mcp/pluginmcp')
        const calls = pageCalls()
        const entry = 'plugin:synthetic'
        h.database.modules = [{ name: 'Tools', description: '', id: 'synthetic-tools', mcp: { url: entry } }]
        h.database.enabledModules = ['synthetic-tools']
        const plugin = await loadSendChatPlugin('replacer')
        settlePlugin()
        await registerMCPModule({ identifier: entry, name: entry, version: '1', description: '' }, async () => {
            await plugin.api._setPluginStorage('listing', 'saved')
            return [{ name: 'lookup', description: 'Synthetic', inputSchema: { type: 'object' } }]
        }, async () => { throw new Error('A preview ran a tool') })
        try {
            previewPort(h, calls.initialize, answer => answer.id === '1' ? calls.list
                : { body: JSON.stringify(JSON.parse(answer.text).value) })
            await expect(h.sendChat({ previewPrompt: true })).resolves.toBe(true)
            expect(JSON.parse(send.previewBody)).toEqual([{ name: 'lookup', description: 'Synthetic', inputSchema: { type: 'object' } }])
        } finally {
            await unregisterMCPModule(entry)
            await plugin.unload()
        }
    })

    it('preview summary closes on selection loss while the native request is pending', async () => {
        const h = await fixture({ messageCount: 2 })
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const before = (messages: OpenAIChat[]) => messages
        const answered = deferred<string>()
        const request = deferred<NativeGenerationPreview>()
        const waiting = deferred<NativeHostExchange>()
        h.options.onPreview = () => request.promise
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return waiting.promise
            if (!answer) return { state: 'call', id: '1', call: {
                kind: 'replacerBeforeRequest', preparing: true, mode: 'memory', messages: [{ role: 'user', content: 'Synthetic' }],
            } }
            answered.resolve(JSON.parse(answer.text).value[0].content)
            return waiting.promise
        }
        pluginV2.replacerbeforeRequest.add(before)
        vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval'] })
        const outcome = h.sendChat({ preview: true }).catch(error => error)
        try {
            expect(await Promise.race([answered.promise, outcome]), 'Prompt served a memory request').toBe('Synthetic')
            h.current.stores.selectedCharID.set(-1)
            await vi.advanceTimersByTimeAsync(1000)
            expect(h.previewPorts.some(port => port.close && port.operation === h.previewRequests[0].operation),
                'Prompt closes before the native result').toBe(true)
            expect(await outcome).toMatchObject({ name: 'PersistentMutationFencedError' })
        } finally {
            waiting.resolve({ state: 'closed' })
            request.resolve({ stopped: true })
            await outcome
            vi.useRealTimers()
            pluginV2.replacerbeforeRequest.delete(before)
        }
    })

    it('preview summary stops on pagehide during a pending memory request', async () => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const original = send.previewFormated
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const pending = deferred<string>()
        const after = () => {
            window.dispatchEvent(new Event('pagehide'))
            return pending.promise
        }
        pluginV2.replacerafterRequest.add(after)
        try {
            previewPort(h, { kind: 'replacerAfterRequest', preparing: true, mode: 'memory', text: 'Synthetic summary' },
                () => ({ stopped: true }))
            await expect(h.sendChat({ preview: true }).catch(error => error.name), 'Prompt cancels a pending memory reply').resolves.toBe('AbortError')
            expect(h.previewPorts.at(-1)).toMatchObject({ operation: h.previewRequests[0].operation, close: true })
            expect(send.previewFormated).toBe(original)
        } finally {
            pending.resolve('Late summary')
            pluginV2.replacerafterRequest.delete(after)
        }
    })

    it('preview hooks return only blank decisions and show the accepted edit once', async () => {
        const { h, history } = await processEmotionFixture()
        const send = await import('./index.svelte')
        const previous = await h.lastStoredMessage()
        const plugin = await loadSendChatPlugin('replacer')
        const events: string[] = []
        const before = { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'user', content: 'row' }] } satisfies NativeHostCall
        try {
            await plugin.api.addRisuReplacer('beforeRequest', (messages: OpenAIChat[]) => {
                events.push('before')
                return messages.map(message => ({ ...message, content: message.content + ' edited' }))
            })
            await plugin.api.addRisuReplacer('afterRequest', async (text: string, mode: string) => {
                events.push(mode + ':' + text)
                expect(history()).toEqual(['Happy', 'Sad'])
                if (text === 'first row edited') {
                    await plugin.api.risunestPatchConversation({
                        characterId, conversationId, mutationId: 'blank', chatVariables: [{ key: '$blank', value: true }],
                    })
                    await plugin.api.addRisuReplacer('afterRequest', () => 'late')
                    return '\uFEFF \n'
                }
                return text + ' on page'
            })
            settlePlugin()
            previewPort(h, before, (answer): NativeHostCall | NativeGenerationPreviewReply => {
                const reply = JSON.parse(answer.text)
                if (answer.id === '1') return { kind: 'previewBody', body: 'first ' + reply.value[0].content, processEmotions: ['Happy', 'Sad'] }
                if (answer.id === '3') return { kind: 'previewBody', body: 'next ' + reply.value[0].content }
                expect(reply).toEqual({ ok: true, value: answer.id === '2' })
                return answer.id === '2' ? before : { bodyHandled: true }
            })
            await expect(h.sendChat({ previewPrompt: true })).resolves.toBe(true)
            expect(events).toEqual(['before', 'model:first row edited', 'before', 'model:next row edited'])
            expect(send.previewBody).toBe('next row edited on page')
            expect(history()).toEqual(['Happy', 'Sad'])
            expect((await h.current.raw.readConversation(characterId, conversationId))!.value.scriptstate).toEqual({ $blank: true })
            expect(await h.lastStoredMessage()).toEqual(previous)
        } finally { await plugin.unload() }
    })

    it('says that a preview ended when the core refuses its exchange, and ends it there when the first closes are lost', async () => {
        const h = await fixture({ messageCount: 2 })
        const reply = deferred<NativeGenerationPreviewReply>()
        let lostCloses = 3
        let ended = false
        h.options.onPreview = () => reply.promise
        h.options.onPreviewClose = () => {
            if (lostCloses-- > 0) throw new Error('Synthetic lost close')
            ended = true
        }
        h.options.onHostExchange = async ({ serve }) => {
            if (!serve) return new Promise<never>(() => {})
            throw { code: 'validation', message: 'native-generation:store-unavailable' }
        }
        try {
            await expect(h.sendChat({ previewPrompt: true })).rejects
                .toThrow(await interruptedText('native-generation:store-unavailable'))
            expect(ended).toBe(true)
        } finally { reply.resolve({ stopped: true }) }
    })

    it.each([false, true])('preview hooks report an afterRequest error without replay (nonterminal=%s)', async nonterminal => {
        const { h, history } = await processEmotionFixture()
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const send = await import('./index.svelte')
        const original = send.previewBody
        const failure = new Error('Synthetic afterRequest failure')
        const after = vi.fn(() => {
            expect(history()).toEqual(['Happy', 'Happy', 'Sad'])
            throw failure
        })
        api.addRisuReplacer('afterRequest', after)
        try {
            await expect(h.sendChat({ preview: true })).resolves.toBe(true)
            expect(after).not.toHaveBeenCalled()
            h.options.processEmotions = ['Sad']
            if (nonterminal) previewPort(h, { kind: 'previewBody', body: 'first', processEmotions: ['Sad'] }, () => ({ stopped: true }))
            await expect(h.sendChat({ previewPrompt: true }), 'preview hooks propagate afterRequest errors').rejects.toBe(failure)
            expect(after).toHaveBeenCalledTimes(1)
            expect(h.previewRequests.map(request => request.kind)).toEqual(['prompt', 'body'])
            expect(h.previewPorts.filter(port => port.answer)).toEqual([])
            expect(send.previewBody).toBe(original)
            expect(history()).toEqual(['Happy', 'Happy', 'Sad'])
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

    it.each([
        { kind: 'editprocess' }, { kind: 'afterRequest' }, { kind: 'remote preview' },
    ] as const)('preview hooks release a pending $kind on selection loss', async ({ kind }) => {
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
        const handlers = kind === 'editprocess' ? pluginV2.editprocess : kind === 'afterRequest' ? pluginV2.replacerafterRequest : null
        handlers?.add(blocked)
        if (kind === 'remote preview') h.options.onPreview = async () => ({ body: await blocked() })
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
            handlers?.delete(blocked)
            vi.useRealTimers()
        }
        expect(send.previewBody).toBe(original)
    })

    it.each(['editprocess', 'previewBody'] as const)('preview hooks stop on pagehide during %s', async kind => {
        const h = await fixture({ messageCount: 2 })
        const send = await import('./index.svelte')
        const original = send.previewFormated
        const originalBody = send.previewBody
        const { pluginV2 } = await import('../plugins/plugins.svelte')
        const pending = deferred<string>()
        const process = () => {
            window.dispatchEvent(new Event('pagehide'))
            return pending.promise
        }
        const handlers = kind === 'editprocess' ? pluginV2.editprocess : pluginV2.replacerafterRequest
        handlers.add(process)
        try {
            previewPort(h, kind === 'editprocess' ? { kind: 'script', mode: 'editprocess', text: 'Synthetic row' }
                : { kind: 'previewBody', body: 'first' }, () => ({ stopped: true }))
            const args = kind === 'editprocess' ? { preview: true } : { previewPrompt: true }
            await expect(h.sendChat(args), 'preview hooks abort on pagehide').rejects.toMatchObject({ name: 'AbortError' })
            expect(h.previewPorts.filter(port => port.answer)).toEqual([])
            expect(h.previewPorts.at(-1)).toMatchObject({ operation: h.previewRequests[0].operation, close: true })
            expect(send.previewFormated).toBe(original)
            expect(send.previewBody).toBe(originalBody)
        } finally {
            pending.resolve('Late edit')
            handlers.delete(process)
        }
    })

    it('sends a plugin message natively from the revision that holds its row', async () => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin()
        settlePlugin()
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

    it('takes a plugin message back whose reply the app refuses', async () => {
        const h = await fixture({ messageCount: 2 })
        const plugin = await loadSendChatPlugin()
        h.options.unsupported = 'fallbackModels'
        const provider = h.stubProvider()
        try {
            await expect(plugin.sendChat('Synthetic refused question')).resolves.toBe(false)
            expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }])
            await expectRefused(h, 'fallbackModels')
            expect(provider).not.toHaveBeenCalled()
            expect(await storedRowsAfter(h, 2)).toEqual([])
        } finally { await plugin.unload() }
    }, 30_000)

    it('blocks a plugin provider selected by the bound preset before any send', async () => {
        const h = await fixture({ messageCount: 2 })
        const selected = h.database.botPresets[h.database.botPresetsId]
        const bound = await h.current.database.addPresetFrom(selected.id, preset => {
            preset.aiModel = 'pluginmodel:::synthetic'
            preset.fallbackModels = { ...h.database.fallbackModels, model: ['ollama-hosted'] }
        })
        h.current.selected().chats[0].promptPresetId = bound
        h.options.unsupported = 'memory'
        const plugin = await loadSendChatPlugin('sendChatWithProvider')
        const provider = h.stubProvider()
        try {
            plugin.api.addProvider('synthetic', async () => ({ success: true, content: 'Synthetic plugin reply' }))
            expect(h.database.aiModel).toBe('ollama-hosted')
            await expect(plugin.sendChat('')).rejects.toThrow('Sending chat with plugin-based model is currently blocked')
            expect(h.reserveRequests).toEqual([])
            expect(provider).not.toHaveBeenCalled()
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
        const { DevToolConversationLease } = await import('../../lib/SideBars/devToolLease')
        const acquisitions = vi.spyOn(DevToolConversationLease.prototype, 'acquire').mock.results
        const panel = document.createElement('div')
        document.body.append(panel)
        mounted = h.current.svelte.mount(DevTool, { target: panel })
        h.current.svelte.flushSync()
        // The panel shows its actions once it holds the complete conversation. Loading that conversation acquires it again.
        let ready = false
        for (let index = 0; index < acquisitions.length; index++) ready = await acquisitions[index].value
        expect(ready, 'the panel holds the conversation').toBe(true)
        const button = async (text: string) => {
            await h.current.svelte.tick()
            const found = [...panel.querySelectorAll('button')].find(candidate => candidate.textContent?.trim() === text)
            expect(found, text).toBeDefined()
            return found!
        }
        ;(await button(name)).click()
        return { panel, run: await button('Run') }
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

    it('clears only the hotkey preview wait, shows a failed preset draw and shows the next request', async () => {
        const h = await fixture({ messageCount: 2 })
        const { alertStore } = h.current.stores
        const { initHotkey } = await import('../hotkey')
        vi.stubGlobal('__TAURI_OS_PLUGIN_INTERNALS__', { platform: 'windows' })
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
        expect(get(alertStore)).toMatchObject({ type: 'error', msg: expect.stringContaining('Synthetic draw failure') })
        alertStore.set({ type: 'none', msg: '' })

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
    }

    /** The stored reply comes before the page has taken it over. */
    async function sendsEnded() {
        const { doingChat } = await import('./generationState')
        await vi.waitFor(() => expect(get(doingChat)).toBe(false), { timeout: 10_000 })
    }

    it('runs each autopilot entry as an ordinary Send over the conversation the previous send stored', async () => {
        const h = await fixture({ messageCount: 2 })
        const reserved: Awaited<ReturnType<typeof reservedTail>>[] = []
        h.options.onReserve = async () => { reserved.push(await reservedTail(h, 2)) }
        await runAutopilot(h)
        await h.finish()
        await h.pending()
        await h.finish(false, true, 'Synthetic second reply')
        await vi.waitFor(async () => expect(await storedRowsAfter(h, 2)).toHaveLength(4), { timeout: 10_000 })
        await sendsEnded()
        expect(h.reserveRequests.map(request => request.intent)).toEqual([{ kind: 'ordinary' }, { kind: 'ordinary' }])
        expect(reserved).toMatchObject([
            { atReservedRevision: true, rows: [{ data: 'Synthetic interaction row 1' },
                { role: 'user', data: 'Synthetic autopilot first', chatId: expect.stringMatching(/./) }] },
            { atReservedRevision: true, rows: [{ role: 'char', data: 'Synthetic native reply' },
                { role: 'user', data: 'Synthetic autopilot second', chatId: expect.stringMatching(/./) }] },
        ])
        expect(await storedRowsAfter(h, 2)).toMatchObject([
            { role: 'user', data: 'Synthetic autopilot first' }, { role: 'char', data: 'Synthetic native reply' },
            { role: 'user', data: 'Synthetic autopilot second' }, { role: 'char', data: 'Synthetic second reply' },
        ])
        // The stored chat has no greeting of its own, so the page goes on showing the default one.
        expect(h.current.database.getCurrentChat().fmIndex).toBe(-1)
    }, 30_000)

    it('leaves the rest of the autopilot when another chat is opened during a reply', async () => {
        const h = await fixture({ messageCount: 2 })
        const { changeChatTo } = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        await expect(changeChatTo(conversationId)).resolves.toBe(true)
        await runAutopilot(h)
        await expect(changeChatTo(other)).resolves.toBe(true)
        await h.finish()
        const { doingChat } = await import('./generationState')
        await vi.waitFor(() => expect(get(doingChat)).toBe(false), { timeout: 10_000 })
        expect(await storedRowsAfter(h, 2)).toMatchObject([
            { role: 'user', data: 'Synthetic autopilot first' }, { role: 'char', data: 'Synthetic native reply' },
        ])
        expect((await h.current.raw.readConversation(characterId, other))!.value.message).toEqual([])
        expect(h.reserveRequests).toHaveLength(1)
        expect((await leftOutNotice())?.items).toEqual(['autopilot'])
    }, 30_000)

    it('names the parts of a multisend that were left out with the chat, and not after its last part', async () => {
        const h = await fixture({ messageCount: 2 })
        const { changeChatTo } = await import('../globalApi.svelte')
        await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
        const other = h.runtime.captureSelectedConversationTarget()!.conversationId
        const { multiSend } = await import('./multiSend')
        const { reserveGeneration } = await import('./generationState')
        for (const [text, items] of [['only', undefined], ['first|||second', ['multisend']]] as const) {
            await expect(changeChatTo(conversationId)).resolves.toBe(true)
            const lease = await h.runtime.acquireCompleteConversation('test-multisend')
            const reservation = reserveGeneration()!
            try {
                const sending = multiSend(text, { signal: new AbortController().signal, reservation }, true)
                await h.pending()
                await expect(changeChatTo(other)).resolves.toBe(true)
                await h.finish()
                await expect(sending).resolves.toBe('left')
            } finally {
                reservation.release()
                lease.release()
            }
            expect((await leftOutNotice())?.items).toEqual(items)
        }
    }, 30_000)

    it('runs the next autopilot entry after a failure that the send reports', async () => {
        const h = await fixture({ messageCount: 2 })
        Object.assign(h.database, reverseProxy)
        h.options.failure = reportedReplies[0].failure
        await runAutopilot(h)
        await h.finish(true, false)
        await h.pending()
        await h.finish()
        await vi.waitFor(async () => expect(await storedRowsAfter(h, 2)).toHaveLength(3), { timeout: 10_000 })
        await sendsEnded()
        expect(await storedRowsAfter(h, 2)).toMatchObject([
            { role: 'user', data: 'Synthetic autopilot first' },
            { role: 'user', data: 'Synthetic autopilot second' }, { role: 'char', data: 'Synthetic native reply' },
        ])
    }, 30_000)

    describe('writes to a chat while a native send runs', () => {
        const added = 'Added while the send runs'
        const messagesKey = JSON.stringify(['messages', characterId, conversationId])
        const variablesKey = JSON.stringify(['conversation', characterId, conversationId, 'scriptstate'])
        const stored = async (h: Harness) => (await h.current.raw.readConversation(characterId, conversationId))!.value
        const storedData = async (h: Harness) => (await stored(h)).message.map(row => row.data)
        const shownData = async (h: Harness) => {
            const source = h.runtime.getActiveConversationViewportSource()!
            const { totalMessages } = source.snapshot()
            if (totalMessages) await source.ensureRange({ startIndex: 0, limit: totalMessages, reason: 'viewport' })
            return Array.from({ length: totalMessages }, (_, index) => source.snapshot().rowAt(index)?.message.data)
        }
        /** Shows the chat on a visible page, which reads the text of a streamed send. */
        async function showChat(h: Harness) {
            vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
            const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
            const target = document.createElement('div')
            document.body.append(target)
            mounted = h.current.svelte.mount(DefaultChatScreen, { target })
            return target
        }
        const append = (rows: Message[]): Message[] => [...rows, { chatId: 'added-row', role: 'user', data: added }]
        const editAt = (index: number, data: string) => (rows: Message[]) => rows.map((row, at) => at === index ? { ...row, data } : row)

        /** Presses a button of the chat. The app core runs its script and stores the change on the revision the page holds. */
        async function pressButton(h: Harness, change: (rows: Message[]) => Message[], press?: () => Promise<unknown>) {
            const { runChatInteraction } = await import('./nativeInteraction')
            const invoke = boundary.invoke.getMockImplementation()!
            boundary.invoke.mockImplementation(async (command, args) => {
                if (command === 'native_script_input_host_exchange') return { state: 'closed' }
                if (command !== 'native_script_interaction') return invoke(command, args)
                const { expectedRevision } = args.request
                const { revision, value } = (await h.current.raw.readConversation(characterId, conversationId))!
                if (revision !== expectedRevision) return { kind: 'stale', reason: 'revision' }
                const commit = await h.current.raw.commit({ expectedRevision,
                    conversations: [{ type: 'replace-range', characterId, conversationId, start: 0, deleteCount: value.message.length, messages: change(value.message) }],
                    unitMutations: [{ type: 'set', key: variablesKey, value: { ...value.scriptstate, $pressed: 'yes' } }] })
                return { kind: 'committed', revision: commit.revision, affectedUnitKeys: [messagesKey, variablesKey],
                    end: { ran: true, stopped: false, timedOut: false } }
            })
            try { await (press?.() ?? runChatInteraction({ kind: 'button', data: 'press' }, () => 0, undefined)) }
            finally { boundary.invoke.mockImplementation(invoke) }
        }

        it('shows what a waiting start trigger stored, and stores the button press that it waits for', async () => {
            const h = await fixture({ messageCount: 3 })
            const provider = h.stubProvider()
            const seen: unknown[] = []
            h.options.onPreparation = async progress => {
                const { revision, value } = (await h.current.raw.readConversation(characterId, conversationId))!
                const commit = await h.current.raw.commit({ expectedRevision: revision,
                    unitMutations: [{ type: 'set', key: variablesKey, value: { ...value.scriptstate, $waiting: 'yes' } }] })
                progress.onmessage({ stored: commit.revision })
                await vi.waitFor(() => expect(h.current.selected().chats[0].scriptstate?.$waiting).toBe('yes'))
                await pressButton(h, append)
                seen.push((await stored(h)).scriptstate)
            }
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            try {
                await h.pending()
                await h.finish()
                await expect(sending).resolves.toBe(true)
                expect(seen).toEqual([{ $waiting: 'yes', $pressed: 'yes' }])
                expect((await storedData(h)).slice(-2)).toEqual([added, 'Synthetic native reply'])
                expect(await shownData(h)).toEqual(await storedData(h))
                expect(h.cancelReasons).toEqual([])
                expect(provider).not.toHaveBeenCalled()
            } finally {
                if (h.status().phase === 'running') await h.finish(false, false)
                await sending.catch(() => {})
            }
        })

        it.each(['patch', 'slash command'] as const)('stores the change of a %s at once, and the reply follows it', async writer => {
            const h = await fixture({ messageCount: 3 })
            const provider = h.stubProvider()
            const plugin = writer === 'patch' ? await loadSendChatPlugin('replacer') : null
            if (plugin) settlePlugin()
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            try {
                await h.pending()
                const before = await storedData(h)
                if (plugin) await plugin.api.risunestPatchConversation(translationPatch())
                else {
                    const { processMultiCommand } = await import('./command')
                    const lease = await h.runtime.acquireCompleteConversation('chat-command', h.runtime.captureSelectedConversationTarget()!)
                    try { await processMultiCommand('/send ' + added, undefined, undefined, undefined, 'composer') }
                    finally { lease.release() }
                    await h.runtime.flushPendingDataLocally('synthetic-command')
                }
                const written = plugin ? before : [...before, added]
                expect(h.status().phase).toBe('running')
                expect(await storedData(h)).toEqual(written)
                expect(await shownData(h)).toEqual(written)
                await h.finish()
                await expect(sending).resolves.toBe(true)
                expect(await storedData(h)).toEqual([...written, 'Synthetic native reply'])
                expect(await shownData(h)).toEqual([...written, 'Synthetic native reply'])
                if (plugin) expect(await stored(h)).toMatchObject({ scriptstate: { $bridge: 'on' },
                    message: [{ __translation: { text: 'earlier' } }, {}, { __translation: 'latest' }, {}] })
                expect(h.cancelReasons).toEqual([])
                expect(provider).not.toHaveBeenCalled()
            } finally {
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
                await plugin?.unload()
            }
        })

        it.each([
            { route: 'Send', streaming: true }, { route: 'Continue', streaming: true }, { route: 'automatic Continue', streaming: false },
            { route: 'Send', streaming: true, inReply: true }, { route: 'Continue', streaming: true, inReply: true },
        ] as { route: 'Send' | 'Continue' | 'automatic Continue'; streaming: boolean; inReply?: boolean }[])('keeps the place of a reply that began before a pressed button adds a message ($route, streaming=$streaming, inReply=$inReply)', async ({ route, streaming, inReply }) => {
            const h = await fixture({ messageCount: 2, realChat: streaming })
            h.database.useSayNothing = false
            h.database.useStreaming = streaming
            const target = streaming ? await showChat(h) : null
            const begun = deferred<void>()
            const closed = deferred<NativeGenerationStreamUpdate>()
            if (streaming) h.options.onStream = async have => {
                if (!have) return { sequence: '1', keep: 0, append: inReply ? '<p><button risu-btn="press">Press</button></p>' : 'Synthetic', closed: false }
                begun.resolve()
                return closed.promise
            }
            const invoke = boundary.invoke.getMockImplementation()!
            boundary.invoke.mockImplementation(async (command, args) => command === 'text_markdown'
                ? args.request.texts.map(({ text }: { text: string }) => ({ kind: 'html', html: text })) : invoke(command, args))
            if (route === 'automatic Continue') h.database.autoContinueChat = true
            const [first, last] = await storedData(h)
            const sending = h.sendChat({ nativeIntent: 'ordinary', continue: route === 'Continue' })
            try {
                await h.pending()
                if (route === 'automatic Continue') {
                    await h.finish(false, true, 'Unfinished', { kind: 'continue', usedContinueTokens: 8, unfinished: true })
                    await Promise.race([h.pending(), sending])
                }
                if (streaming) await begun.promise
                await pressButton(h, append, inReply ? async () => {
                    target!.querySelector<HTMLElement>('[data-native-live-reply] [risu-btn]')!.click()
                    await vi.waitFor(() => expect(target!.querySelector('[data-chat-id="added-row"]')).not.toBeNull())
                } : undefined)
                expect((await storedData(h)).at(-1)).toBe(added)
                if (target) {
                    // The screen lists the newest row first.
                    await h.current.svelte.tick()
                    expect([...target.querySelectorAll<HTMLElement>('.risu-chat')].map(row => row.dataset.chatId))
                        .toEqual(['added-row', ...route === 'Send' ? ['native-answer'] : [], 'interaction-1', 'interaction-0', ''])
                    expect(target.querySelector('[data-native-live-reply]')?.querySelector<HTMLElement>('.risu-chat')?.dataset.chatId)
                        .toBe(route === 'Send' ? 'native-answer' : 'interaction-1')
                }
                closed.resolve({ sequence: '1', keep: 0, append: '', closed: true })
                const final = route === 'Send' ? 'Synthetic native reply' : route === 'Continue' ? last + ' continued' : 'Unfinished and its end.'
                await h.finish(false, true, final)
                await expect(sending).resolves.toBe(true)
                const rows = route === 'Continue' ? [first, final, added] : [first, last, final, added]
                expect(await storedData(h)).toEqual(rows)
                expect(await shownData(h)).toEqual(rows)
                expect(h.cancelReasons).toEqual([])
            } finally {
                closed.resolve({ sequence: '1', keep: 0, append: '', closed: true })
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
            }
        })

        it.each([
            { route: 'Send', stored: 'one two three edited by a script' }, { route: 'Continue' },
            { route: 'Continue', translate: 'by its button' }, { route: 'Continue', translate: 'not, by its button' },
            { route: 'reroll' }, { route: 'Send', end: 'fails' }, { route: 'Send', end: 'is stopped' }, { route: 'Send', translate: 'during the reply' },
        ] as { route: 'Send' | 'Continue' | 'reroll'; stored?: string; end?: 'fails' | 'is stopped'; translate?: 'by its button' | 'not, by its button' | 'during the reply' }[])(
            'translates a streamed reply once, after it has ended ($route, end=$end, translate=$translate)', async ({ route, stored = 'one two three', end, translate }) => {
                const h = await fixture({ messageCount: 2, realChat: true })
                const auto = !translate || translate === 'not, by its button'
                Object.assign(h.database, { useStreaming: true, autoTranslate: auto, translator: 'ko', translatorInputLanguage: 'en', translatorType: 'google' })
                const { doingChat } = await import('./generationState')
                const asked: string[] = []
                const invoke = boundary.invoke.getMockImplementation()!
                boundary.invoke.mockImplementation(async (command, args) => {
                    if (command === 'text_markdown') return args.request.texts.map(({ text }: { text: string }) => ({ kind: 'html', html: `<p>${text}</p>` }))
                    if (command !== 'translation_start') return invoke(command, args)
                    asked.push(args.request.text)
                    return { done: { returned: `Translated ${args.request.text}`, alert: null } }
                })
                const target = await showChat(h)
                const last = () => target.querySelector<HTMLElement>('.risu-chat')!
                const original = 'Synthetic interaction row 1'
                await vi.waitFor(() => {
                    expect(last().textContent).toContain(auto ? `Translated ${original}` : original)
                    expect(asked).toHaveLength(auto ? 2 : 0)
                })
                const translated = translate !== 'not, by its button'
                if (translate?.endsWith('by its button')) {
                    last().querySelector<HTMLElement>('.button-icon-translate')!.click()
                    await vi.waitFor(() => expect(last().textContent!.includes(`Translated ${original}`)).toBe(translated))
                }
                asked.length = 0
                const parts = ['one', ' two', ' three']
                const read = deferred<void>()
                const closed = deferred<NativeGenerationStreamUpdate>()
                h.options.onStream = async have => {
                    const next = Number(have ?? 0)
                    if (next === 1 && translate === 'during the reply') h.database.autoTranslate = true
                    if (next < parts.length) return { sequence: `${next + 1}`, keep: parts.slice(0, next).join('').length, append: parts[next], closed: false }
                    read.resolve()
                    return closed.promise
                }
                const controller = new AbortController()
                if (route === 'reroll') last().querySelector<HTMLElement>('.button-icon-reroll')!.click()
                const sending = route === 'reroll' ? undefined
                    : h.sendChat({ nativeIntent: 'ordinary', continue: route === 'Continue', signal: controller.signal })
                try {
                    await h.pending()
                    await read.promise
                    expect(target.querySelector('[data-native-live-reply]')?.textContent).toContain('one two three')
                    expect(asked).toEqual([])
                    closed.resolve({ sequence: '3', keep: 0, append: '', closed: true })
                    if (end === 'is stopped') {
                        await h.finish('checkpoint', true, stored)
                        controller.abort()
                    } else await h.finish(end === 'fails', true, stored)
                    await sending?.catch(() => {})
                    await vi.waitFor(() => {
                        expect(get(doingChat)).toBe(false)
                        expect(target.querySelector('[data-native-live-reply]')).toBeNull()
                        expect(last().textContent).toContain(translated ? `Translated ${stored}` : stored)
                    })
                    expect(asked).toEqual(translated ? [stored] : [])
                } finally {
                    closed.resolve({ sequence: '3', keep: 0, append: '', closed: true })
                    if (h.status().phase === 'running') await h.finish(true, false)
                    await sending?.catch(() => {})
                    h.current.stores.alertStore.set({ type: 'none', msg: '' })
                }
            })

        it.each([
            { route: 'Send', defer: true, passes: 1 }, { route: 'Continue', defer: true, passes: 1 }, { route: 'Send', defer: false, passes: 3 },
        ] as const)('evaluates custom HTML that is chosen in an open chat, and $passes time(s) around a reply of three parts ($route, defer=$defer)', async ({ route, defer, passes }) => {
            const h = await fixture({ messageCount: 2, realChat: true })
            Object.assign(h.database, { useStreaming: true, streamingDeferDisplayProcessing: defer })
            h.database.characters[0].firstMessage = 'Synthetic greeting'
            const layouts: (number | 'reply')[] = []
            const invoke = boundary.invoke.getMockImplementation()!
            boundary.invoke.mockImplementation(async (command, args) => {
                if (command === 'render_display_epoch') return 17
                if (command === 'text_markdown') return args.request.texts.map(({ text }: { text: string }) => ({ kind: 'html', html: `<p>${text}</p>` }))
                if (command !== 'render_display_prepare') return invoke(command, args)
                const { markup, context } = args.request
                if (markup) layouts.push(context.transient || context.live ? 'reply' : context.index)
                return { text: args.request.text.replace('{{char}}', 'Synthetic speaker'), reads: [], untracked: false }
            })
            const target = await showChat(h)
            const shown = () => [...target.querySelectorAll<HTMLElement>('.risu-chat')].map(row => row.textContent!.replace(/\s+/g, ' ').trim())
            const stored = ['Synthetic interaction row 1', 'Synthetic interaction row 0', 'Synthetic greeting']
            await vi.waitFor(() => expect(shown()).toEqual(stored.map(text => expect.stringContaining(text))))
            expect(layouts, 'without custom HTML').toEqual([])
            const raw: string[] = []
            const watch = new MutationObserver(() => { if (target.textContent!.includes('{{char}}')) raw.push(target.textContent!) })
            watch.observe(target, { childList: true, characterData: true, subtree: true })
            Object.assign(h.database, { theme: 'customHTML', guiHTML: '<div>{{char}} says: <risutextbox></risutextbox></div>' })
            await vi.waitFor(() => expect(shown()).toEqual(stored.map(text => `Synthetic speaker says: ${text}`)))

            const parts = ['one', ' two', ' three']
            const read = deferred<void>()
            const closed = deferred<NativeGenerationStreamUpdate>()
            h.options.onStream = async have => {
                const next = Number(have ?? 0)
                if (next < parts.length) return { sequence: `${next + 1}`, keep: parts.slice(0, next).join('').length, append: parts[next], closed: false }
                read.resolve()
                return closed.promise
            }
            const sending = h.sendChat({ nativeIntent: 'ordinary', continue: route === 'Continue' })
            try {
                await h.pending()
                await read.promise
                const reply = target.querySelector('[data-native-live-reply]')!
                expect(reply.textContent!.replace(/\s+/g, ' ').trim()).toBe('Synthetic speaker says: one two three')
                expect(layouts.filter(row => row === 'reply')).toHaveLength(passes)
                h.database.guiHTML = '<div>{{char}} wrote: <risutextbox></risutextbox></div>'
                const others = route === 'Send' ? stored : stored.slice(1)
                await vi.waitFor(() => expect(shown()).toEqual(['one two three', ...others].map(text => `Synthetic speaker wrote: ${text}`)))
                closed.resolve({ sequence: '3', keep: 0, append: '', closed: true })
                await h.finish(false, true, 'one two three')
                await sending
                await vi.waitFor(() => expect(target.querySelector('[data-native-live-reply]')).toBeNull())
                expect(shown()[0]).toBe('Synthetic speaker wrote: one two three')
                expect(raw).toEqual([])
            } finally {
                watch.disconnect()
                closed.resolve({ sequence: '3', keep: 0, append: '', closed: true })
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
            }
        })

        const row = (chatId: string, data = chatId): Message => ({ chatId, role: 'user', data })
        it.each([
            { name: 'removes every message', change: () => [], left: ['reply'] },
            { name: 'adds two messages of one ID', change: rows => [...rows, row('new'), row('new', 'again')], left: ['0', '1', '2', 'new', 'again', 'reply'] },
            { continue: true, name: 'inserts a message before the last one', change: rows => rows.toSpliced(2, 0, row('new')), left: ['0', '1', 'new', 'reply'] },
        ] as { continue?: true; name: string; change: (rows: Message[]) => Message[]; left: string[] }[])(
            'places the reply in the chat that a pressed button left when it $name (continue=$continue)', async ({ continue: continued, change, left }) => {
                const h = await fixture({ messageCount: 3 })
                const originals = await storedData(h)
                const expected = left.map(name => name === 'reply' ? 'Synthetic native reply' : originals[Number(name)] ?? name)
                const sending = h.sendChat({ nativeIntent: 'ordinary', continue: continued })
                try {
                    await h.pending()
                    await pressButton(h, change)
                    const beside = continued ? expected.toSpliced(-1, 1, originals[2]) : expected.slice(0, -1)
                    expect(await storedData(h)).toEqual(beside)
                    expect(await shownData(h)).toEqual(beside)
                    await h.finish()
                    await expect(sending).resolves.toBe(true)
                    expect(await storedData(h)).toEqual(expected)
                    expect(await shownData(h)).toEqual(expected)
                    expect((await stored(h)).scriptstate).toMatchObject({ $pressed: 'yes' })
                    expect(h.cancelReasons).toEqual([])
                } finally {
                    if (h.status().phase === 'running') await h.finish(true, false)
                    await sending.catch(() => {})
                }
            })

        it('continues the reply that was stored after an added message', async () => {
            const h = await fixture({ messageCount: 2 })
            h.database.autoContinueChat = true
            const before = await storedData(h)
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            try {
                await h.pending()
                await pressButton(h, append)
                await h.finish(false, true, 'Unfinished', { kind: 'continue', usedContinueTokens: 8, unfinished: true })
                await Promise.race([h.pending(), sending])
                expect(await shownData(h)).toEqual([...before, added, 'Unfinished'])
                await h.finish(false, true, 'Unfinished and its end.')
                await expect(sending).resolves.toBe(true)
                expect(await storedData(h)).toEqual([...before, added, 'Unfinished and its end.'])
                expect(await shownData(h)).toEqual([...before, added, 'Unfinished and its end.'])
                expect(h.cancelReasons).toEqual([])
            } finally {
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
            }
        })

        it('answers an auxiliary request of a button beside the send and stores what it writes', async () => {
            const h = await fixture({ messageCount: 2 })
            const { requestChatData } = await import('./request/request')
            const before = await storedData(h)
            const asked: string[][] = []
            const inner = boundary.invoke.getMockImplementation()!
            boundary.invoke.mockImplementation(async (command, args) => {
                if (command !== 'native_generation_aux_request') return inner(command, args)
                const { revision } = await h.current.raw.readRoot()
                if (revision !== args.request.expectedRevision) return { stale: true }
                asked.push(await storedData(h))
                return { type: 'success', result: 'Synthetic auxiliary reply', model: 'synthetic' }
            })
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            try {
                await h.pending()
                await pressButton(h, append)
                const answer = await requestChatData({ nativeAux: true, formated: [{ role: 'user', content: 'Synthetic question' }], bias: {} }, 'submodel')
                expect(answer).toMatchObject({ type: 'success', result: 'Synthetic auxiliary reply' })
                expect(asked).toEqual([[...before, added]])
                await pressButton(h, rows => [...rows, row('auxiliary-row', answer.result as string)])
                expect(h.status().phase).toBe('running')
                await h.finish()
                await expect(sending).resolves.toBe(true)
                expect(await storedData(h)).toEqual([...before, added, 'Synthetic auxiliary reply', 'Synthetic native reply'])
                expect(await shownData(h)).toEqual([...before, added, 'Synthetic auxiliary reply', 'Synthetic native reply'])
                expect(h.cancelReasons).toEqual([])
            } finally {
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
            }
        })

        it('reports the failure of the provider, and only that, for a send beside an added message', async () => {
            const h = await fixture({ messageCount: 2 })
            const before = await storedData(h)
            h.current.stores.alertStore.set({ type: 'none', msg: '' })
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            const failed = expect(sending).rejects.toThrow('Synthetic provider failure')
            await h.pending()
            await pressButton(h, append)
            await h.finish(true, false)
            await failed
            expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'none' })
            expect(await storedData(h)).toEqual([...before, added])
            expect(await shownData(h)).toEqual([...before, added])
        })

        it.each([
            { name: 'the message a Continue extends', at: 1, checkpoint: false, removed: false },
            { name: 'the stored reply', at: 2, checkpoint: true, removed: false },
            { name: 'the stored reply', at: 2, checkpoint: true, removed: true },
        ])('keeps a change of $name and says that the answer had no place (removed=$removed)', async ({ at, checkpoint, removed }) => {
            const h = await fixture({ messageCount: 2 })
            h.database.useSayNothing = false
            const { language } = await import('../../lang')
            const heard = await observeChatOutput('current')
            const deliver = checkpoint ? holdIgp(h) : null
            const change = () => pressButton(h, removed ? rows => rows.toSpliced(at, 1) : editAt(at, 'Changed by a button'))
            const before = await storedData(h)
            const sending = h.sendChat({ nativeIntent: 'ordinary', continue: !checkpoint })
            try {
                await h.pending()
                // The page answers the output step that follows a stored reply also when the reply is no longer there.
                if (deliver) await deliver('Stored reply', undefined, change)
                else await change()
                await h.finish('stale', false)
                await expect(sending).resolves.toBe(false)
                expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: language.generationConversationChanged })
                const rows = [...before.slice(0, at), ...removed ? [] : ['Changed by a button']]
                expect(await storedData(h)).toEqual(rows)
                expect(await shownData(h)).toEqual(rows)
                expect(heard).toEqual([])
                expect(h.cancelReasons).toEqual([])
                // The chat takes the next change.
                await pressButton(h, append)
                expect(await storedData(h)).toEqual([...rows, added])
            } finally {
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
                h.current.stores.alertStore.set({ type: 'none', msg: '' })
            }
        })

        it.each(['chat', 'character'] as const)('says that the answer had no place when a plugin removes the whole %s', async removed => {
            const other = { characterId: 'other-character', conversationId: 'other-conversation' }
            const h = await fixture({ messageCount: 2, sibling: [row('sibling-row')], extraCharacters: [other] })
            h.database.useSayNothing = false
            const { language } = await import('../../lang')
            const access = await pluginAccess(h, 'synthetic-writer')
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            try {
                await h.pending()
                const database = await access.getDatabaseSnapshot(['characters'], ['characters'])
                const characters = database.characters as Database['characters']
                if (removed === 'character') database.characters = characters.filter(character => character.chaId !== characterId)
                else {
                    const character = characters.find(value => value.chaId === characterId)!
                    character.chats = character.chats.filter(chat => chat.id !== conversationId)
                }
                await access.setDatabase(database, ['characters'])
                await h.runtime.flushPendingDataLocally('synthetic-removal')
                expect(await h.current.raw.readConversation(characterId, conversationId)).toBeNull()
                await h.finish('stale', false)
                await expect(sending).resolves.toBe(false)
                expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: language.generationConversationChanged })
                expect(await h.current.raw.readConversation(characterId, conversationId)).toBeNull()
                expect((await h.current.raw.readCharacter(characterId)) === null).toBe(removed === 'character')
                expect(h.runtime.getNativeGenerationGuards()).toEqual([])
                expect(h.cancelReasons).toEqual([])
            } finally {
                if (h.status().phase === 'running') await h.finish('stale', false)
                await sending.catch(() => {})
                access.closeReadBaselines()
                h.current.stores.alertStore.set({ type: 'none', msg: '' })
            }
        })

        it.each(['edits an earlier message', 'adds a message'] as const)('settles a reroll beside a pressed button that %s', async change => {
            const h = await fixture({ messageCount: 2, realChat: true })
            const { doingChat } = await import('./generationState')
            const { language } = await import('../../lang')
            const target = await showChat(h)
            const [first, original] = await storedData(h)
            const reroll = await vi.waitFor(() => {
                const button = target.querySelector<HTMLButtonElement>('.risu-chat[data-chat-id="interaction-1"] .button-icon-reroll')
                expect(button).toMatchObject({ disabled: false })
                return button!
            })
            reroll.click()
            await h.pending()
            try {
                if (change === 'adds a message') {
                    await pressButton(h, append)
                    await h.finish('stale', false)
                    await vi.waitFor(() => expect(get(doingChat)).toBe(false))
                    expect(get(h.current.stores.alertStore)).toMatchObject({ type: 'error', msg: language.generationConversationChanged })
                    expect(await storedData(h)).toEqual([first, original, added])
                } else {
                    await pressButton(h, editAt(0, 'Changed by a button'))
                    await h.finish()
                    await vi.waitFor(() => expect(get(doingChat)).toBe(false))
                    expect(await storedData(h)).toEqual(['Changed by a button', 'Synthetic native reply'])
                    expect((await stored(h)).message[1].responseVariants!.candidates.map(candidate => candidate.messages.map(row => row.data)))
                        .toEqual([[original], ['Synthetic native reply']])
                }
                expect(await shownData(h)).toEqual(await storedData(h))
                expect((await stored(h)).rerollRecovery).toBeUndefined()
                expect(h.cancelReasons).toEqual([])
            } finally {
                if (h.status().phase === 'running') await h.finish(true, false)
                await vi.waitFor(() => expect(get(doingChat)).toBe(false))
                h.current.stores.alertStore.set({ type: 'none', msg: '' })
            }
        })

        it.each(['prepares', 'streams', 'continues by itself'] as const)('keeps an added message when the person stops a send that %s', async phase => {
            const h = await fixture({ messageCount: 2, realChat: phase === 'streams' })
            const before = await storedData(h)
            const controller = new AbortController()
            const begun = deferred<void>()
            const closed = deferred<NativeGenerationStreamUpdate>()
            const stop = async () => {
                await pressButton(h, append)
                controller.abort()
            }
            if (phase === 'prepares') h.options.onPreparation = stop
            if (phase === 'continues by itself') h.database.autoContinueChat = true
            if (phase === 'streams') {
                h.database.useStreaming = true
                await showChat(h)
                h.options.onStream = async have => {
                    if (!have) return { sequence: '1', keep: 0, append: 'Synthetic', closed: false }
                    begun.resolve()
                    return closed.promise
                }
            }
            const sending = h.sendChat({ nativeIntent: 'ordinary', signal: controller.signal })
            const rows = [...before, ...phase === 'continues by itself' ? ['Unfinished'] : [], added]
            try {
                if (phase !== 'prepares') {
                    await h.pending()
                    if (phase === 'continues by itself') {
                        await h.finish(false, true, 'Unfinished', { kind: 'continue', usedContinueTokens: 8, unfinished: true })
                        await Promise.race([h.pending(), sending])
                    }
                    if (phase === 'streams') await begun.promise
                    await stop()
                    // The app core closes the stream of a stopped send.
                    await h.whenSent('native_generation_cancel')
                    closed.resolve({ sequence: '1', keep: 0, append: '', closed: true })
                }
                await sending
                expect(h.cancelReasons).toEqual(['user'])
                expect(await storedData(h)).toEqual(rows)
                expect(await shownData(h)).toEqual(rows)
                await expectGenerationReleased(h)
            } finally {
                closed.resolve({ sequence: '1', keep: 0, append: '', closed: true })
            }
        })

        const saveOrders = ['two rows', 'a row that grows without waiting', 'a removed row', 'an edit taken back', 'copies of the last save',
            'copies of one read', 'two held reads', 'a row of each of two reads', 'a row of each of three copies', 'copies with a row that grows',
            'a row behind a removed one'] as const satisfies Parameters<typeof import('./tests/streamingPluginWrites').repeatSaves>[0][]
        it.each(saveOrders.flatMap(name => [false, true].map(complete => ({ name, complete }))))(
            'stores every save of a chat that a plugin holds ($name, complete=$complete)', async ({ name, complete }) => {
                const h = await fixture({ messageCount: 3 })
                const { repeatSaves } = await import('./tests/streamingPluginWrites')
                const access = await pluginAccess(h, 'synthetic-writer')
                const call = { pluginName: 'synthetic-writer', signal: new AbortController().signal }
                const index = get(h.current.stores.selectedCharID)
                const page = h.current.selected().chatPage
                const lease = complete ? await h.runtime.acquireCompleteConversation('synthetic-view', h.runtime.captureSelectedConversationTarget()!) : null
                const read = async () => (await access.getChatFromIndex(index, page, call))!
                const chat = await read()
                const sending = h.sendChat({ nativeIntent: 'ordinary' })
                try {
                    await h.pending()
                    const expected = await repeatSaves(name, {
                        chat, read, row: data => ({ role: 'user', data }),
                        save: (saved = chat) => access.setChatToIndex(index, page, saved, call),
                        removeStored: at => pressButton(h, rows => rows.toSpliced(at, 1)),
                    })
                    expect(await storedData(h)).toEqual(expected)
                    expect(await shownData(h)).toEqual(expected)
                    await h.finish()
                    await expect(sending).resolves.toBe(true)
                    expect(await storedData(h)).toEqual([...expected, 'Synthetic native reply'])
                    expect(await shownData(h)).toEqual([...expected, 'Synthetic native reply'])
                    expect(h.cancelReasons).toEqual([])
                } finally {
                    if (h.status().phase === 'running') await h.finish(true, false)
                    await sending.catch(() => {})
                    lease?.release()
                    access.closeReadBaselines()
                }
            })

        it.each([
            ...(['Send', 'Continue', 'reroll'] as const).flatMap(route => [false, true].map(complete => ({ route, complete, writer: 'chat', called: 'beside' }))),
            ...(['character', 'database'] as const).map(writer => ({ route: 'Send', complete: false, writer, called: 'beside' })),
            ...[false, true].map(complete => ({ route: 'Send', complete, writer: 'chat', called: 'before' })),
        ] as const)('stores a $writer that a plugin sets $called a $route which ends before it is stored (complete=$complete)', async ({ route, complete, writer, called }) => {
            const h = await fixture({ messageCount: 2, realChat: route === 'reroll' })
            const { doingChat } = await import('./generationState')
            const target = route === 'reroll' ? await showChat(h) : null
            const held = deferred<void>()
            const stopped = deferred<void>()
            const access = await pluginAccess(h, 'synthetic-writer', async () => {
                stopped.resolve()
                await held.promise
            })
            const call = { pluginName: 'synthetic-writer', signal: new AbortController().signal }
            const index = get(h.current.stores.selectedCharID)
            const page = h.current.selected().chatPage
            const [, last] = await storedData(h)
            const reroll = target && await whenRendered(target, () => {
                const button = target.querySelector<HTMLButtonElement>('.risu-chat[data-chat-id="interaction-1"] .button-icon-reroll')
                return button && !button.disabled ? button : undefined
            })
            const lease = complete ? await h.runtime.acquireCompleteConversation('synthetic-view', h.runtime.captureSelectedConversationTarget()!) : null
            const send = async () => {
                const sending = reroll ? null : h.sendChat({ nativeIntent: 'ordinary', continue: route === 'Continue' })
                reroll?.click()
                await h.pending()
                return { end: async () => {
                    await h.finish()
                    if (sending) await expect(sending).resolves.toBe(true)
                    else await whenStore(doingChat, value => !value)
                } }
            }
            const write = async () => {
                const edit = (chat: Chat) => { chat.message[0].data = 'Edited by the plugin' }
                let set: () => Promise<void>
                if (writer === 'chat') {
                    const chat = (await access.getChatFromIndex(index, page, call))!
                    edit(chat)
                    set = () => access.setChatToIndex(index, page, chat, call)
                } else if (writer === 'character') {
                    const character = (await access.getCharacterFromIndex(index, call))!
                    edit(character.chats[page])
                    set = () => access.setCharacterToIndex(index, character, call)
                } else {
                    const database = await access.getDatabaseSnapshot(['characters'], ['characters'])
                    edit((database.characters as Database['characters'])[index].chats[page])
                    set = () => access.setDatabase(database, ['characters'])
                }
                const setting = set()
                await stopped.promise
                return { setting }
            }
            try {
                const before = called === 'before' ? await write() : null
                const sent = await send()
                const { setting } = before ?? await write()
                await sent.end()
                expect((await storedData(h)).at(-1)).toBe('Synthetic native reply')
                held.resolve()
                await setting
                const rows = ['Edited by the plugin', ...route === 'Send' ? [last] : [], 'Synthetic native reply']
                expect(await storedData(h)).toEqual(rows)
                expect(await shownData(h)).toEqual(rows)
                if (route === 'reroll') expect((await stored(h)).message[1].responseVariants!.candidates.map(candidate => candidate.messages.map(row => row.data)))
                    .toEqual([[last], ['Synthetic native reply']])
                expect(h.cancelReasons).toEqual([])
            } finally {
                held.resolve()
                if (h.status().phase === 'running') await h.finish(true, false)
                lease?.release()
                access.closeReadBaselines()
            }
        })

        it('keeps an added message and the reply when the person leaves the chat and comes back', async () => {
            const h = await fixture({ messageCount: 2 })
            const { changeChatTo } = await import('../globalApi.svelte')
            await expect(h.current.characters.addNewChat(h.current.selected())).resolves.toBe(true)
            const other = h.runtime.captureSelectedConversationTarget()!.conversationId
            await expect(changeChatTo(conversationId)).resolves.toBe(true)
            const before = await storedData(h)
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            try {
                await h.pending()
                await pressButton(h, append)
                await expect(changeChatTo(other)).resolves.toBe(true)
                await h.finish()
                await sending
                await expect(changeChatTo(conversationId)).resolves.toBe(true)
                expect(await storedData(h)).toEqual([...before, added, 'Synthetic native reply'])
                expect(await shownData(h)).toEqual([...before, added, 'Synthetic native reply'])
                expect(h.cancelReasons).toEqual([])
            } finally {
                if (h.status().phase === 'running') await h.finish(true, false)
                await sending.catch(() => {})
            }
        })
    })
})

describe('failures that a send reports as an error response', () => {
    interface Send { inlay: boolean; messageCount?: number; continued?: boolean; complete?: boolean; handlerFailure?: boolean }

    /** Sends once and returns what the user sees: the result, the alert and the stored rows. */
    async function sendOnce(reply: (typeof reportedReplies)[number], send: Send) {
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
            if (send.handlerFailure) {
                h.options.onHostExchange = ({ serve }) => serve ? { state: 'closed' } : new Promise(() => {})
                h.options.failure = { category: 'plugin', field: 'thrown', stage: 'output', httpStatus: null, sdkMessage: 'Synthetic handler failure.' }
            } else h.options.failure = reply.failure
            const sending = h.sendChat({ nativeIntent: 'ordinary', continue: send.continued })
                .then(sent => ({ sent }), (error: Error) => ({ thrown: error.message }))
            await h.pending()
            await h.finish(true, !!send.handlerFailure)
            // The failed attempt is settled before anything writes the error row.
            await expectGenerationReleased(h)
            const result = await sending
            await h.runtime.flushPendingDataLocally('error-response-rows')
            const total = (await h.current.raw.readConversationMetadata(characterId, conversationId))!.value.totalMessages
            const rows = (await h.current.raw.readConversationWindow({ characterId, conversationId, startIndex: 0, limit: total }))!.value.messages
            const { type, msg } = get(alerts)
            // The committed effects of the failed attempt stay, and the error row follows them.
            expect(h.runtime.getNativeGenerationGuards()).toEqual([])
            expect(h.current.database.getDatabase().statics.messages).toBe(73)
            return { result, alert: { type, msg }, rows: rows.map(({ role, data, saying }) => ({ role, data, saying })) }
        } finally {
            completeLease?.release()
            api.removeRisuScriptHandler('editoutput', handler)
        }
    }

    const fence = (message: string) => `\`\`\`risuerror\n${message}\n\`\`\``

    it.each(reportedReplies.flatMap(reply => [false, true].map(inlay => ({ ...reply, inlay }))))(
        'shows $name (error response=$inlay)', async ({ inlay, ...reply }) => {
            const { language } = await import('../../lang')
            const native = await sendOnce(reply, { inlay })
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
    ])('$name', async ({ send }) => {
        const { language } = await import('../../lang')
        const native = await sendOnce(reportedReplies[0], { inlay: true, ...send })
        const error = fence(`${language.errors.httpError}Synthetic bad request.`)
        expect(native.result).toEqual({ sent: false })
        expect(native.rows.at(-1)).toEqual(send.messageCount === 1
            ? { role: 'char', data: error, saying: characterId }
            : { role: 'char', data: `Synthetic interaction row 1\n${error}` })
    }, 60_000)

    it.each([
        { name: 'a buffered fallback fails', streaming: false },
        { name: 'a streamed Continue is rejected', streaming: true },
    ])('stores the base model and counts on an error row after $name', async ({ streaming }) => {
        const h = await fixture({ messageCount: 1 })
        Object.assign(h.database, reverseProxy, { inlayErrorResponse: true, useStreaming: streaming })
        if (streaming) {
            h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
            h.options.failure = { category: 'http', stage: 'headers', field: 'stream-rejected', httpStatus: 400, sdkMessage: reportedReplies[0].body }
        } else {
            h.database.fallbackWhenBlankResponse = true
            h.database.fallbackModels = { ...h.database.fallbackModels, model: ['ollama-hosted', 'gpt4o'] }
            h.options.failure = reportedReplies[0].failure
        }
        const counts = { model: 'custom-synthetic-model', inputTokens: 45, outputTokens: 64, maxContext: 4096,
            ...(streaming ? { tokenBreakdown: { prompt: 15, chat: 30 } }
                : { pluginProvider: { name: 'Shown model', plugin: 'Synthetic plugin', reportsRequests: false } }) }
        h.options.errorInfo = { ...counts, generationId: h.status().messageId, stage1: 12, stage2: 34, returnedFailure: true }
        const sending = h.sendChat({ nativeIntent: 'ordinary', continue: streaming })
        await h.pending()
        await h.finish(true, false)
        await expect(sending).resolves.toBe(false)
        if (streaming) expect(h.status()).toMatchObject({ dispatch: 'issued', messageId: 'interaction-0' })
        const row = await h.lastStoredMessage()
        const { language } = await import('../../lang')
        expect(row.data).toBe(fence(streaming ? reportedReplies[0].body : `${language.errors.httpError}Synthetic bad request.`))
        expect(row.generationInfo).toEqual({ ...counts, generationId: 'native-answer',
            stageTiming: { stage1: 12, stage2: 34, stage3: 0, stage4: 0 } })
        expect(row.chatId).toBeTruthy()
        expect(row.chatId).not.toBe(row.generationInfo?.generationId)
        expect(row).not.toHaveProperty('promptInfo')
    })

    it('alerts a failure after a script error stored the fallback row, without an error row', async () => {
        const native = await sendOnce(reportedReplies[0], { inlay: true, handlerFailure: true })
        expect(native.result).toEqual({ thrown: 'Synthetic handler failure.' })
        expect(native.rows.map(row => row.data)).toEqual(['Synthetic interaction row 0', 'Synthetic interaction row 1', 'Synthetic native reply'])
    }, 60_000)
})
