import { afterEach, expect, it, vi } from 'vitest'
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
import { resetScriptCache } from '../../src/ts/process/scripts'
import { tokenize } from '../../src/ts/tokenizer'
import { safeStructuredClone } from '../../src/ts/safeStructuredClone'
import { hypaCacheKeys, hypaEmbeddingIdentity } from '../../src/ts/process/memory/hypaCacheKey'
import { getHypaEmbeddingCache } from '../../src/ts/storage/hypaEmbeddingCache'
import localforage from 'localforage'
import { luaAssetResponse } from './happyDomLuaRuntime'
import { recordSubrequestPlugin, unloadSyntheticPlugin, type SubrequestPlugin } from './pluginOracleSupport'

type RecordValue = Record<string, unknown>
// `summary` and `main` go to the hosted Ollama model; `completions` and `embedding` are `globalFetch` calls, answered with
// `reply` or `vectors`. `abort` is the user's stop while that request is in flight.
type Step = { phase: 'summary' | 'main' | 'completions' | 'embedding'; content?: string; status?: number; error?: string;
    url?: string; reply?: unknown; vectors?: number[][]; abort?: boolean }
// `nativeDecline` is the refusal the native route's memory admission applies to the row, or null when it sends natively.
type Entry = { id: string; mode: 'supa' | 'hypav3' | 'hypav2' | 'hanurai'; nativeDecline: string | null; root?: RecordValue; preset?: RecordValue;
    conversation?: RecordValue; steps: Step[]; expected: 'success' | 'main-failure' | 'memory-failure' | 'aborted'; summaryCount: number;
    summaryMemos?: string[]; alert?: string; consoleError?: string; plugin?: SubrequestPlugin }
type Base = { root: RecordValue; preset: RecordValue; character: RecordValue; conversation: RecordValue; messages: unknown[]; randomSeed: number }
const set = readOracleCases<Entry>('memory', 'send')
const base = (JSON.parse(readFileSync(set.casesPath, 'utf8')) as { base: Base }).base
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
function databaseFor(entry: Entry): Database {
    return structuredClone({ ...base.root, ...entry.root, botPresets: [{ ...base.preset, ...entry.preset }],
        characters: [{ ...base.character, chats: [{ ...base.conversation, ...entry.conversation, message: base.messages }] }] }) as unknown as Database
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
async function activate(entry: Entry, retainEmbeddings = false) {
    if (!retainEmbeddings) await vectorStore.clear()
    const store = getPersistentDataStore()
    const database = normalizeDatabaseDefaults(databaseFor(entry))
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

interface LocalEmbeddingReference {
    id: string
    trace: { phase: Step['phase']; body: string }[]
    afterReloadStored: ReturnType<typeof memory>
}

// The transformer keeps one extractor alive across both profiles.
const extract = vi.fn<(texts: string[]) => Promise<{ data: Float32Array }>>()

async function checkLocalMiniLM(
    base: Base, remote: Entry,
    reference: LocalEmbeddingReference,
    serve: (handler: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>) => void,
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
    inference.pipeline.mockImplementation(async (task: string, model: string, options: unknown) => {
        expect(task).toBe('feature-extraction')
        expect(model).toBe('Xenova/all-MiniLM-L6-v2')
        expect(options).toMatchObject({ device: 'wasm' })
        return (texts: string[], opts: unknown) => {
            expect(opts).toEqual({ pooling: 'mean', normalize: true })
            return extract(texts)
        }
    })
    vi.stubGlobal('caches', { open: async () => ({}) })

    for (const scenario of ['success', 'stop', 'warm', 'query failure', 'stopped query failure'] as const) {
        const id = `${remote.id}-local-${scenario}`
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
            const runtime = await activate({ ...remote, root, id }, scenario === 'warm')
            alerts.errors.length = 0
            expect(getDatabase().hypaModel).toBe('MiniLM')
            const before = (await store.readConversation('character', 'conversation'))!.value
            serve(async (input, init) => {
                const step = hosted[requests.length]
                if (!step || String(input) !== hostedEndpoint || init?.method !== 'POST' || typeof init.body !== 'string') {
                    throw new Error(`${id}: unexpected provider request`)
                }
                expect(init.body, step.phase).toBe(step.body)
                requests.push(step.phase)
                return Response.json({ model: 'synthetic-memory-model', done: true,
                    message: { role: 'assistant', content: remote.steps.find(value => value.phase === step.phase)!.content } })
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
            expect(requests, id).toEqual(completed ? ['summary', 'main'] : summarySent ? ['summary'] : [])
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
                expect(Array.from(row?.vector ?? []), id).toEqual(vectors[0][index])
            }
        } finally {
            controller.abort()
            clock.mockRestore()
            random.mockRestore()
        }
    }
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

it('captures memory Send requests and persisted memory through real closed boundaries', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    const diagnostics = process.env.RISUNEST_MEMORY_SEND_DIAGNOSTICS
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
        try {
            const runtime = await activate(entry)
            alerts.errors.length = 0
            expect(getDatabase().aiModel).toBe('ollama-hosted')
            expect(getDatabase().subModel).toBe(entry.preset?.subModel ?? 'ollama-hosted')
            expect(getDatabase().characters[0].supaMemory).toBe(true)
            expect(getDatabase().characters[0].triggerscript).toEqual([])
            expect(getDatabase().modules).toEqual([])
            expect(getDatabase().enabledModules).toEqual([])
            for (const hooks of [pluginV2.replacerbeforeRequest, pluginV2.replacerafterRequest, pluginV2.chatOutput]) expect(hooks.size).toBe(0)
            if (entry.plugin) observation.pluginTape = await recordSubrequestPlugin(entry.plugin)
            // The send reads the row's settings, so a decline row's setting survives normalization and the preset mirror.
            expect(getDatabase(), entry.id).toMatchObject({ ...entry.root, ...entry.preset })
            const before = (await store.readConversation('character', 'conversation'))!.value
            observation.before = memory(before)
            // These are the actual hosted model's cl100k counts, never stand-in policy counts.
            observation.historyTextTokens = await Promise.all(before.message.map(async message => ({ id: message.chatId, count: await tokenize(message.data) })))
            let position = 0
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
            const pending = sendChat({ historyLimit: false, signal: controller.signal }, reservation!).finally(() => reservation!.release())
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
                inputTokens: saved.message.at(-1)?.generationInfo?.inputTokens,
                outputTokens: saved.message.at(-1)?.generationInfo?.outputTokens,
            } : null
            await reload(`memory-send-${entry.id}-after-reload`)
            observation.afterReload = memory(getDatabase().characters[0].chats[0])
            observation.afterReloadStored = memory((await store.readConversation('character', 'conversation'))!.value)
            // What the send left in the device embedding cache, for the rows that embed.
            if (entry.steps.some(step => step.phase === 'embedding')) observation.embeddingCache = (await vectorStore.keys()).sort()
            expect(violations, entry.id).toEqual([])
            expect(position, entry.id).toBe(entry.steps.length)
            expect(saved.message.slice(0, before.message.length), entry.id).toEqual(before.message)
            expect(saved.message, entry.id).toHaveLength(before.message.length + Number(entry.expected === 'success'))
            expect((saved as unknown as RecordValue).futureConversation, entry.id).toEqual((before as unknown as RecordValue).futureConversation)
            expect(observation.afterReload, entry.id).toEqual(observation.afterFlush)
            expect(observation.afterReloadStored, entry.id).toEqual(observation.afterFlush)
            const main = trace.find(step => step.phase === 'main')
            if (entry.expected === 'success') {
                expect(outcome, entry.id).toEqual({ kind: 'returned', value: true })
                expect(saved.message.at(-1)?.data, entry.id).toBe('Synthetic final response.')
                expect(alerts.errors, entry.id).toEqual([])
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
            if (entry.mode === 'supa') {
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
                // Summaries the row stores before the send stay first; the send appends its own.
                const stored = before.hypaV3Data?.summaries.length ?? 0
                expect(saved.hypaV3Data?.summaries.slice(stored).map(summary => summary.text), entry.id)
                    .toEqual(entry.summaryCount ? ['Synthetic summary A.'] : [])
                expect(saved.lastMemory, entry.id).toBe(before.lastMemory)
                expect(saved.hypaV3Data?.summaries.slice(stored).map(summary => summary.chatMemos), entry.id)
                    .toEqual(entry.summaryCount ? [entry.summaryMemos ?? ['memory-message-1', 'memory-message-2']] : [])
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
        }
    }
    expect(outside).toEqual([])
    expect(failures).toEqual([])
    expect(settleOracle(set, results, { generator: import.meta.url, tsSources: [
        'src/ts/process/index.svelte.ts', 'src/ts/process/memory/supaMemory.ts', 'src/ts/process/memory/hypav3.ts',
        'src/ts/process/memory/hypav2.ts', 'src/ts/process/memory/hanuraiMemory.ts', 'src/ts/process/memory/hypamemory.ts',
        'src/ts/storage/hypaEmbeddingCache.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/cbs.ts',
        'src/ts/process/request/request.ts', 'src/ts/process/generationState.ts', 'src/ts/tokenizer.ts',
        'src/ts/storage/database.svelte.ts', 'src/ts/storage/effectiveIdentityState.ts',
        'src/ts/storage/persistentDataRuntime.svelte.ts', 'src/ts/model/modellist.ts',
        'src/ts/plugins/apiV3/v3.svelte.ts', 'src/ts/plugins/plugins.svelte.ts',
        'benchmarks/generation-send/pluginOracleSupport.ts', 'benchmarks/generation-send/ollama-memory-send.oracle.test.ts',
    ] })).toMatch(/written|matched/)
    for (const id of ['hypav2-remote-embedding', 'legacy-hypa-ranked-stored-resume']) {
        const reference = (results as LocalEmbeddingReference[]).find(entry => entry.id === id)!
        await checkLocalMiniLM(base, set.cases.find(entry => entry.id === id)!, reference, handler => { fetchHandler = handler })
    }
    fetchHandler = undefined
    expect(outside).toEqual([])
}, 120000)
