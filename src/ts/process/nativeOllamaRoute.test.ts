// @vitest-environment happy-dom
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import { fetch as tauriFetch } from '@tauri-apps/plugin-http'
import { bootChatInteractionApp, interactionCharacterId as characterId, interactionConversationId as conversationId } from '../../lib/ChatScreens/chatInteractionApp.testSupport'
import type { Message } from '../storage/database.svelte'
import type { NativeGenerationFailure, NativeGenerationStatus, NativeGenerationStreamUpdate, NativeGenerationTicket, NativeHostAnswerPart, NativeHostExchange } from '../storage/nativeGeneration'
import type { PersistentRevisionLease } from '../storage/persistentDataStore'
import { deferred } from '../storage/saveCoordinator.testSupport'
import type { ConversationHistoryMapping } from '../storage/conversationJournalRebase'
import type { GenerationEndRecord } from './generationEnd'
import type { OpenAIChat } from './index.svelte'
import type { ChatOutputListenerArg } from '../plugins/pluginChatOutputListeners'
import { nativeTokenizeAnswer } from '../tokenizer.testSupport'
import { LLMFormat } from '../model/types'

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

async function observeChatOutput(history?: 'current') {
    const { pluginV2 } = await import('../plugins/plugins.svelte')
    const { registerChatOutputListener, removeChatOutputListener } = await import('../plugins/pluginChatOutputListeners')
    const events: ChatOutputListenerArg[] = []
    const listener = (event: ChatOutputListenerArg) => { events.push(event) }
    registerChatOutputListener(pluginV2.chatOutput, listener, { history })
    removeOutputListeners.push(() => removeChatOutputListener(pluginV2.chatOutput, listener))
    return events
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
    const ticket: NativeGenerationTicket = { epoch: '1', sequence: '1' }
    let status: NativeGenerationStatus = {
        ...{ characterId, conversationId }, ticket, phase: 'reserved', messageId: 'native-answer',
        checkpoint: '0', committedRevision: null, pendingCommit: false, streaming: false, preparationReady: false,
        preparationError: null, stopped: false, dispatch: 'none', output: 'none', cancelDecision: null,
        failure: null, diagnosticsAvailable: false,
    }
    let effectsCommitted = false
    let outputCommitted = false
    const commands: string[] = []
    const cancelReasons: string[] = []
    const reserveRequests: Record<string, any>[] = []
    const wake: (() => void)[] = []
    const cancellationWaiters: (() => void)[] = []
    let executionFinished = false
    const options = { holdCancellation: false, unsupported: '', lostExecuteReply: false, proofFailure: false, rejectExecute: false, preparationFailure: false,
        triggerStop: false, cancelBeforeExecution: false, failure: undefined as NativeGenerationFailure | undefined,
        onReserve: undefined as undefined | (() => void | Promise<void>), onExecute: undefined as undefined | (() => void),
        onEmbeddingPreparation: undefined as undefined | (() => Promise<void>),
        onIssued: undefined as undefined | (() => Promise<void>),
        luaRequestNotice: undefined as NativeGenerationStatus['luaRequestNotice'],
        onProof: undefined as undefined | (() => Promise<void>),
        onStream: undefined as undefined | ((have: string | undefined) => Promise<NativeGenerationStreamUpdate>),
        onHostExchange: undefined as undefined | ((request: { serve: boolean; preparation: boolean; releasePreparation: boolean;
            answer: NativeHostAnswerPart | null }) => NativeHostExchange | Promise<NativeHostExchange>),
    }
    let reportActive = false
    const publish = () => { for (const resolve of wake.splice(0)) resolve() }
    boundary.invoke.mockImplementation(async (command: string, args: Record<string, any> = {}) => {
        // The tokenizer's own command, answered as the device answers it and kept out of the route's log.
        if (command === 'tokenize_batch') return nativeTokenizeAnswer(args.request)
        commands.push(command)
        switch (command) {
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
            case 'native_generation_host_init': return
            case 'native_generation_active': return reportActive ? [status] : []
            case 'native_generation_host_exchange':
                if (!options.onHostExchange) throw new Error('Unexpected host exchange with no sampled hook')
                return options.onHostExchange({ serve: args.serve, preparation: args.preparation === true,
                    releasePreparation: args.releasePreparation === true, answer: args.answer })
            case 'native_generation_reserve_ollama':
                reserveRequests.push(args.request)
                await options.onReserve?.()
                return options.unsupported ? { unsupported: options.unsupported }
                    : { ticket, ...(options.onEmbeddingPreparation && { localEmbedding: true }) }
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
                    if (options.onEmbeddingPreparation) {
                        status = { ...status, phase: 'running' }
                        await options.onEmbeddingPreparation()
                    }
                    const { revision } = await current.raw.commit({ expectedRevision: (await current.raw.readRoot()).revision,
                        unitMutations: [{ type: 'set', key: '["root","statics"]', value: { ...database.statics, messages: 73 } }] })
                    effectsCommitted = true
                    status = { ...status, committedRevision: revision }
                    // Preparation finishing cannot reopen a cancellation accepted while storage was pending.
                    if ((status.phase !== 'reserved' && status.phase !== 'running') || status.cancelDecision !== null) return status
                    // A start trigger's stop keeps its writes and ends the send before dispatch, with no cancel reason.
                    if (options.triggerStop) return status = { ...status, phase: 'cancelled', stopped: true }
                    status = { ...status, phase: 'running', dispatch: 'issued', preparationReady: true,
                        streaming: !!options.onStream, deferStreamingDisplay: !!options.onStream && database.streamingDeferDisplayProcessing,
                        luaRequestNotice: options.luaRequestNotice }
                    if (options.preparationFailure) status = { ...status, phase: 'failed', dispatch: 'none',
                        failure: { category: 'sdk', stage: 'prepare', field: null, httpStatus: null, sdkMessage: 'Synthetic preparation failure' } }
                    if (status.phase === 'running' && options.onIssued) await options.onIssued()
                    if (options.lostExecuteReply) throw new Error('Synthetic lost execute response')
                    return status
                } finally {
                    executionFinished = true
                }
            }
            case 'native_generation_status':
                if (args.after && status.phase === 'running') await new Promise<void>(resolve => wake.push(resolve))
                return status
            case 'native_generation_stream':
                if (!options.onStream) throw new Error('Unexpected native streaming read')
                return options.onStream(args.have)
            case 'native_generation_cancel':
                cancelReasons.push(args.reason)
                if (options.holdCancellation) await new Promise<void>(resolve => { cancellationWaiters.push(resolve) })
                // Before execution the record holds no cancel reason, as a start trigger's stop holds none; only `stopped` differs.
                status = { ...status, phase: 'cancelled', cancelDecision: options.cancelBeforeExecution ? null : args.reason }
                publish()
                return status
            case 'native_generation_proof':
                await options.onProof?.()
                if (options.proofFailure) throw new Error('Synthetic unreadable proof')
                return { ticket, revision: (await current.raw.readRoot()).revision,
                    at: status.phase === 'running' ? 'issued' : status.phase,
                    affectedUnitKeys: [...(effectsCommitted ? ['["root","statics"]'] : []),
                        ...(outputCommitted ? [JSON.stringify(['messages', characterId, conversationId])] : [])],
                    outputMessageId: outputCommitted ? status.messageId : null,
                    receipts: { normalization: null, effects: [], output: null },
                    idDeltas: [], mappingUnavailable: false, failedWithOutput: status.phase === 'failed' && outputCommitted }
            default: throw new Error(`Unexpected boundary command: ${command}`)
        }
    })
    boundary.native = true
    const { sendChat } = await import('./index.svelte')
    return {
        current, runtime, database, sendChat, commands, cancelReasons, reserveRequests, options, ticket,
        executionFinished: () => executionFinished,
        status: () => status,
        publishLuaNotice(phase: 'request' | 'output', kind: 'error' | 'timeout') {
            status = { ...status, ...(phase === 'request' ? { luaRequestNotice: { kind } } : { luaOutputNotice: { kind } }) }
            publish()
        },
        async restoreRunningTicketWithLuaNotices() {
            status = { ...status, phase: 'running', dispatch: 'issued', preparationReady: true,
                luaRequestNotice: { kind: 'error' }, luaOutputNotice: { kind: 'error' } }
            current.stores.selectedCharID.set(-1)
            reportActive = true
            try { await runtime.initializeActiveWorkingSet(database) }
            finally { reportActive = false }
        },
        releaseCancellation: () => { for (const release of cancellationWaiters.splice(0)) release() },
        pending: () => vi.waitFor(() => expect(wake.length).toBeGreaterThan(0)),
        async finish(failed = false, withOutput = true, content = 'Synthetic native reply') {
            if (withOutput) {
                const metadata = await current.raw.readConversationMetadata(characterId, conversationId)
                const { revision } = await current.raw.commit({ expectedRevision: (await current.raw.readRoot()).revision,
                    conversations: [{ type: 'replace-range', characterId, conversationId,
                        start: metadata!.value.totalMessages, deleteCount: 0,
                        messages: [{ role: 'char', data: content, chatId: status.messageId }] }] })
                outputCommitted = true
                status = { ...status, output: 'committed', committedRevision: revision }
            }
            status = { ...status, phase: failed ? 'failed' : 'completed',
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

async function openMessageEditor(h: Awaited<ReturnType<typeof fixture>>, popup = false, beforeOpen?: () => void) {
    const { current, runtime } = h
    current.database.getDatabase().risunestChatEditPopup = popup
    const { createSelectedConversationOperations } = await import('../selectedConversationOperations')
    const { default: Chat } = await import('../../lib/ChatScreens/Chat.svelte')
    const source = runtime.getActiveConversationViewportSource()!
    await source.ensureRange({ startIndex: 4999, limit: 1, reason: 'viewport' })
    const snapshot = source.snapshot()
    const row = snapshot.rowAt(4999)!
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

describe('ordinary native Send', () => {
    it('serves negotiated Wasm MiniLM before Issued and sends the tensor width and ordered values', async () => {
        const h = await fixture({ messageCount: 2 })
        const prepared = deferred<void>()
        const watcher = deferred<NativeHostExchange>()
        const documentTexts = ['first synthetic memory', 'middle synthetic memory', 'last synthetic memory']
        const queryTexts = ['synthetic query']
        const requests = [documentTexts, queryTexts].map((texts, index) => ({
            state: 'call', id: String(index + 1), call: { kind: 'embed', model: 'MiniLM', texts },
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
            expect(transformer.pipeline).toHaveBeenCalledExactlyOnceWith('feature-extraction', 'Xenova/all-MiniLM-L6-v2',
                expect.objectContaining({ dtype: 'q8', device: 'wasm' }))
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
        h.options.onHostExchange = ({ preparation, releasePreparation, serve, answer }) => {
            expect(preparation).toBe(true)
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
        const unsubscribe = alerts.subscribe(alert => { if (alert.msg === expected.msg) seen.push(alert) })
        const rapid = delivery === 'terminal execute response'
        if (delivery !== 'status poll') h.options.luaRequestNotice = { kind }
        if (rapid) h.options.onIssued = () => h.finish()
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
                await h.finish()
            }
            await expect(sending).resolves.toBe(true)
            expect(seen).toEqual([expected])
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

    it('adopts a restored native ticket without replaying its Lua request or output notice', async () => {
        const h = await fixture({ messageCount: 2 })
        const alerts = h.current.stores.alertStore
        alerts.set({ type: 'none', msg: '' })
        const seen: unknown[] = []
        const unsubscribe = alerts.subscribe(alert => { if (alert.type !== 'none') seen.push(alert) })
        try {
            await h.restoreRunningTicketWithLuaNotices()
            await h.pending()
            const polls = boundary.invoke.mock.calls.filter(([command]) => command === 'native_generation_status')
            expect(polls.at(-1)?.[1]?.after).toMatchObject({ luaRequestNotice: { kind: 'error' }, luaOutputNotice: { kind: 'error' } })
            await h.finish()
            await vi.waitFor(() => expect(h.runtime.getNativeGenerationGuards()).toEqual([]))
            expect(await h.storedReply()).toBe('Synthetic native reply')
            expect(seen).toEqual([])
        } finally {
            if (h.status().phase === 'running') await h.finish(true, false)
            unsubscribe()
        }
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
            const delta = await read(4, '3')
            delta.resolve({ sequence: '4', keep: 0, append: 'A😀', closed: false })
            await display('4', 'A😀')
            const suffix = await read(5, '4')
            suffix.resolve({ sequence: '5', keep: 3, append: ' final', closed: false })
            await display('5', 'A😀 final')
            const closing = await read(6, '5')
            closing.resolve({ sequence: '0', keep: 0, append: '', closed: true })

            h.options.onProof = async () => {
                terminalProof = true
                await heldProof
            }
            await h.finish(false, true, 'A😀 final')
            await vi.waitFor(() => expect(terminalProof).toBe(true))
            expect(await h.visibleReply()).toBeUndefined()
            expect(preview()).toMatchObject({ sequence: '5', text: 'A😀 final', deferDisplay: true })
            expect(reads).toHaveLength(7)
            releaseProof()
            await expect(sending).resolves.toBe(true)
            expect(await h.visibleReply()).toBe('A😀 final')
            expect(preview()).toBeUndefined()
            expect(isConversationStreaming(conversationId)).toBe(false)
            expect(h.cancelReasons).toEqual([])
        } finally {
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
        { name: 'TypeScript, unsupported binding with supported root mirrors', complete: false, historyLimit: false, nativeReply: false, triesNative: false, cbs: false, boundFormat: 'mistral' },
    ])('stores the user row and reply from the screen Send button ($name)', async ({ complete, historyLimit, nativeReply, triesNative, cbs, openAi, claude, boundFormat }) => {
        const messageCount = 96
        const h = await fixture({ messageCount, hypaV3: cbs })
        let bound: string | undefined
        if (claude) h.database.aiModel = 'claude-sonnet-4-6'
        if (openAi || boundFormat === 'mistral') {
            h.database.aiModel = 'reverse_proxy'
            h.database.customAPIFormat = LLMFormat.OpenAICompatible
        }
        if (boundFormat) {
            const selected = h.database.botPresets[h.database.botPresetsId]
            bound = await h.current.database.addPresetFrom(selected.id, preset => {
                preset.aiModel = 'reverse_proxy'
                preset.customAPIFormat = boundFormat === 'anthropic' ? LLMFormat.Anthropic
                    : boundFormat === 'openai' ? LLMFormat.OpenAICompatible : LLMFormat.Mistral
                preset.forceReplaceUrl = 'https://synthetic-openai.invalid/v1/chat/completions'
                preset.customProxyRequestModel = 'synthetic-model'
            })
            if (boundFormat !== 'mistral') h.database.aiModel = 'gpt4o'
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
        h.options.unsupported = nativeReply ? '' : historyLimit ? 'memory' : 'syncBinding'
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
            if (boundFormat === 'mistral') expect(h.current.fullReads.length).toBeGreaterThan(0)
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
    it.each([
        { model: 'claude-2.1', format: LLMFormat.Anthropic },
        { model: 'anthropic.claude-opus-4-6-v1', format: LLMFormat.Anthropic },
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
        { kind: 'beforeRequest', streaming: true },
    ] as const)('serves a sampled $kind hook after the write pause (streaming=$streaming)', async ({ kind, streaming }) => {
        const h = await fixture({ messageCount: 2 })
        h.database.useStreaming = streaming
        if (streaming) h.options.onStream = async () => ({ sequence: '0', keep: 0, append: '', closed: true })
        const events = await observeChatOutput('current')
        const api = (await import('../plugins/plugins.svelte')).getV2PluginAPIs()
        const replacer = ((messages: OpenAIChat[] | string) =>
            h.runtime.withPausedPersistentWrites('synthetic-plugin-write', async () => typeof messages === 'string'
                ? `${messages} [replacement]` : [
                { ...messages[0], content: 'synthetic replacement' },
            ])) as Parameters<typeof api.addRisuReplacer>[1]
        api.addRisuReplacer(kind, replacer)
        const answers: NativeHostAnswerPart[] = []
        h.options.onHostExchange = ({ serve, answer }) => {
            if (!serve) return new Promise(() => {})
            if (!answer) return {
                state: 'call', id: '1',
                call: kind === 'beforeRequest'
                    ? { kind: 'replacerBeforeRequest', mode: 'model', messages: [{ role: 'user', content: 'synthetic input' }] }
                    : { kind: 'replacerAfterRequest', mode: 'model', text: 'synthetic reply' },
            }
            answers.push(answer)
            return { state: 'closed' }
        }
        try {
            const sending = h.sendChat({ nativeIntent: 'ordinary' })
            await h.pending()
            await vi.waitFor(() => expect(answers).toHaveLength(1))
            const sampled = kind === 'beforeRequest' ? 'replacerBeforeRequest' : 'replacerAfterRequest'
            expect(h.reserveRequests[0].host.plugins[sampled]).toBe(1)
            const value = kind === 'beforeRequest' ? [{ role: 'user', content: 'synthetic replacement' }] : 'synthetic reply [replacement]'
            expect(JSON.parse(answers[0].text)).toEqual({ ok: true, value })
            await h.finish()
            await expect(sending).resolves.toBe(true)
            expect(events).toHaveLength(1)
            expect(events[0].chat.message[events[0].messageIndex]).toMatchObject({ chatId: 'native-answer', data: await h.storedReply() })
        } finally {
            api.removeRisuReplacer(kind, replacer)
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

    it.each([false, true])('adopts effects before waiting and the committed reply without JS history loading (lost execute reply=%s)', async lost => {
        const h = await fixture()
        h.options.lostExecuteReply = lost
        const end = await import('./generationEnd')
        const run = end.beginGenerationEndRun({ characterId, conversationId })
        const locale = await import('src/lang')
        if (lost) locale.changeLanguage('ko')
        const hanuraiContextLimitError = locale.language.errors.toomuchtoken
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
            timeZone: localTimeZone(host.timeZone.end - 30 * 86_400_000),
            regexExcluded: false,
            hanuraiContextLimitError,
            localMiniLM: true,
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
        h.options.unsupported = 'syncBinding'
        const provider = h.stubProvider()
        const before = h.commands.length
        await expect(h.sendChat({ nativeIntent: 'ordinary' })).resolves.toBe(true)
        expect(h.commands.slice(before)).toEqual(['native_generation_reserve_ollama'])
        expect(provider).toHaveBeenCalledTimes(1)
        expect((await h.lastStoredMessage()).data).toBe('Synthetic TS reply')
        expect(h.runtime.getNativeGenerationGuards()).toEqual([])
    }, 30_000)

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
        { name: 'Mistral on the bound preset', selectedModel: 'reverse_proxy', selectedFormat: LLMFormat.OpenAICompatible, boundFormat: LLMFormat.Mistral, native: false },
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

    it.each([
        { name: 'OpenAI-compatible Custom API', model: 'reverse_proxy', prefix: 'httpError' as const },
        { name: 'direct Claude', model: 'claude-sonnet-4-6', prefix: null },
    ])('presents the native HTTP failure for $name without sending again', async ({ model, prefix }) => {
        const h = await fixture({ messageCount: 2 })
        const { language } = await import('../../lang')
        h.database.aiModel = model
        const claude = model === 'claude-sonnet-4-6'
        if (!claude) h.database.customAPIFormat = LLMFormat.OpenAICompatible
        h.options.failure = { category: 'http', stage: 'status', field: null, httpStatus: 503,
            prefix, sdkMessage: ' Synthetic provider unavailable.\n' }
        const provider = claude ? stubClaudeProvider() : h.stubProvider()

        const sending = h.sendChat({ nativeIntent: 'ordinary' })
        const message = prefix ? `${language.errors[prefix]} Synthetic provider unavailable.` : 'Synthetic provider unavailable.'
        const failed = expect(sending).rejects.toMatchObject({ message })
        await h.pending()
        await h.finish(true, false)
        await failed
        expect(h.commands.filter(command => command === 'native_generation_execute')).toHaveLength(1)
        expect(provider).not.toHaveBeenCalled()
        expect(await h.storedReply()).toBeUndefined()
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

    it('reports an empty Continue before issuing any provider request', async () => {
        const h = await fixture({ messageCount: 0 })
        h.options.onReserve = () => { throw { code: 'validation', message: 'native-generation:invalid:continue-empty-conversation' } }
        const provider = h.stubProvider()

        await expect(h.sendChat({ nativeIntent: 'ordinary', continue: true })).rejects.toThrow('Cannot continue an empty conversation')
        expect(h.commands).toEqual(['native_generation_host_init', 'native_generation_reserve_ollama'])
        expect(provider).not.toHaveBeenCalled()
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))?.value.totalMessages).toBe(0)
    })

    it.each(['continue', 'reroll'] as const)('falls back once after a refused %s from the chat screen', async mode => {
        const h = await fixture({ messageCount: 2 })
        h.database.useSayNothing = false
        h.options.unsupported = 'sendMode.' + mode
        let rerollPhaseAtReservation: string | undefined
        h.options.onReserve = async () => {
            const stored = await h.current.raw.readConversationMetadata(characterId, conversationId)
            rerollPhaseAtReservation = stored?.value.conversation.rerollRecovery?.phase
        }
        const provider = h.stubProvider()
        const { default: DefaultChatScreen } = await import('../../lib/ChatScreens/DefaultChatScreen.svelte')
        const { language } = await import('../../lang')
        const { doingChat } = await import('./generationState')
        const target = document.createElement('div')
        document.body.append(target)
        mounted = h.current.svelte.mount(DefaultChatScreen, { target })
        const input = target.querySelector<HTMLTextAreaElement>('textarea.input-text')!
        if (mode === 'continue') {
            const menu = target.querySelector('.button-icon-send')!.nextElementSibling as HTMLButtonElement
            menu.click()
            const action = await vi.waitFor(() => {
                const label = [...target.querySelectorAll('span')].find(span => span.textContent === language.continueResponse)
                expect(label?.parentElement).toBeDefined()
                expect(label!.parentElement!.classList.contains('text-textcolor2')).toBe(false)
                return label!.parentElement!
            })
            action.click()
        } else {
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
            expect(output).toMatchObject({ data: 'Synthetic interaction row 1Synthetic TS reply', role: 'char' })
        } else {
            expect(output).toMatchObject({ data: 'Synthetic TS reply', responseVariants: {
                candidates: [expect.objectContaining({ messages: [expect.objectContaining({ data: 'Synthetic interaction row 1' })] }),
                    expect.objectContaining({ messages: [expect.objectContaining({ data: 'Synthetic TS reply' })] })],
            } })
        }
        expect((await h.current.raw.readConversationMetadata(characterId, conversationId))?.value.totalMessages).toBe(2)
    })

    it.each([
        { name: 'formatted prompt', args: { nativeIntent: 'ordinary' as const, continue: true, preview: true } },
        { name: 'Ollama request', args: { nativeIntent: 'ordinary' as const, continue: true, previewPrompt: true } },
    ])('previews the $name through TypeScript without generating a reply', async ({ args }) => {
        const h = await fixture({ messageCount: 2 })
        const provider = h.stubProvider()
        const send = await import('./index.svelte')
        const previous = await h.lastStoredMessage()
        await expect(h.sendChat(args)).resolves.toBe(true)
        const messages = 'preview' in args ? send.previewFormated : JSON.parse(send.previewBody).body.messages
        expect(messages).toContainEqual(expect.objectContaining({ role: 'assistant', content: 'Synthetic interaction row 1' }))
        expect(await h.lastStoredMessage()).toEqual(previous)
        expect(provider).not.toHaveBeenCalled()
        expect(h.commands).toEqual([])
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

    it('stores the auxiliary IGP reply after native refusal', async () => {
        const h = await fixture({ messageCount: 2 })
        h.options.unsupported = 'igpPrompt'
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
        const h = await fixture()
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
    })
})
