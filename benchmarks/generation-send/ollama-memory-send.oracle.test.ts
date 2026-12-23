import { afterAll, afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs'
import { setImmediate as immediate } from 'node:timers/promises'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'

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
const alerts = vi.hoisted(() => ({ errors: [] as string[] }))
vi.mock('../../src/ts/alert', async (original) => {
    const actual = await original<typeof import('../../src/ts/alert')>()
    return { ...actual, alertError: (message: string | Error) => { alerts.errors.push(String(message)) } } satisfies typeof actual
})
vi.mock('../../src/ts/process/luaRuntime', async (original) => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))
const inference = vi.hoisted(() => ({ pipeline: vi.fn(), env: {} }))
vi.mock('@huggingface/transformers', () => inference)

import { deriveEffectivePresetMirrors, normalizeDatabaseDefaults, setDatabase, getDatabase, type Chat, type Database } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { characterFormatUpdate } from '../../src/ts/characters'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { sendChat } from '../../src/ts/process/index.svelte'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { findActiveHistoryWindow } from '../../src/ts/process/historyWindowIndex'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { tokenize } from '../../src/ts/tokenizer'
import { safeStructuredClone } from '../../src/ts/safeStructuredClone'
import { getContextProvider } from '../../src/ts/process/memory/contextualEmbedding'
import { hypaCacheKeys, hypaEmbeddingIdentity } from '../../src/ts/process/memory/hypaCacheKey'
import { createHypaV3Preset } from '../../src/ts/process/memory/hypav3'
import { getDeviceSettings, updateDeviceSettings } from '../../src/ts/storage/deviceSettings'
import { getHypaEmbeddingCache } from '../../src/ts/storage/hypaEmbeddingCache'
import { getRuntimePerformanceProfile, setRuntimePerformanceProfile } from '../../src/ts/runtimePerformanceProfile'
import localforage from 'localforage'
import { luaAssetResponse } from './happyDomLuaRuntime'
import { recordSubrequestPlugin, unloadSyntheticPlugin, type SubrequestPlugin } from './pluginOracleSupport'

type RecordValue = Record<string, unknown>
// `summary` and `main` go to hosted Ollama. An embedding without a URL uses the local extractor.
// `completions` and remote embeddings use `globalFetch`. `abort` stops an in-flight request.
type Step = { phase: 'summary' | 'main' | 'completions' | 'embedding'; content?: string; status?: number; error?: string;
    url?: string; reply?: unknown; vectors?: number[][]; abort?: boolean }
// `nativeDecline` is the refusal the native route's memory admission applies to the row, or null when it sends natively.
type Entry = { id: string; mode: 'supa' | 'hypav3' | 'hypav2' | 'hanurai' | 'additional'; nativeDecline: string | null; root?: RecordValue; preset?: RecordValue;
    character?: RecordValue; conversation?: RecordValue; messages?: unknown[]; historyLimit?: boolean; continue?: boolean; steps: Step[]; expected: 'success' | 'main-failure' | 'memory-failure' | 'embedding-failure' | 'aborted'; summaryCount: number;
    summaryMemos?: string[]; alert?: string; consoleError?: string; plugin?: SubrequestPlugin }
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: unknown[]; randomSeed: number }
const memoryFields = ['supaMemoryData', 'hypaV2Data', 'hypaV3Data', 'lastMemory'] as const
const hostedEndpoint = 'http://127.0.0.1:80/api/chat'
const completionsEndpoint = 'https://api.openai.com/v1/completions'
// The web build's embedding cache, which survives rows unless cleared.
const vectorStore = localforage.createInstance({ name: 'hypaVector' })

// mulberry32: every row draws the same sequence, without the repeats a constant would give generated ids.
function seededRandom(seed: number) {
    let state = seed >>> 0
    return () => {
        state = (state + 0x6D2B79F5) >>> 0
        let value = Math.imul(state ^ (state >>> 15), state | 1)
        value ^= value + Math.imul(value ^ (value >>> 7), value | 61)
        return ((value ^ (value >>> 14)) >>> 0) / 4294967296
    }
}

function encoded(value: unknown): unknown {
    if (value === undefined) return { js: 'undefined' }
    if (typeof value === 'number' && (!Number.isFinite(value) || Object.is(value, -0))) return { js: Object.is(value, -0) ? '-0' : String(value) }
    if (Array.isArray(value)) return Array.from(value, encoded)
    if (value !== null && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, encoded(item)]))
    return value
}

function memory(chat: Chat) {
    return Object.fromEntries(memoryFields.map(field => [field, Object.hasOwn(chat, field)
        ? { present: true, value: encoded(safeStructuredClone(chat[field])) } : { present: false }]))
}
function jsonMemory(chat: Chat) {
    const raw = Object.fromEntries(memoryFields.filter(field => Object.hasOwn(chat, field))
        .map(field => [field, safeStructuredClone(chat[field])]))
    return memory(JSON.parse(JSON.stringify(raw)) as Chat)
}
function failure(error: unknown) {
    return error instanceof Error ? { name: error.name, message: error.message } : { name: typeof error, message: String(error) }
}
function databaseFor(base: Base, entry: Entry): Database {
    return structuredClone({ ...base.root, ...entry.root, botPresets: [{ ...base.preset, ...entry.preset }],
        characters: [{ ...base.character, ...entry.character, chats: [{ ...base.conversation, ...entry.conversation, message: entry.messages ?? base.messages }] }] }) as unknown as Database
}
async function reload(label: string) {
    const store = getPersistentDataStore()
    const database = await store.materializeDatabase()
    const { revision } = await store.replaceFromDatabase(database)
    setDatabase(projectCompleteScalableWorkingSet(database, 'character', revision, new Set(['character'])))
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally(label)
    await immediate()
}
async function activate(base: Base, entry: Entry, retainEmbeddings = false) {
    if (!retainEmbeddings) await vectorStore.clear()
    const store = getPersistentDataStore()
    const database = normalizeDatabaseDefaults(databaseFor(base, entry))
    characterFormatUpdate(database.characters[0])
    deriveEffectivePresetMirrors(database)
    deriveEffectivePersonaMirrors(database)
    const { revision } = await store.replaceFromDatabase(database)
    setDatabase(projectCompleteScalableWorkingSet(database, 'character', revision, new Set(['character'])))
    selectedCharID.set(0)
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally(`memory-send-${entry.id}-before`)
    await immediate()
    await reload(`memory-send-${entry.id}-reload`)
    return runtime
}

/** The preset numbers a row clears. The settings screen stores a cleared field as `null`. */
function clearedNumbers(entry: Entry) {
    const [preset] = (entry.root?.hypaV3Presets ?? []) as { settings: RecordValue }[]
    return Object.keys(preset?.settings ?? {}).filter(field => preset.settings[field] === null)
}
async function storeClearedNumbers(fields: string[], label: string) {
    const settings = getDatabase().hypaV3Presets[0].settings as unknown as RecordValue
    for (const field of fields) settings[field] = null
    await immediate()
    await getPersistentDataRuntime().flushPendingDataLocally(label)
    await reload(`${label}-reload`)
}

interface LocalReference {
    id: string
    trace: { phase: Step['phase']; body: string }[]
    afterReloadStored: ReturnType<typeof memory>
}

async function checkVoyageV3(
    base: Base, remote: Entry,
    reference: LocalReference,
    serve: (handler: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>) => void,
) {
    const db = databaseFor(base, remote)
    db.hypaV3Presets[0].settings.summaryChunkSeparator = '\\.\\s+'
    const root = { ...remote.root, hypaV3Presets: db.hypaV3Presets, hypaModel: 'voyageContext3', voyageApiKey: 'synthetic-voyage-token' }
    const experimental = db.hypaV3Presets[0].settings.useExperimentalImpl
    const producer = experimental ? 'hypa-v2' as const : 'hypa-v3-group' as const
    const { summaries } = db.characters[0].chats[0].hypaV3Data!
    const groups = summaries.map(summary => summary.text.split(/\.\s+/))
    // One group request replaces the document requests, and every chunk of a summary takes that summary's vector.
    const lengths = summaries.map(summary => summary.text.split('\n\n').length)
    const vectors: number[][] = []
    let requests = 0
    while (vectors.length < lengths.reduce((sum, length) => sum + length)) vectors.push(...remote.steps[requests++].vectors!)
    const documents = groups.map((group, i) => group.map(() => vectors[lengths.slice(0, i).reduce((sum, length) => sum + length, 0)]))
    const trace = reference.trace.slice(requests)
    const steps = remote.steps.slice(requests)
    const inputsOf = (body: string) => [JSON.parse(body).input as string | string[]].flat()
    const provider = getContextProvider(root.hypaModel)!
    const identity = hypaEmbeddingIdentity(root.hypaModel)
    const keys = await hypaCacheKeys(groups.flatMap(group => group.map(content => ({
        producer, content, identity, contextSuffix: provider.getCacheKeySuffix(group),
    }))))
    const cachedVectors = documents.flat()
    if (experimental) for (const [index, { phase, body }] of trace.entries()) {
        if (phase !== 'embedding') continue
        keys.push(...await hypaCacheKeys(inputsOf(body).map(content => ({ producer, content, identity, contextSuffix: provider.getCacheKeySuffix() }))))
        cachedVectors.push(...steps[index].vectors!)
    }
    const store = getPersistentDataStore()
    for (const warm of [false, true]) {
        const id = `${remote.id}-voyage-${warm ? 'warm' : 'cold'}`
        const runtime = await activate(base, { ...remote, root, id }, warm)
        alerts.errors.length = 0
        // The experimental mode caches its queries too.
        let position = !warm ? 0 : experimental ? trace.length : 1
        serve(async (input, init) => {
            const index = position++
            const expected = trace[index - 1]
            const step = steps[index - 1]
            if (index > trace.length || init?.method !== 'POST') throw new Error(`${id}: unexpected provider request`)
            if (expected?.phase === 'main') {
                expect(String(input), id).toBe(hostedEndpoint)
                expect(init.body, id).toBe(expected.body)
                return Response.json({ model: 'synthetic-memory-model', done: true,
                    message: { role: 'assistant', content: step.content } })
            }
            expect(String(input), id).toBe('https://api.voyageai.com/v1/contextualizedembeddings')
            expect(new Headers(init.headers).get('authorization') === 'Bearer ' + root.voyageApiKey, id).toBe(true)
            const inputs = index === 0 ? groups : inputsOf(expected.body).map(text => [text])
            expect(init.body, id).toBe(JSON.stringify({
                model: 'voyage-context-3', inputs, input_type: index === 0 ? 'document' : 'query',
            }))
            const reply = index === 0 ? documents : step.vectors!.map(vector => [vector])
            return Response.json({ data: reply.map(group => ({ data: group.map(embedding => ({ embedding })) })) })
        })
        resetScriptCache()
        const reservation = reserveGeneration()
        expect(reservation, id).not.toBeNull()
        await expect(sendChat({ historyLimit: false }, reservation!).finally(() => reservation!.release()), id).resolves.toBe(true)
        expect(position, id).toBe(trace.length + 1)
        expect(alerts.errors, id).toEqual([])
        await runtime.flushPendingDataLocally(`${id}-persist`)
        await reload(`${id}-reopen`)
        const saved = (await store.readConversation('character', 'conversation'))!.value
        expect(memory(saved), id).toEqual(reference.afterReloadStored)
        expect((await vectorStore.keys()).sort(), id).toEqual([...keys].sort())
        const cached = await getHypaEmbeddingCache().read(keys)
        expect(keys.map(key => Array.from(cached.get(key)?.vector ?? [])), id).toEqual(cachedVectors)
    }
}

// The transformer keeps one extractor alive across profiles.
const extract = vi.fn<(texts: string[]) => Promise<{ data: Float32Array }>>()
const initialPerformanceProfile = getRuntimePerformanceProfile()

function installInference(summarize?: (text: string) => Promise<{ summary_text: string }[]>) {
    inference.pipeline.mockImplementation(async (task: string, model: string, options: unknown) => {
        if (task === 'summarization' && summarize) {
            expect(model).toBe('Xenova/distilbart-cnn-6-6')
            return Object.assign((text: string) => summarize(text), { dispose: async () => {} })
        }
        expect(task).toBe('feature-extraction')
        expect(model).toBe('Xenova/all-MiniLM-L6-v2')
        expect(options).toMatchObject({ device: 'wasm' })
        return (texts: string[], opts: unknown) => {
            expect(opts).toEqual({ pooling: 'mean', normalize: true })
            return extract(texts)
        }
    })
    vi.stubGlobal('caches', { open: async () => ({}) })
}

async function checkLocalInference(
    base: Base, remote: Entry,
    reference: LocalReference,
    serve: (handler: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>) => void,
    supa: { entry: Entry; reference: LocalReference },
) {
    const root = { ...remote.root }
    delete root.hypaModel
    delete root.hypaCustomSettings
    const hosted = reference.trace.filter(step => step.phase !== 'embedding')
    const inputs = reference.trace.filter(step => step.phase === 'embedding').map(step => {
        const { input } = JSON.parse(step.body) as { input: string | string[] }
        return Array.isArray(input) ? input : [input]
    })
    const vectors = remote.steps.filter(step => step.phase === 'embedding').map(step => step.vectors!)
    const documentKeys = await hypaCacheKeys(inputs[0].map(content => ({
        producer: 'hypa-v1-text', content, identity: hypaEmbeddingIdentity('MiniLM'),
    })))
    const sortedKeys = [...documentKeys].sort()
    const store = getPersistentDataStore()
    const queryError = 'Synthetic MiniLM query failure.'
    let summarize: (text: string) => Promise<{ summary_text: string }[]>
    installInference(text => summarize(text))

    const scenarios = remote.mode === 'hanurai' ? ['stream'] : ['success', 'stop', 'warm', 'query failure', 'stopped query failure', 'stream']
    for (const scenario of scenarios) {
        const id = `${remote.id}-local-${scenario}`
        const streaming = scenario === 'stream'
        const controller = new AbortController()
        const stopped = scenario === 'stop' || scenario === 'stopped query failure'
        const failed = scenario === 'query failure' || scenario === 'stopped query failure'
        const completed = !stopped && !failed
        const firstCall = scenario === 'warm' ? 1 : 0
        const expectedCalls = inputs.slice(firstCall, failed ? 2 : inputs.length)
        const called: string[][] = []
        const requests: string[] = []
        const clock = vi.spyOn(Date, 'now').mockReturnValue(1767225600000)
        const random = vi.spyOn(Math, 'random').mockImplementation(seededRandom(base.randomSeed))
        try {
            const runtime = await activate(base, streaming ? {
                ...remote, id, root: { ...root, useStreaming: true, streamingDisplayOptimizationMode: 'off' },
                preset: { ...remote.preset, useStreaming: true },
            } : { ...remote, root, id }, scenario === 'warm')
            alerts.errors.length = 0
            expect(getDatabase().hypaModel).toBe('MiniLM')
            const before = (await store.readConversation('character', 'conversation'))!.value
            serve(async (input, init) => {
                const step = hosted[requests.length]
                if (!step || String(input) !== hostedEndpoint || init?.method !== 'POST' || typeof init.body !== 'string') {
                    throw new Error(`${id}: unexpected provider request`)
                }
                const stream = streaming && step.phase === 'main'
                const expected = stream ? JSON.stringify({ ...JSON.parse(step.body), stream: true }) : step.body
                expect(init.body, step.phase).toBe(expected)
                requests.push(step.phase)
                const frame = { model: 'synthetic-memory-model', done: true,
                    message: { role: 'assistant', content: remote.steps.find(value => value.phase === step.phase)!.content } }
                return stream ? new Response(JSON.stringify(frame) + '\n', { headers: { 'content-type': 'application/x-ndjson' } })
                    : Response.json(frame)
            })
            extract.mockImplementation(async texts => {
                const index = firstCall + called.length
                called.push(texts)
                expect(texts, `${id} embedding input ${index}`).toEqual(inputs[index])
                if (index === 1) {
                    expect((await vectorStore.keys()).sort(), `${id} document cache before first query`).toEqual(sortedKeys)
                    if (stopped) controller.abort()
                    if (failed) throw new Error(queryError)
                }
                return { data: Float32Array.from(vectors[index].flat()) }
            })
            resetScriptCache()
            const reservation = reserveGeneration()
            expect(reservation, id).not.toBeNull()
            const sending = sendChat({ historyLimit: false, signal: controller.signal }, reservation!)
                .finally(() => reservation!.release())
            if (failed && !stopped) await expect(sending, id).rejects.toMatchObject({ name: 'Error', message: queryError })
            else await expect(sending, id).resolves.toBe(completed)
            // Legacy Hypa ranks before summary. V2 has already summarized when the query fails.
            const summarySent = !failed || remote.mode === 'hypav2'
            const successRequests = remote.mode === 'hanurai' ? ['main'] : ['summary', 'main']
            expect(requests, id).toEqual(completed ? successRequests : summarySent ? ['summary'] : [])
            expect(called, id).toEqual(expectedCalls)
            expect((await vectorStore.keys()).sort(), id).toEqual(sortedKeys)
            expect(alerts.errors, id).toEqual([])
            await runtime.flushPendingDataLocally(`${id}-persist`)
            await reload(`${id}-reopen`)
            const saved = (await store.readConversation('character', 'conversation'))!.value
            expect(memory(saved), id).toEqual(failed ? memory(before) : reference.afterReloadStored)
            expect(saved.message.slice(0, before.message.length), id).toEqual(before.message)
            expect(saved.message, id).toHaveLength(before.message.length + Number(completed))
            if (completed) expect(saved.message.at(-1)?.data, id).toBe('Synthetic final response.')
            expect((await vectorStore.keys()).sort(), id).toEqual(sortedKeys)
            const cached = await getHypaEmbeddingCache().read(documentKeys)
            for (const [index, key] of documentKeys.entries()) {
                const row = cached.get(key)
                expect(row?.dimensions, id).toBe(vectors[0][index].length)
                expect(Array.from(row?.vector ?? []), id).toEqual(vectors[0][index].map(Math.fround))
            }
        } finally {
            controller.abort()
            clock.mockRestore()
            random.mockRestore()
        }
    }

    if (remote.mode !== 'hypav2') return
    // The reference summary request's first message is the unmodified batch, before the system prompt.
    for (const { entry, reference: source } of [supa, { entry: remote, reference }]) {
        const batch = JSON.parse(source.trace.find(step => step.phase === 'summary')!.body).messages[0].content as string
        const main = source.trace.find(step => step.phase === 'main')!
        const summary = entry.steps.find(step => step.phase === 'summary')!.content!
        const response = entry.steps.find(step => step.phase === 'main')!.content!
        const v2 = entry.mode === 'hypav2'
        for (const scenario of ['success', 'failure']) {
            const id = `${entry.mode}-distilbart-${scenario}`
            const success = scenario === 'success'
            const batches: string[] = []
            const called: string[][] = []
            const bodies: string[] = []
            const clock = vi.spyOn(Date, 'now').mockReturnValue(1767225600000)
            const random = vi.spyOn(Math, 'random').mockImplementation(seededRandom(base.randomSeed))
            try {
                const runtime = await activate(base, { ...entry, id, root: {
                    ...(v2 ? root : entry.root), supaModelType: 'distilbart', supaMemoryKey: '',
                } })
                alerts.errors.length = 0
                const before = (await store.readConversation('character', 'conversation'))!.value
                summarize = async text => {
                    batches.push(text)
                    if (!success) throw new Error('Synthetic DistilBART failure.')
                    return [{ summary_text: summary }]
                }
                extract.mockImplementation(async texts => {
                    called.push(texts)
                    return { data: Float32Array.from(vectors[called.length - 1].flat()) }
                })
                serve(async (input, init) => {
                    if (String(input) !== hostedEndpoint || init?.method !== 'POST' || typeof init.body !== 'string') {
                        throw new Error(`${id}: unexpected provider request`)
                    }
                    bodies.push(init.body)
                    return Response.json({ model: 'synthetic-memory-model', done: true,
                        message: { role: 'assistant', content: response } })
                })
                resetScriptCache()
                const reservation = reserveGeneration()
                expect(reservation, id).not.toBeNull()
                const result = await sendChat({ historyLimit: false }, reservation!).finally(() => reservation!.release())
                const expected = [batch]
                if (!success && v2) expected.push(`user: ${before.message[2].data}\nassistant: ${before.message[3].data}`)
                expect(batches, `${id} raw batches`).toEqual(expected)
                expect(result, id).toBe(success)
                expect(called, id).toEqual(v2 && success ? inputs : [])
                expect(bodies, id).toEqual(success ? [main.body] : [])
                expect(alerts.errors, id).toEqual(success ? [] : [expect.stringContaining(v2
                    ? "can't summarize last 4 messages" : 'SupaMemory: Summarizer: Error: Synthetic DistilBART failure.')])
                await runtime.flushPendingDataLocally(`${id}-persist`)
                await reload(`${id}-reopen`)
                const saved = (await store.readConversation('character', 'conversation'))!.value
                expect(memory(saved), id).toEqual(success ? source.afterReloadStored : memory(before))
                expect(saved.message.slice(0, before.message.length), id).toEqual(before.message)
                expect(saved.message, id).toHaveLength(before.message.length + Number(success))
                if (success) expect(saved.message.at(-1)?.data, id).toBe(response)
            } finally {
                clock.mockRestore()
                random.mockRestore()
            }
        }
    }
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
})

afterEach(() => {
    setRuntimePerformanceProfile(initialPerformanceProfile)
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

it.each(['memory', 'additional text'])('captures %s Send requests and persisted memory through real closed boundaries', async (feature) => {
    const set = readOracleCases<Entry>('memory', feature === 'memory' ? 'send' : 'additional-text')
    const base = (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base
    if (feature === 'memory') {
        setRuntimePerformanceProfile('normal')
        vi.spyOn(navigator, 'hardwareConcurrency', 'get').mockReturnValue(10)
        installInference()
    }
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    const diagnostics = feature === 'memory' ? process.env.RISUNEST_MEMORY_SEND_DIAGNOSTICS : undefined
    if (diagnostics) writeFileSync(diagnostics, '', { flag: 'wx' })
    const store = getPersistentDataStore()
    await store.open()
    const results: unknown[] = []
    const failures: { id: string; error: ReturnType<typeof failure> }[] = []
    let fetchHandler: ((input: RequestInfo | URL, init?: RequestInit) => Promise<Response>) | undefined
    const outside: string[] = []
    // A rejection the row plans, such as the abort a stop gives an in-flight fetch.
    const planned = new WeakSet<object>()
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const luaAsset = luaAssetResponse(input)
        if (luaAsset) return luaAsset
        if (!fetchHandler) {
            const message = `Unplanned request outside a Send: ${String(input)}`
            outside.push(message)
            throw new Error(message)
        }
        try { return await fetchHandler(input, init) }
        catch (error) {
            if (!(typeof error === 'object' && error !== null && planned.has(error))) outside.push(`Fetch observation failed: ${failure(error).message}`)
            throw error
        }
    }))
    for (const entry of set.cases) {
        const violations: string[] = []
        const trace: RecordValue[] = []
        const consoleErrors: { kind: string; message: string }[] = []
        const observation: RecordValue = { id: entry.id, trace }
        const controller = new AbortController()
        let timer: ReturnType<typeof setTimeout> | undefined
        let expired = false
        const restoreClock = vi.spyOn(Date, 'now').mockReturnValue(1767225600000)
        const restoreRandom = vi.spyOn(Math, 'random').mockImplementation(seededRandom(base.randomSeed))
        const restoreError = vi.spyOn(console, 'error').mockImplementation((...args: unknown[]) => {
            const error = args[0] as { name?: string; message?: string; stack?: string } | null
            const message = args.map(String).join(' ')
            // Empty request hooks currently log this error. Its presence is not a contract.
            if (args.length === 1 && error?.name === 'TypeError'
                && error.message === "Cannot read properties of null (reading 'displayData')"
                && error.stack?.includes('requestChatDataUnderHold')) {
                consoleErrors.push({ kind: 'empty-request-hooks', message: error.message })
                return
            }
            const plannedFailure = entry.steps.find(step => step.phase === 'summary' && step.error)?.error
            if (entry.mode === 'hypav3' && plannedFailure && String(args[0]).includes('Hypa')
                && args[1] === 'Summarization failed:' && message.includes(plannedFailure)) {
                consoleErrors.push({ kind: 'planned-summary-failure', message })
                return
            }
            // Logged text that the row plans, such as an abort's engine-specific error; kept out of the result.
            if (entry.consoleError && message.includes(entry.consoleError)) {
                consoleErrors.push({ kind: 'planned', message })
                return
            }
            violations.push(`Unexpected console error: ${message}`)
        })
        const reject = (message: string): never => { violations.push(message); throw new Error(message) }
        const previousSettings = entry.historyLimit ? getDeviceSettings() : null
        try {
            const runtime = await activate(base, entry)
            if (clearedNumbers(entry).length) await storeClearedNumbers(clearedNumbers(entry), `memory-send-${entry.id}-cleared`)
            alerts.errors.length = 0
            expect(getDatabase().aiModel).toBe('ollama-hosted')
            expect(getDatabase().subModel).toBe(entry.preset?.subModel ?? 'ollama-hosted')
            expect(getDatabase().characters[0].supaMemory).toBe(feature === 'memory')
            if (entry.character) expect(getDatabase().characters[0], entry.id).toMatchObject(entry.character)
            expect(getDatabase().characters[0].triggerscript).toEqual([])
            expect(getDatabase().modules).toEqual([])
            expect(getDatabase().enabledModules).toEqual([])
            for (const hooks of [pluginV2.replacerbeforeRequest, pluginV2.replacerafterRequest, pluginV2.chatOutput]) expect(hooks.size).toBe(0)
            if (entry.plugin) observation.pluginTape = await recordSubrequestPlugin(entry.plugin)
            // The send reads the row's settings, so a decline row's setting survives normalization and the preset mirror.
            const cleared = clearedNumbers(entry)
            const settings = structuredClone({ ...entry.root, ...entry.preset })
            for (const field of cleared) delete (settings.hypaV3Presets as { settings: RecordValue }[])[0].settings[field]
            expect(getDatabase(), entry.id).toMatchObject(settings)
            if (cleared.length) {
                // The store keeps the cleared fields. The load gives the working copy their defaults.
                const stored = (await store.readRoot()).value.hypaV3Presets[0].settings as unknown as RecordValue
                const loaded = getDatabase().hypaV3Presets[0].settings as unknown as RecordValue
                const defaults = createHypaV3Preset().settings as unknown as RecordValue
                for (const field of cleared) {
                    expect(stored[field], `${entry.id}: ${field}`).toBeNull()
                    expect(loaded[field], `${entry.id}: ${field}`).toBe(defaults[field])
                }
            }
            const before = (await store.readConversation('character', 'conversation'))!.value
            observation.before = memory(before)
            // These are the actual hosted model's cl100k counts, never stand-in policy counts.
            observation.historyTextTokens = await Promise.all(before.message.map(async message => ({ id: message.chatId, count: await tokenize(message.data) })))
            let position = 0
            const local = entry.steps.some(step => step.phase === 'embedding' && !step.url)
            if (local) expect(getDatabase().hypaModel, entry.id).toBe('MiniLM')
            extract.mockImplementation(async texts => {
                const step = entry.steps[position++]
                if (!local || step?.phase !== 'embedding' || step.url || step.vectors?.length !== texts.length) {
                    return reject(`${entry.id}: unexpected local embedding ${position}`)
                }
                const live = getDatabase().characters[0].chats[0]
                trace.push({ phase: step.phase, body: JSON.stringify({ input: texts }), liveMemory: memory(live), jsonMemory: jsonMemory(live) })
                return { data: Float32Array.from(step.vectors.flat()) }
            })
            fetchHandler = async (input, init) => {
                const step = entry.steps[position++]
                if (!step) return reject(`${entry.id}: unplanned request ${position}`)
                const hosted = step.phase === 'summary' || step.phase === 'main'
                const endpoint = hosted ? hostedEndpoint : step.phase === 'completions' ? completionsEndpoint : step.url
                if (String(input) !== endpoint || init?.method !== 'POST') return reject(`${entry.id}: unexpected endpoint or method ${String(input)}`)
                if (typeof init?.body !== 'string') return reject(`${entry.id}: expected a buffered request body`)
                const body = init.body
                const live = getDatabase().characters[0].chats[0]
                let reply: unknown
                if (hosted) {
                    const parsed = JSON.parse(body) as { model?: string; stream?: boolean; messages?: unknown[] }
                    if (parsed.model !== 'synthetic-memory-model' || parsed.stream !== false || !Array.isArray(parsed.messages)) return reject(`${entry.id}: unexpected hosted body`)
                    if ('temperature' in parsed || 'max_tokens' in parsed) return reject(`${entry.id}: unplanned hosted parameters`)
                    if (entry.continue && entry.historyLimit && step.phase === 'main') {
                        observation.windowStart = findActiveHistoryWindow('character', 'conversation')?.absoluteStartIndex
                    }
                    trace.push({ phase: step.phase, body, liveMemory: memory(live), jsonMemory: jsonMemory(live) })
                    reply = step.error ? { error: step.error } : { model: 'synthetic-memory-model', done: true, message: { role: 'assistant', content: step.content } }
                } else {
                    // The plain fetch transport sends what `fetchWithTauri` sends: these headers and this body.
                    const headers = init.headers instanceof Headers ? [...init.headers] : Object.entries(init.headers ?? {})
                    trace.push({ phase: step.phase, url: endpoint, headers, body, liveMemory: memory(live), jsonMemory: jsonMemory(live) })
                    if (step.vectors) {
                        const request = JSON.parse(body) as { input?: unknown }
                        const count = Array.isArray(request.input) ? request.input.length : 1
                        if (count !== step.vectors.length) return reject(`${entry.id}: ${count} embedding inputs for ${step.vectors.length} planned vectors`)
                        reply = { object: 'list', data: step.vectors.map((embedding, index) => ({ object: 'embedding', index, embedding })) }
                    } else reply = step.reply
                }
                if (step.abort) {
                    controller.abort()
                    // A fetch the stop reaches rejects with the signal's reason; one it does not reach is answered.
                    const signal = init.signal
                    if (signal?.aborted) {
                        const reason = signal.reason as unknown
                        if (typeof reason === 'object' && reason !== null) planned.add(reason)
                        throw reason
                    }
                }
                return new Response(JSON.stringify(reply), { status: step.status ?? 200, headers: { 'Content-Type': 'application/json' } })
            }
            resetScriptCache()
            const reservation = reserveGeneration()
            expect(reservation).not.toBeNull()
            if (entry.historyLimit) updateDeviceSettings({ generationHistoryLimitEnabled: true, generationHistoryLimitMultiplier: 1 })
            const pending = sendChat({ continue: entry.continue, historyLimit: !!entry.historyLimit, signal: controller.signal }, reservation!).finally(() => reservation!.release())
            const guard = new Promise<never>((_resolve, reject) => {
                timer = setTimeout(() => { expired = true; violations.push('External Send completion guard expired'); controller.abort(); reject(new Error('External Send completion guard expired')) }, 15000)
            })
            let outcome: { kind: 'returned'; value: boolean } | { kind: 'thrown'; error: ReturnType<typeof failure> }
            try { outcome = { kind: 'returned', value: await Promise.race([pending, guard]) } }
            catch (error) { outcome = { kind: 'thrown', error: failure(error) } }
            finally { clearTimeout(timer) }
            observation.outcome = outcome
            observation.alerts = [...alerts.errors]
            expect(expired, entry.id).toBe(false)
            await runtime.flushPendingDataLocally(`memory-send-${entry.id}-after`)
            const saved = (await store.readConversation('character', 'conversation'))!.value
            observation.afterFlush = memory(saved)
            observation.output = entry.expected === 'success' ? {
                role: saved.message.at(-1)?.role, data: saved.message.at(-1)?.data,
                ...(entry.continue && {
                    historyLength: saved.message.length,
                    replaced: saved.message.at(-1)?.chatId !== before.message.at(-1)?.chatId,
                }),
                inputTokens: saved.message.at(-1)?.generationInfo?.inputTokens,
                outputTokens: saved.message.at(-1)?.generationInfo?.outputTokens,
            } : null
            await reload(`memory-send-${entry.id}-after-reload`)
            observation.afterReload = memory(getDatabase().characters[0].chats[0])
            const reopened = (await store.readConversation('character', 'conversation'))!.value
            observation.afterReloadStored = memory(reopened)
            // What the send left in the device embedding cache, for the rows that embed.
            if (entry.steps.some(step => step.phase === 'embedding')) observation.embeddingCache = (await vectorStore.keys()).sort()
            expect(violations, entry.id).toEqual([])
            expect(position, entry.id).toBe(entry.steps.length)
            const history = saved.message.slice(0, before.message.length)
            if (entry.continue) {
                const tail = saved.message.at(-1)!
                expect(saved.message.slice(0, -1), entry.id).toEqual(before.message.slice(0, -1))
                expect(tail.role, entry.id).toBe('char')
                expect(tail.chatId, entry.id).toBeTruthy()
                expect(tail.chatId, entry.id).toBe(tail.generationInfo?.generationId)
                expect(tail.chatId, entry.id).not.toBe(before.message.at(-1)?.chatId)
                expect(reopened.message, entry.id).toEqual(saved.message)
            } else if (entry.historyLimit) {
                expect(history, entry.id).toEqual(before.message.map((message, index) => index === 5 ? { ...message, data: 'Recent River.' } : message))
                observation.parsedHistory = history
            } else expect(history, entry.id).toEqual(before.message)
            expect(saved.message, entry.id).toHaveLength(before.message.length + Number(entry.expected === 'success' && !entry.continue))
            expect((saved as unknown as RecordValue).futureConversation, entry.id).toEqual((before as unknown as RecordValue).futureConversation)
            expect(observation.afterReload, entry.id).toEqual(observation.afterFlush)
            expect(observation.afterReloadStored, entry.id).toEqual(observation.afterFlush)
            const main = trace.find(step => step.phase === 'main')
            if (entry.expected === 'success') {
                expect(outcome, entry.id).toEqual({ kind: 'returned', value: true })
                const prefix = entry.continue ? before.message.at(-1)!.data : ''
                expect(saved.message.at(-1)?.data, entry.id).toBe(prefix + 'Synthetic final response.')
                expect(alerts.errors, entry.id).toEqual([])
            } else if (entry.expected === 'embedding-failure') {
                expect(outcome, entry.id).toEqual({ kind: 'thrown', error: { name: 'string', message: JSON.stringify(entry.steps.at(-1)!.reply) } })
                expect(main, entry.id).toBeUndefined()
            } else if (entry.expected === 'main-failure') {
                expect(outcome, entry.id).toEqual({ kind: 'thrown', error: { name: 'ResponseError', message: 'Synthetic main failure.' } })
                expect(alerts.errors, entry.id).toEqual([])
            } else if (entry.expected === 'aborted') {
                expect(outcome, entry.id).toEqual({ kind: 'returned', value: false })
                expect(alerts.errors, entry.id).toEqual([])
                expect(main, entry.id).toBeUndefined()
            } else {
                expect(outcome, entry.id).toEqual({ kind: 'returned', value: false })
                expect(alerts.errors, entry.id).toHaveLength(1)
                expect(alerts.errors[0], entry.id).toContain(entry.alert)
                expect(main, entry.id).toBeUndefined()
            }
            if (entry.mode === 'additional') {
                const query = JSON.parse(trace[1].body as string).input
                expect(query, entry.id).toBe(entry.historyLimit
                    ? 'River: Boundary.\n\nVale: Recent River.\n\nRiver: Latest.'
                    : 'River: Start.\n\nVale: Reply.\n\nGuest: Aside.\n\nVale: Fourth.')
                if (main) {
                    const messages = JSON.parse(main.body as string).messages as { content: string }[]
                    const prompt = messages.map(message => message.content).join('\n')
                    expect(prompt, entry.id).toContain('Guide Vale.\n\nFirst for Vale.\n\nSecond.\n\nThird for River.\n\nDescription of Vale: Calm.')
                    expect(prompt, entry.id).not.toContain('Discarded.')
                }
            } else if (entry.mode === 'supa') {
                if (entry.summaryCount === 0) {
                    expect(saved.supaMemoryData, entry.id).toBe(before.supaMemoryData)
                    expect(saved.lastMemory, entry.id).toBe(before.lastMemory)
                } else {
                    expect(saved.supaMemoryData, entry.id).toContain(entry.plugin ? 'Synthetic summary A.!' : 'Synthetic summary A.')
                    if (entry.root?.hypaMemory === true) {
                        expect(saved.supaMemoryData, entry.id).toMatch(/^hypa:\n/)
                        const records = JSON.parse(saved.supaMemoryData!.slice('hypa:\n'.length)) as { id: string }[]
                        expect(records[0].id, entry.id).toBe(saved.lastMemory)
                    } else {
                        expect(saved.supaMemoryData?.split('\n')[0], entry.id).toBe(saved.lastMemory)
                    }
                    expect(saved.lastMemory, entry.id).not.toBe(before.lastMemory)
                    if (entry.expected !== 'aborted') expect(main?.jsonMemory, entry.id).toEqual(memory(saved))
                }
            } else if (entry.mode === 'hypav3') {
                if (local) {
                    const ranked = entry.id === 'hypav3-experimental-local-ranked'
                    const selected = ranked ? 1 : 0
                    expect(saved.hypaV3Data?.metrics, entry.id).toMatchObject({
                        lastRecentSummaries: ranked ? [3] : [], lastSimilarSummaries: [selected], lastRandomSummaries: [],
                    })
                    const prompt = JSON.parse(main!.body as string).messages[0].content
                    expect(prompt, entry.id).toContain(saved.hypaV3Data!.summaries[selected].text)
                    const inputs = trace.filter(step => step.phase === 'embedding').flatMap(step => JSON.parse(step.body as string).input as string[])
                    const keys = await hypaCacheKeys(inputs.map(content => ({
                        producer: 'hypa-v2', content, identity: hypaEmbeddingIdentity('MiniLM'),
                    })))
                    expect(observation.embeddingCache, entry.id).toEqual([...new Set(keys)].sort())
                }
                if (entry.continue && entry.historyLimit) {
                    // Seven 25-token messages reach the 160-token window budget. The summary also covers the omitted first row.
                    expect(observation.windowStart, entry.id).toBe(1)
                    expect(saved.hypaV3Data?.metrics?.lastRecentSummaries, entry.id).toEqual(local ? [] : [0])
                    expect(JSON.parse(main!.body as string).messages, entry.id).toEqual([
                        { role: 'system', content: expect.stringContaining(before.hypaV3Data!.summaries[0].text) },
                        { role: 'user', content: before.message.at(-2)!.data },
                        { role: 'assistant', content: before.message.at(-1)!.data },
                    ])
                } else if (entry.continue) {
                    const [summary, manual, automatic] = trace.map(step => JSON.parse(step.body as string).messages)
                    expect(summary[0].content, entry.id).toBe(`user: ${before.message[0].data}\nassistant: ${before.message[1].data}`)
                    const tail = before.message.at(-1)!.data
                    expect(manual[0], entry.id).toEqual({ role: 'system', content: expect.stringContaining('Synthetic summary A.') })
                    expect(manual.at(-1), entry.id).toEqual({ role: 'assistant', content: tail })
                    expect(automatic, entry.id).toEqual([
                        ...manual.slice(0, -1),
                        { role: 'assistant', content: tail + entry.steps[1].content },
                    ])
                    expect(trace[2].jsonMemory, entry.id).toEqual(memory(saved))
                }
                // Summaries the row stores before the send stay first; the send appends its own.
                const stored = before.hypaV3Data?.summaries.length ?? 0
                if (stored) expect(saved.hypaV3Data?.summaries.slice(0, stored), entry.id).toEqual(before.hypaV3Data!.summaries)
                // Several summaries cover one message each.
                const several = entry.summaryCount > 1
                expect(saved.hypaV3Data?.summaries.slice(stored).map(summary => summary.text), entry.id)
                    .toEqual(several ? entry.steps.slice(0, entry.summaryCount).map(step => step.content)
                        : entry.summaryCount ? ['Synthetic summary A.'] : [])
                expect(saved.lastMemory, entry.id).toBe(before.lastMemory)
                expect(saved.hypaV3Data?.summaries.slice(stored).map(summary => summary.chatMemos), entry.id)
                    .toEqual(several ? entry.summaryMemos!.map(memo => [memo])
                        : entry.summaryCount ? [entry.summaryMemos ?? ['memory-message-1', 'memory-message-2']] : [])
                if (main) expect(main.jsonMemory, entry.id).toEqual(memory(saved))
            } else {
                // Hanurai and HypaV2 leave `lastMemory` alone; Hanurai stores nothing in the conversation.
                expect(saved.lastMemory, entry.id).toBe(before.lastMemory)
                if (entry.mode === 'hanurai') expect(memory(saved), entry.id).toEqual(memory(before))
                else expect(saved.hypaV2Data?.mainChunks.map(chunk => chunk.text), entry.id)
                    .toEqual(entry.summaryCount ? ['Synthetic summary A.'] : [])
                if (main) expect(main.jsonMemory, entry.id).toEqual(memory(saved))
            }
            results.push(observation)
        } catch (error) {
            observation.failure = failure(error)
            failures.push({ id: entry.id, error: failure(error) })
        } finally {
            clearTimeout(timer)
            controller.abort()
            fetchHandler = undefined
            observation.violations = [...violations]
            if (diagnostics) appendFileSync(diagnostics, JSON.stringify({ ...observation, consoleErrors }) + '\n')
            restoreClock.mockRestore()
            restoreRandom.mockRestore()
            restoreError.mockRestore()
            if (entry.plugin) await unloadSyntheticPlugin()
            if (previousSettings) updateDeviceSettings({
                generationHistoryLimitEnabled: previousSettings.generationHistoryLimitEnabled,
                generationHistoryLimitMultiplier: previousSettings.generationHistoryLimitMultiplier,
            })
        }
    }
    expect(outside).toEqual([])
    expect(failures).toEqual([])
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources: [
        'src/ts/process/index.svelte.ts',
        ...(feature === 'memory' ? [
            'src/ts/process/memory/supaMemory.ts', 'src/ts/process/memory/hypav3.ts',
            'src/ts/process/memory/hypamemoryv2.ts', 'src/ts/process/memory/hypaCacheKey.ts',
            'src/ts/process/transformers.ts', 'src/ts/runtimePerformanceProfile.ts',
            'src/ts/storage/deviceSettings.ts', 'src/ts/process/historyWindowIndex.ts',
            'src/ts/process/historyWindowGeneration.ts', 'src/ts/process/historyWindowSelection.ts',
            'src/ts/process/generationResponseApplication.ts', 'src/ts/process/generationConversationOperation.ts',
            'src/ts/process/memory/hypav2.ts', 'src/ts/process/memory/hanuraiMemory.ts',
        ] : [
            'src/ts/process/embedding/addinfo.ts', 'src/ts/storage/deviceSettings.ts',
            'src/ts/process/historyWindowGeneration.ts', 'src/ts/process/historyWindowSelection.ts',
        ]),
        'src/ts/process/memory/hypamemory.ts',
        'src/ts/storage/hypaEmbeddingCache.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/cbs.ts',
        'src/ts/process/request/request.ts', 'src/ts/process/generationState.ts', 'src/ts/tokenizer.ts',
        'src/ts/storage/database.svelte.ts', 'src/ts/storage/effectiveIdentityState.ts',
        'src/ts/storage/persistentDataRuntime.svelte.ts', 'src/ts/model/modellist.ts',
        'src/ts/plugins/apiV3/v3.svelte.ts', 'src/ts/plugins/plugins.svelte.ts',
        'benchmarks/generation-send/pluginOracleSupport.ts', 'benchmarks/generation-send/ollama-memory-send.oracle.test.ts',
    ] })).toMatch(/written|matched/)
    if (feature !== 'memory') return
    const references = results as LocalReference[]
    const reference = references.find(entry => entry.id === 'supa-summary-success')!
    const supa = { entry: set.cases.find(entry => entry.id === reference.id)!, reference }
    for (const id of ['hypav3-remote-similarity-picks-middle', 'hypav3-remote-similarity-picks-middle-greeting', 'hypav3-experimental-remote-ranked']) {
        const ranked = references.find(entry => entry.id === id)!
        await checkVoyageV3(base, set.cases.find(entry => entry.id === id)!, ranked, handler => { fetchHandler = handler })
    }
    for (const id of ['hypav2-remote-embedding', 'legacy-hypa-ranked-stored-resume', 'hanurai-remote-embedding']) {
        const reference = references.find(entry => entry.id === id)!
        await checkLocalInference(base, set.cases.find(entry => entry.id === id)!, reference, handler => { fetchHandler = handler }, supa)
    }
    fetchHandler = undefined
    expect(outside).toEqual([])
}, 120000)
