import { afterAll, afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})

vi.mock('../../src/ts/process/luaRuntime', async (original) => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { getDatabase } from '../../src/ts/storage/database.svelte'
import { getModelInfo, LLMFormat, LLMProvider, LLMTokenizer } from '../../src/ts/model/modellist'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { sendChat } from '../../src/ts/process/index.svelte'
import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, expectEffective, installCase, observeAlerts, observeFetch, outputObservation, readBase,
    secretPaths, startFixture, storedConversation, storedRecords, tsSources, wireRequest, withOrigins, withoutOrigins,
    writeFreshCapture, type Overrides, type RecordValue, type Reply,
} from './openaiOracleSupport'
import { recordBodyIntercepters } from './bodyIntercepterOracleSupport'
import { installEditOutputReader } from '../../tests/support/editOutputPlugin'

type SendCase = Overrides & { id: string; note?: string; replies?: Reply[]; differs?: ('url' | 'path' | 'body' | 'headers' | 'generationModel')[]; expectPath?: string }
const set = readOracleCases<SendCase>('native-generation/openai-compatible', 'send')
const base = readBase(set)
const proxyKey = String(base.preset.proxyKey)

const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
})

afterEach(() => {
    vi.restoreAllMocks()
})

it('captures the reverse_proxy request that real sendChat sends to a loopback OpenAI-compatible server', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    expect(proxyKey.length, 'The synthetic key is long enough that a native scrub covers it').toBeGreaterThanOrEqual(8)
    const results: RecordValue[] = []
    const { fixture, dispose } = await startFixture()
    try {
        for (const entry of set.cases) {
            fixture.reset()
            fixture.script(entry.replies ?? [{ kind: 'completion', content: 'Synthetic reply.' }])
            const runtime = await installCase(databaseFor(withOrigins(base, fixture), withOrigins(entry, fixture)), `openai-send-${entry.id}`, activateRoots)
            expect(pluginV2.replacerbeforeRequest.size).toBe(0)
            expect(pluginV2.replacerafterRequest.size).toBe(0)
            expect(getDatabase().aiModel, entry.id).toBe('reverse_proxy')
            expect(getDatabase().useStreaming, entry.id).toBeFalsy()
            expectEffective(entry.id, entry, fixture)
            const database = await storedRecords()
            const before = (await storedConversation()).message
            const { calls, restore } = observeFetch()
            const alerts = observeAlerts()
            resetScriptCache()
            const sendStarted = Date.now()
            let sendEnded: number
            let returned: boolean
            try {
                returned = await sendChat({ historyLimit: false })
                await runtime.flushPendingDataLocally(`openai-send-${entry.id}-result`)
                sendEnded = Date.now()
                await alerts.drain()
            } finally {
                restore()
                alerts.unsubscribe()
            }
            expect(alerts.shown, entry.id).toEqual([])
            expect(returned, entry.id).toBe(true)
            expect(fixture.requestCount, entry.id).toBe(1)
            expect(calls, entry.id).toHaveLength(1)
            const [call] = calls
            const [received] = fixture.requests
            // The bytes TS hands its fetch are the bytes the server receives.
            expect(received.text, entry.id).toBe(call.body)
            expect(Buffer.from(call.body ?? '', 'utf8').equals(received.body), entry.id).toBe(true)
            if (entry.expectPath) expect(received.path, entry.id).toBe(entry.expectPath)
            const saved = await storedConversation()
            expect(saved.message, entry.id).toHaveLength(before.length + 1)
            expect(saved.message.slice(0, before.length), entry.id).toEqual(before)
            const output = outputObservation(saved.message.at(-1), sendStarted, sendEnded)
            expect(output.text, entry.id).toBe('Synthetic reply.')
            const result = withoutOrigins({
                database,
                request: { url: call.url, method: call.method, headers: call.headers, body: call.body },
                wire: wireRequest(received, call.headers),
                preflights: fixture.preflights.map(({ origin, path, requestedMethod, requestedHeaders }) => ({ origin, path, requestedMethod, requestedHeaders })),
                output,
            }, fixture)
            results.push(result)
        }
        const baseline = results[0] as { request: { url: string; headers: unknown; body: string }; wire: { path: string }; output: { generationInfo: { model: string } } }
        set.cases.forEach((entry, index) => {
            const result = results[index] as typeof baseline
            const part = { url: (value: typeof baseline) => value.request.url, path: (value: typeof baseline) => value.wire.path,
                body: (value: typeof baseline) => value.request.body, headers: (value: typeof baseline) => value.request.headers,
                generationModel: (value: typeof baseline) => value.output.generationInfo.model }
            for (const name of entry.differs ?? []) expect(part[name](result), `${entry.id} changes ${name}`).not.toEqual(part[name](baseline))
        })
    } finally {
        await dispose()
    }
    // The synthetic key appears only in the stored root and preset, the Authorization header TS sets and what the server received.
    for (const [index, result] of results.entries()) {
        const id = set.cases[index].id
        const removed = id === 'additional-params-header-removal'
        expect(secretPaths(result, proxyKey), id).toEqual(['$.database.root.proxyKey', '$.database.preset.proxyKey',
            ...(removed ? [] : ['$.request.headers[1][1]', '$.wire.headers[1][1]'])])
    }
    const compact = compactRoots(results as { database: { root?: RecordValue } }[])
    writeFreshCapture('RISUNEST_OPENAI_SEND_ORACLE', { schema: set.schema, cases: set.cases.map((entry, index) => ({ id: entry.id, result: compact[index] })) })
    expect(settleOracle(set, compact, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 240000)

const directEndpoint = 'https://api.openai.com/v1/chat/completions'
const directKey = 'sk-synthetic-openai-direct-oracle-43a2'
const providerAlias = 'synthetic-upstream-returned-model'
const partialText = 'Synthetic partial 한글 🦊.'
const directReply = 'Synthetic direct reply.'
const secondChoice = 'Synthetic second choice.'
const directProfiles = [
    { id: 'gpt-5.5', model: 'gpt-5.5', wireModel: 'gpt-5.5', label: 'GPT 5.5', effort: 'xhigh' },
    { id: 'gpt-5-mini', model: 'gpt-5-mini', wireModel: 'gpt-5-mini', label: 'GPT 5 Mini', effort: 'high' },
    { id: 'gpt-4.1-mini', model: 'gpt41-mini', wireModel: 'gpt-4.1-mini', label: 'GPT 4.1 Mini', cipherChat: true },
    { id: 'gpt-5-mini-multigen', model: 'gpt-5-mini', wireModel: 'gpt-5-mini', label: 'GPT 5 Mini', effort: 'high', multigen: true },
    { id: 'gpt-5.5-stop', model: 'gpt-5.5', wireModel: 'gpt-5.5', label: 'GPT 5.5', effort: 'xhigh', stop: true },
] as const

it('captures direct stock Chat Completions from real sendChat without live network', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    const results = []
    for (const entry of directProfiles) {
        const streaming = 'stop' in entry
        const multigen = 'multigen' in entry
        const cipherChat = 'cipherChat' in entry
        const runtime = await installCase(databaseFor(base, {
            root: {
                openAIKey: directKey, usePlainFetch: true, useStreaming: streaming, cipherChat,
                genTime: multigen ? 2 : 1, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            },
            preset: {
                aiModel: entry.model, openAIKey: 'sk-synthetic-inactive-preset-key-1',
                forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions',
                mainPrompt: 'Synthetic catalog {{metadata::modelname}} / {{metadata::modelinternalid}}.',
                temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20, reasonEffort: 3, verbosity: 0,
            },
        }), `direct-openai-${entry.id}`, activateRoots)
        const effective = getDatabase()
        expect(effective.aiModel, entry.id).toBe(entry.model)
        expect(effective.openAIKey, entry.id).toBe(directKey)
        expect(effective.proxyKey, entry.id).toBe(proxyKey)
        const model = getModelInfo(effective.aiModel, effective)
        expect(model, entry.id).toMatchObject({
            id: entry.model, name: entry.label, internalID: entry.wireModel,
            provider: LLMProvider.OpenAI, format: LLMFormat.OpenAICompatible,
            tokenizer: LLMTokenizer.tiktokenO200Base,
        })
        const database = await storedRecords()
        expect(database.root.cipherChat, entry.id).toBe(cipherChat)
        const before = (await storedConversation()).message
        const calls: { url: string; method: string; authorization: string; contentType: string; body: string }[] = []
        const unexpected: string[] = []
        let requestSignal: AbortSignal | null = null
        // The fixture never forwards a request or enables a network origin. Vitest's browser and socket guards remain active.
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url).href
            if (url !== directEndpoint) {
                unexpected.push(url)
                throw new Error('Unexpected direct OpenAI fixture destination')
            }
            const headers = new Headers(init?.headers)
            const body = init?.body
            if (typeof body !== 'string' && !ArrayBuffer.isView(body)) throw new Error('Expected direct request body text or bytes')
            calls.push({
                url, method: init?.method ?? '', authorization: headers.get('authorization') ?? '',
                contentType: headers.get('content-type') ?? '', body: typeof body === 'string' ? body : new TextDecoder().decode(body),
            })
            requestSignal = init?.signal ?? null
            if (streaming) {
                const firstFrame = `data: ${JSON.stringify({ model: providerAlias, choices: [{ index: 0, delta: { content: partialText } }] })}\n\n`
                return new Response(new ReadableStream<Uint8Array>({
                    start(stream) {
                        stream.enqueue(new TextEncoder().encode(firstFrame))
                        requestSignal?.addEventListener('abort', () => stream.error(requestSignal?.reason), { once: true })
                    },
                }), { headers: { 'content-type': 'text/event-stream' } })
            }
            const texts = multigen ? [directReply, secondChoice] : [directReply]
            return Response.json({ model: providerAlias, choices: texts.map((content, index) => ({
                index, message: { role: 'assistant', content }, finish_reason: 'stop',
            })) })
        })
        const alerts = observeAlerts()
        const controller = new AbortController()
        const reservation = streaming ? reserveGeneration(() => controller.abort()) : null
        if (streaming && !reservation) throw new Error('Could not reserve the direct stream')
        resetScriptCache()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false, signal: controller.signal }, reservation ?? undefined)
        let returned: boolean
        let ended: number
        let transportAborted: boolean | undefined
        try {
            if (streaming) {
                await vi.waitFor(() => expect(runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data).toBe(partialText), { timeout: 10_000 })
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable during the direct stream')
                stop()
            }
            returned = await pending
            transportAborted = requestSignal?.aborted
            await runtime.flushPendingDataLocally(`direct-openai-${entry.id}-result`)
            ended = Date.now()
            await alerts.drain()
        } finally {
            controller.abort()
            await pending.catch(() => {})
            reservation?.release()
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        expect(unexpected, entry.id).toEqual([])
        expect(alerts.shown, entry.id).toEqual([])
        expect(returned, entry.id).toBe(!streaming)
        if (streaming) expect(transportAborted, entry.id).toBe(true)
        expect(calls, entry.id).toHaveLength(1)
        const [request] = calls
        expect(request, entry.id).toMatchObject({
            url: directEndpoint, method: 'POST', authorization: `Bearer ${directKey}`, contentType: 'application/json',
        })
        expect(request.body, entry.id).not.toContain(directKey)
        expect(request.body, entry.id).not.toContain(proxyKey)
        const body = JSON.parse(request.body)
        expect(body, entry.id).toMatchObject({
            model: entry.wireModel, stream: streaming, temperature: 0.37,
            top_p: 0.72, frequency_penalty: 0.13, presence_penalty: -0.2,
        })
        expect(body.messages, entry.id).toContainEqual(expect.objectContaining({
            role: 'effort' in entry ? 'developer' : 'system',
            content: expect.stringContaining(`Synthetic catalog ${entry.label} / ${entry.wireModel}.`),
        }))
        if ('effort' in entry) {
            expect(body, entry.id).toMatchObject({ max_completion_tokens: 64, reasoning_effort: entry.effort, verbosity: 'low' })
            expect(body, entry.id).not.toHaveProperty('max_tokens')
        } else {
            expect(body, entry.id).toMatchObject({ max_tokens: 64 })
            expect(body, entry.id).not.toHaveProperty('reasoning_effort')
            expect(body, entry.id).not.toHaveProperty('verbosity')
        }
        if (multigen) expect(body.n, entry.id).toBe(2)
        else expect(body, entry.id).not.toHaveProperty('n')
        const saved = (await storedConversation()).message
        expect(saved.slice(0, before.length), entry.id).toEqual(before)
        expect(saved, entry.id).toHaveLength(before.length + 1)
        const row = saved.at(-1)!
        const output = outputObservation(row, started, ended)
        expect(output, entry.id).toMatchObject({
            text: streaming ? partialText : directReply, role: 'char',
            generationInfo: { model: entry.model }, timeWithinSend: true, chatIdIsGenerationId: true,
        })
        const variants = row.responseVariants?.candidates.flatMap(candidate => candidate.messages.map(message => message.data)) ?? []
        expect(variants, entry.id).toEqual(multigen ? [directReply, secondChoice] : [])
        let cipherChatAfter: { working: boolean; stored: boolean } | undefined
        if (streaming || cipherChat) {
            const reopened = createPersistentDataStore()
            await reopened.open()
            if (streaming) expect((await reopened.readConversation('character', 'conversation'))?.value.message, entry.id).toEqual(saved)
            if (cipherChat) {
                cipherChatAfter = { working: getDatabase().cipherChat, stored: (await reopened.readRoot()).value.cipherChat }
                expect(cipherChatAfter, entry.id).toEqual({ working: false, stored: false })
            }
        }
        results.push({ id: entry.id, result: { database, request, output, variants, stopped: streaming, ...(cipherChatAfter && { cipherChatAfter }) } })
    }
    writeFreshCapture('RISUNEST_DIRECT_OPENAI_SEND_ORACLE', { schema: 1, cases: results })
}, 120000)

type MultigenCase = Overrides & { id: string; choices: string[] }
const multigenSet = readOracleCases<MultigenCase>('native-generation/openai-compatible', 'multigen')

// The stored output row with what each run draws replaced: its message ID, its times and the measured stage times. The
// candidates keep their stage 3 and 4 times, which the send copies before it records them.
function multigenRow(row: RecordValue) {
    const id = String(row.chatId)
    const value = JSON.parse(JSON.stringify(row).replaceAll(id, '{chatId}'),
        (key, entry) => key === 'time' && typeof entry === 'number' ? '{time}' : entry)
    const measured = (info: RecordValue | undefined, keys: string[]) => {
        const timing = info?.stageTiming as Record<string, unknown> | undefined
        for (const key of keys) if (timing && typeof timing[key] === 'number') timing[key] = '{measured}'
    }
    measured(value.generationInfo, ['stage1', 'stage2', 'stage3', 'stage4'])
    for (const candidate of value.responseVariants?.candidates ?? []) {
        for (const message of candidate.messages) measured(message.generationInfo, ['stage1', 'stage2'])
    }
    return value
}

it('captures direct Chat Completions with several choices and the response variants it stores', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    type Hook = { text: string; latest: string; value: string }
    const results: { database: { root?: RecordValue; rootChanges?: unknown }; request: unknown; row?: unknown; history?: unknown;
        hooks?: Hook[]; speech?: string[] }[] = []
    for (const entry of multigenSet.cases) {
        const runtime = await installCase(databaseFor(base, {
            root: { openAIKey: directKey, usePlainFetch: true, useStreaming: false, genTime: 2, requestRetrys: 0,
                removeIncompleteResponse: false, ...entry.root },
            preset: { aiModel: 'gpt-5.5', forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions', ...entry.preset },
            character: entry.character, conversation: entry.conversation, messages: entry.messages,
        }), `openai-multigen-${entry.id}`, activateRoots)
        const database = await storedRecords()
        const before = (await storedConversation()).message
        const bodies: string[] = []
        const unexpected: string[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url).href
            const body = init?.body
            if (url !== directEndpoint || (typeof body !== 'string' && !ArrayBuffer.isView(body))) {
                unexpected.push(url)
                throw new Error('Unexpected direct OpenAI fixture request')
            }
            bodies.push(typeof body === 'string' ? body : new TextDecoder().decode(body))
            return Response.json({ choices: entry.choices.map((content, index) => ({
                index, message: { role: 'assistant', content }, finish_reason: 'stop',
            })) })
        })
        const alerts = observeAlerts()
        resetScriptCache()
        const hooks: Hook[] = []
        const speech: string[] = []
        let unload: (() => Promise<void>) | undefined
        let returned: boolean
        try {
            if (entry.id === 'buffered-plugin-read') {
                vi.stubGlobal('SpeechSynthesisUtterance', class { voice: unknown; constructor(readonly text: string) {} })
                vi.stubGlobal('speechSynthesis', { getVoices: () => [], speak: ({ text }: { text: string }) => speech.push(text) })
                unload = await installEditOutputReader({ characterId: 'character', conversationId: 'conversation' }, (text, latest) => {
                    const value = text === 'A' ? text + '!' : text + latest
                    hooks.push({ text, latest, value })
                    return value
                })
            }
            returned = await sendChat({ historyLimit: false })
            await runtime.flushPendingDataLocally(`openai-multigen-${entry.id}-result`)
            await alerts.drain()
        } finally {
            fetch.mockRestore()
            alerts.unsubscribe()
            vi.unstubAllGlobals()
            await unload?.()
        }
        expect({ returned, unexpected, alerts: alerts.shown, requests: bodies.length }, entry.id)
            .toEqual({ returned: true, unexpected: [], alerts: [], requests: 1 })
        const { message: saved, scriptstate } = await storedConversation()
        const body = JSON.parse(bodies[0])
        const request = { model: body.model, stream: body.stream, n: body.n }
        if (entry.choices.length === 0) {
            expect(saved, entry.id).toHaveLength(before.length)
            expect(body.n, entry.id).toBe(2)
            const messages = structuredClone(saved)
            const timing = messages.at(-1)?.generationInfo?.stageTiming
            if (timing) {
                expect(timing.stage3).toBeGreaterThanOrEqual(0)
                expect(timing.stage4).toBeGreaterThanOrEqual(0)
                Object.assign(timing, { stage3: '{measured}', stage4: '{measured}' })
            }
            results.push({ database, request, history: { messages, scriptstate: scriptstate ?? null } })
            continue
        }
        expect(saved.slice(0, before.length), entry.id).toEqual(before)
        expect(saved, entry.id).toHaveLength(before.length + 1)
        const row = saved.at(-1) as unknown as RecordValue
        const variants = (row.responseVariants as { candidates: { messages: { data: string }[] }[] }).candidates
        expect(variants.map(candidate => candidate.messages.map(message => message.data)), entry.id).toHaveLength(entry.choices.length)
        if (unload) {
            expect(hooks, entry.id).toEqual([{ text: 'A', latest: 'U', value: 'A!' }, { text: 'B', latest: 'A!', value: 'BA!' }])
            expect(speech, entry.id).toEqual(['A!', 'BA!'])
            expect(variants.map(candidate => candidate.messages.map(message => message.data)), entry.id).toEqual([['A!'], ['BA!']])
        }
        results.push({ database, request, row: multigenRow(row), ...(unload && { hooks, speech }) })
    }
    expect(settleOracle(multigenSet, compactRoots(results), {
        generator: import.meta.url,
        tsSources: [...tsSources, 'src/ts/plugins/apiV3/v3.svelte.ts', 'src/ts/plugins/pluginDatabaseAccess.ts',
            'src/ts/process/scripts.ts', 'src/ts/process/tts.ts'],
    })).toMatch(/written|matched/)
}, 120000)

it('captures manual buffered Custom API Continue through real sendChat and reopened storage', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const prefix = 'Synthetic partial answer.'
    const suffix = ' Additional text.'
    const marker = '[Continue the last response]'
    const upstream = 'synthetic-continue-model'
    const earlier = base.messages
    const beforeId = 'manual-continue-target'
    const futureMessage = { preserve: ['ordered', 'metadata'] }
    const message = {
        role: 'char', data: prefix, chatId: beforeId, saying: 'character', time: 1767225600000,
        generationInfo: { generationId: beforeId, model: 'old-model', inputTokens: 10, outputTokens: 4, maxContext: 4000 },
        futureMessage,
    }
    const configured = {
        promptTemplate: [
            { type: 'chat', rangeStart: 0, rangeEnd: 'end' },
            { type: 'plain', type2: 'normal', role: 'system', text: 'Synthetic pre-continue system.' },
            { type: 'postEverything' },
            { type: 'plain', type2: 'normal', role: 'user', text: 'Synthetic trailing user.' },
        ],
        promptSettings: { assistantPrefill: '', postEndInnerFormat: 'Synthetic post-continue system.', sendChatAsSystem: false,
            sendName: false, utilOverride: false, trimStartNewChat: false },
    }
    const results = []
    const { fixture, dispose } = await startFixture()
    try {
        for (const entry of [
            { id: 'manual-continue' },
            { id: 'manual-continue-ordered', ordered: true },
            { id: 'manual-continue-stop', stop: true },
        ]) {
            fixture.reset()
            fixture.script([{ kind: 'completion', content: suffix }])
            const overrides = {
                preset: { proxyRequestModel: 'custom', customProxyRequestModel: upstream, useStreaming: false,
                    autoContinueMinTokens: 0, autoContinueChat: false, ...(entry.ordered ? configured : {}) },
                messages: [...earlier, message],
            }
            const runtime = await installCase(databaseFor(withOrigins(base, fixture), overrides), entry.id, activateRoots)
            expect(getDatabase().aiModel, entry.id).toBe('reverse_proxy')
            expect(getDatabase().useStreaming, entry.id).toBeFalsy()
            expect([getDatabase().autoContinueMinTokens, getDatabase().autoContinueChat], entry.id).toEqual([0, false])
            const database = await storedRecords()
            const before = (await storedConversation()).message
            expect(before.at(-1), entry.id).toMatchObject(message)
            const { calls, restore } = observeFetch()
            const alerts = observeAlerts()
            const controller = new AbortController()
            const reservation = reserveGeneration(() => controller.abort())
            if (!reservation) throw new Error('Could not reserve manual Continue')
            if (entry.stop) fixture.hold()
            resetScriptCache()
            const started = Date.now()
            const pending = sendChat({ continue: true, historyLimit: false, signal: controller.signal }, reservation)
            let returned: boolean
            let ended: number
            try {
                if (entry.stop) {
                    await fixture.waitForRequests(1)
                    expect(fixture.heldCount, entry.id).toBe(1)
                    expect((await storedConversation()).message, entry.id).toEqual(before)
                    const stop = get(generationCancellation)
                    if (!stop) throw new Error('Stop was unavailable during manual Continue')
                    stop()
                    await vi.waitFor(() => expect(fixture.abortedCount, entry.id).toBe(1), { timeout: 10_000 })
                }
                returned = await pending
                await runtime.flushPendingDataLocally(entry.id + '-result')
                ended = Date.now()
                await alerts.drain()
            } finally {
                controller.abort()
                fixture.release()
                await pending.catch(() => {})
                reservation.release()
                restore()
                alerts.unsubscribe()
            }
            expect(alerts.shown, entry.id).toEqual([])
            expect(returned, entry.id).toBe(!entry.stop)
            expect(fixture.requestCount, entry.id).toBe(1)
            expect(fixture.abortedCount, entry.id).toBe(entry.stop ? 1 : 0)
            expect(calls, entry.id).toHaveLength(1)
            const [request] = calls
            const [received] = fixture.requests
            expect(received, entry.id).toMatchObject({ method: 'POST', path: '/v1/chat/completions', text: request.body })
            const body = JSON.parse(request.body!)
            expect(body, entry.id).toMatchObject({ model: upstream, stream: false, max_tokens: 64 })
            expect(body.messages, entry.id).toContainEqual({ role: 'assistant', content: prefix })
            expect(body.messages.map((row: { content: string }) => row.content).join('\n').split(marker).length - 1, entry.id).toBe(1)
            if (entry.ordered) {
                expect(body.messages.slice(-3), entry.id).toEqual([
                    { role: 'assistant', content: prefix },
                    { role: 'system', content: 'Synthetic pre-continue system.\n\n' + marker + '\n\nSynthetic post-continue system.' },
                    { role: 'user', content: 'Synthetic trailing user.' },
                ])
            } else expect(body.messages.at(-1), entry.id).toEqual({ role: 'system', content: marker })
            const saved = (await storedConversation()).message
            expect(saved, entry.id).toHaveLength(before.length)
            expect(saved.slice(0, -1), entry.id).toEqual(before.slice(0, -1))
            const reopened = createPersistentDataStore()
            await reopened.open()
            const after = (await reopened.readConversation('character', 'conversation'))!.value.message
            expect(after, entry.id).toEqual(saved)
            const output = entry.stop ? null : outputObservation(after.at(-1), started, ended)
            if (entry.stop) expect(after, entry.id).toEqual(before)
            else {
                expect(after.at(-1), entry.id).toMatchObject({ futureMessage })
                expect(after.at(-1)!.chatId, entry.id).not.toBe(beforeId)
                expect(output, entry.id).toMatchObject({ text: prefix + suffix, role: 'char',
                    chatIdIsGenerationId: true, timeWithinSend: true })
            }
            results.push({ id: entry.id, result: withoutOrigins({
                database, request, wire: wireRequest(received, request.headers), returned,
                aborted: fixture.abortedCount, stored: { before, after }, output,
            }, fixture) })
        }
    } finally {
        await dispose()
    }
    writeFreshCapture('RISUNEST_COMPATIBLE_CONTINUE_ORACLE', { schema: 1, cases: results })
}, 120000)

it('records the body interceptor rounds of direct Chat Completions from real Send', async () => {
    const text = 'Synthetic intercepted reply 한글 🦊.'
    expect(await recordBodyIntercepters({
        set: 'openai-chat', key: directKey, requestLabels: ['openai_basic', 'openai_streaming'], url: () => directEndpoint,
        overrides: streaming => ({
            root: { openAIKey: directKey, usePlainFetch: true, useStreaming: streaming, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off' },
            preset: {
                aiModel: 'gpt41-mini', forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions',
                mainPrompt: 'Synthetic intercepted main 한글 🦊.', temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20,
            },
        }),
        replies: {
            completion: { status: 200, contentType: 'application/json', body: JSON.stringify({ model: providerAlias, choices: [{
                index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }] }) },
            stream: { status: 200, contentType: 'text/event-stream',
                body: `data: ${JSON.stringify({ model: providerAlias, choices: [{ index: 0, delta: { content: text } }] })}\n\ndata: [DONE]\n\n` },
        },
        activateRoots, generator: 'benchmarks/generation-send/openai-oracle.test.ts', tsSources: [...tsSources, 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)
