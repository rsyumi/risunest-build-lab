import { afterAll, afterEach, expect, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { setImmediate as immediate } from 'node:timers/promises'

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
vi.mock('@mlc-ai/web-tokenizers', async (original) => {
    await original()
    return { ...(globalThis as { tokenizers?: object }).tokenizers }
})

import { prebuiltPresets } from '../../src/ts/process/templates/templates'
import { appendCurrentConversationMessage } from '../../src/ts/conversationMutations'
import { encodeCounts, encodeWithTokenizer } from '../../src/ts/tokenizer'
import { getDatabase } from '../../src/ts/storage/database.svelte'
import { sendChat } from '../../src/ts/process/index.svelte'
import { generationCancellation, reserveGeneration, isGenerationReserved } from '../../src/ts/process/generationState'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { startAnthropicFixture, MESSAGES_PATH, BATCH_PATH } from '../../tests/native/anthropicFixture.mjs'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, expectEffective, installCase, observeAlerts, observeFetch, outputObservation, readBase, secretPaths,
    startFixture, storedConversation, storedRecords, tsSources, withOrigins, withoutOrigins, writeFreshCapture,
    type Fixture, type Overrides, type RecordValue, type Reply,
} from './openaiOracleSupport'
import { recordBodyIntercepters } from './bodyIntercepterOracleSupport'

const API_ORIGIN = 'https://api.anthropic.com'
const CLOUD_ORIGIN = 'https://ollama.com'
const CHAT_PATH = '/v1/chat/completions'
const TOKENIZER_PATH = '/token/claude/claude.json'
const CLAUDE_KEY = 'synthetic-an3-key-claude'
const PROXY_KEY = 'synthetic-an3-key-proxy'
const OLLAMA_KEY = 'synthetic-an16-key-ollama-cloud'
const BEDROCK_HOST = 'bedrock-runtime.us-east-1.amazonaws.com'
const BEDROCK_KEY = 'synthetic-an15-id:synthetic-an15-secret:us-east-1'
const REDACTED = '<redacted>'

type Case = Overrides & {
    id: string
    credential?: 'missing' | 'null' | 'empty' | 'invalid'
    nowMs?: number
    failure?: boolean
    ollamaKey?: 'empty'
    shippedPreset?: boolean
    expectPath?: string
    replies?: Reply[]
    followUp?: string
    history?: { oldQuestion: string; oldReply: string; repetitions: number }
    attempts?: number
    overload?: boolean
    repeatReply?: boolean
    action?: 'stop-held'
    keepAliveTicks?: number
}

export const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

// A test file may record several sets: the startup effects stay active until its last test.
afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
})

afterEach(() => {
    vi.restoreAllMocks()
})

export async function installTokenizerAsset(root: string) {
    const original = globalThis.fetch
    const bytes = readFileSync(resolve(root, 'public/token/claude/claude.json'))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Start the real WASM on the WebView path. Its Node loader cannot use happy-dom's document URL.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(bytes).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    globalThis.fetch = (input, init) => input === TOKENIZER_PATH
        ? Promise.resolve(new Response(new Uint8Array(bytes))) : original(input, init)
    return () => { globalThis.fetch = original }
}

function scrub(value: string) {
    return value.replaceAll(CLAUDE_KEY, REDACTED).replaceAll(PROXY_KEY, REDACTED).replaceAll(OLLAMA_KEY, REDACTED)
}

function safeHeaders(headers: [string, unknown][]) {
    return headers.map(([name, value]) => {
        if (!['authorization', 'x-api-key', 'api-key', 'proxy-authorization'].includes(name.toLowerCase())) return [name, value]
        // A bare `Bearer` carries no key and stays visible.
        return [name, value === undefined ? { missing: true } : typeof value === 'string' && value.length && !/^Bearer\s*$/.test(value)
            ? REDACTED : value]
    })
}

function captureNetwork(fixture: Fixture, elapsed: () => number, bedrockPath?: string, batchReplies?: Reply[]) {
    let blocked = 0
    const exchange = observeFetch(url => {
        if (url === TOKENIZER_PATH) return null
        const parsed = new URL(url)
        if (bedrockPath && url === 'https://' + BEDROCK_HOST + bedrockPath) return fixture.origin + bedrockPath
        if (parsed.origin === API_ORIGIN && !parsed.search && (parsed.pathname === MESSAGES_PATH
            || batchReplies?.some(reply => reply.path === parsed.pathname))) {
            return fixture.origin + parsed.pathname
        }
        if (parsed.origin === CLOUD_ORIGIN && (parsed.pathname === MESSAGES_PATH || parsed.pathname === CHAT_PATH) && !parsed.search) {
            return fixture.origin + parsed.pathname
        }
        if (parsed.origin === fixture.origin) return url
        blocked++
        throw new Error('Unexpected request outside the owned Anthropic fixture')
    })
    const forward = globalThis.fetch
    const adapters: ('web-proxy-envelope' | 'plain-fetch')[] = []
    const requestDelays: number[] = []
    const batchBodies: (string | null)[] = []
    const signals: (AbortSignal | null | undefined)[] = []
    globalThis.fetch = (input, init) => {
        if (input === TOKENIZER_PATH) return forward(input, init)
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        signals.push(init?.signal)
        // fetchNative passes encoded bytes through both the plain and proxy adapters.
        if (batchReplies) {
            const body = init?.body
            batchBodies.push(ArrayBuffer.isView(body) ? new TextDecoder().decode(body) : typeof body === 'string' ? body : null)
        }
        const envelope = init?.headers as Record<string, string> | undefined
        if (envelope?.['risu-url'] && envelope['risu-header'] && new URL(url).pathname === '/proxy2') {
            const destination = decodeURIComponent(envelope['risu-url'])
            const headers = JSON.parse(decodeURIComponent(envelope['risu-header'])) as Record<string, string>
            adapters.push('web-proxy-envelope')
            requestDelays.push(elapsed())
            // Decode the real adapter's envelope at the test boundary. The observer still records the original
            // destination and only permits our owned loopback origin before forwarding.
            return forward(destination, { ...init, headers })
        }
        adapters.push('plain-fetch')
        requestDelays.push(elapsed())
        return forward(input, init)
    }
    return { ...exchange, adapters, requestDelays, signals, batchBodies, blocked: () => blocked }
}

function digest(text: string) {
    return { bytes: Buffer.byteLength(text), sha256: createHash('sha256').update(text).digest('hex') }
}

function defaultBody(text: string) {
    const body = JSON.parse(text) as { system: string; messages: { role: string }[]; [key: string]: unknown }
    const { system, messages, ...fields } = body
    expect(fields).toMatchObject({ model: 'claude-sonnet-4-6', max_tokens: 1000, stream: false, temperature: 1, top_k: 0, top_p: 1 })
    expect(fields).not.toHaveProperty('thinking')
    return { ...digest(text), fields, system: digest(system), roles: messages.map(message => message.role) }
}

function safeStored(database: Awaited<ReturnType<typeof storedRecords>>, shipped: boolean) {
    for (const record of [database.root, database.preset]) {
        for (const field of ['claudeAPIKey', 'proxyKey', 'ollamaApiKey']) {
            if (typeof record[field] === 'string' && record[field]) record[field] = REDACTED
        }
        if (shipped && record.promptTemplate) record.promptTemplate = digest(JSON.stringify(record.promptTemplate))
    }
    return database
}

function observeRetrySleeps(enabled: boolean) {
    const original = globalThis.setTimeout
    let sleeps = 0
    if (enabled) {
        globalThis.setTimeout = ((callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
            if (ms !== 1000) return original(callback, ms, ...args)
            sleeps++
            queueMicrotask(() => callback(...args))
            return 0
        }) as typeof globalThis.setTimeout
    }
    return { elapsed: () => sleeps * 1000, restore() { globalThis.setTimeout = original } }
}

const KEEP_ALIVE_INTERVAL_MS = 20_000

// Retrieval caching starts one 20-second interval on its first registration. The callback is captured instead of
// scheduled, so the test runs its ticks on a mocked clock.
function captureObserverInterval() {
    const original = globalThis.setInterval
    const interval: { tick?: () => void } = {}
    globalThis.setInterval = ((callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        if (ms !== KEEP_ALIVE_INTERVAL_MS) return original(callback, ms, ...args)
        if (interval.tick) throw new Error('Retrieval caching started a second interval')
        interval.tick = () => callback(...args)
        return 0
    }) as typeof globalThis.setInterval
    return { interval, restore() { globalThis.setInterval = original } }
}

// Runs the observer's ticks on a clock that starts when the Send ended, and records the keep-alive requests. Each
// request is answered and read before the next tick, so a repeat after a failed reply is counted with its tick.
async function driveKeepAlive(fixture: Fixture, interval: { tick?: () => void }, entry: Case, from: number) {
    const tick = interval.tick
    if (!tick) throw new Error(entry.id + ': retrieval caching did not start its interval')
    const received = fixture.requestCount
    const exchange = captureNetwork(fixture, () => 0)
    const forward = globalThis.fetch
    const settled: Promise<void>[] = []
    globalThis.fetch = (input, init) => {
        let done!: () => void
        settled.push(new Promise<void>(resolve => { done = resolve }))
        return forward(input, init).then(response => {
            for (const method of ['text', 'json', 'arrayBuffer'] as const) {
                const read = response[method].bind(response)
                Object.defineProperty(response, method, { configurable: true, value: () => read().finally(done) })
            }
            return response
        }, (error: unknown) => { done(); throw error })
    }
    const now = vi.spyOn(Date, 'now')
    const fires: { tick: number; requests: number }[] = []
    try {
        for (let index = 1; index <= entry.keepAliveTicks!; index++) {
            now.mockReturnValue(from + index * KEEP_ALIVE_INTERVAL_MS)
            const before = exchange.calls.length
            tick()
            await immediate()
            let awaited = 0
            while (awaited < settled.length) {
                while (awaited < settled.length) await settled[awaited++]
                await immediate()
            }
            if (exchange.calls.length > before) fires.push({ tick: index, requests: exchange.calls.length - before })
        }
    } finally {
        now.mockRestore()
        globalThis.fetch = forward
        exchange.restore()
    }
    expect(exchange.blocked(), entry.id).toBe(0)
    expect(fixture.requestCount, entry.id).toBe(received + exchange.calls.length)
    const configured = entry.preset?.aiModel === 'reverse_proxy' ? PROXY_KEY : CLAUDE_KEY
    const requests = exchange.calls.map((call, index) => {
        const wire = fixture.requests[received + index]
        expect(wire.path, entry.id).toBe(entry.expectPath ?? MESSAGES_PATH)
        expect(wire.text, entry.id).toBe(call.body)
        if (entry.preset?.aiModel === 'ollama-cloud') {
            expect(wire.headers['x-api-key'], entry.id).toBeUndefined()
            expect(wire.headers.authorization === 'Bearer ' + OLLAMA_KEY, entry.id + ' exact synthetic Ollama key').toBe(true)
        } else expect(wire.headers['x-api-key'] === configured, entry.id + ' exact synthetic key').toBe(true)
        const named = call.headers.map(([header]) => header.toLowerCase())
        return {
            url: call.url, adapter: exchange.adapters[index], method: call.method, headers: safeHeaders(call.headers), body: call.body,
            wire: { origin: wire.origin, path: wire.path, headers: safeHeaders(named.filter(header => wire.headers[header] !== undefined)
                .map(header => [header, wire.headers[header]])) },
        }
    })
    const first = requests[0]
    return { fires, tape: requests.every(request => JSON.stringify(request) === JSON.stringify(first)) ? [first] : requests }
}

function scripted(fixture: Fixture, entry: Case) {
    if (entry.repeatReply) fixture.setReply(entry.replies![0])
    else fixture.script(entry.replies ?? [])
}

function caseMessages(entry: Case) {
    if (!entry.history) return entry.messages
    const { oldQuestion, oldReply, repetitions } = entry.history
    return [
        { role: 'user', data: 'Old question marker. ' + oldQuestion.repeat(repetitions), chatId: 'message-a' },
        { role: 'char', data: 'Old reply marker. ' + oldReply.repeat(repetitions), chatId: 'message-b' },
        { role: 'user', data: 'Current question marker.', chatId: 'message-c' },
    ]
}

// Only the batch polling delay is driven. Store writes, fetch and the stream reader run on the real event loop.
function batchClock(entry: Case, initialCount: number) {
    const original = globalThis.setTimeout
    let wake: (() => void) | undefined
    globalThis.setTimeout = ((callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        if (ms !== 3000) return original(callback, ms, ...args)
        wake = () => callback(...args)
        return 0
    }) as typeof globalThis.setTimeout
    const stop = entry.id === 'batch-stop'
    const polls = entry.replies!.filter(reply => reply.method === 'GET' && !String(reply.path).endsWith('/results')).length
    const waits = polls + Number(stop || entry.id === 'batch-timeout')
    return {
        async drive() {
            for (let tick = 0; tick < waits; tick++) {
                // The stream starts before Send has attached its reader and appended the placeholder.
                const deadline = performance.now() + 5000
                const chat = () => getDatabase().characters[0].chats[0]
                while (!wake || (tick === 0 && !chat().isStreaming)) {
                    if (performance.now() > deadline) throw new Error(entry.id + ' did not reach batch wait ' + tick)
                    await immediate()
                }
                if (tick === 0) {
                    expect(chat().message, entry.id).toHaveLength(initialCount + 1)
                    expect(chat().message.at(-1), entry.id).toMatchObject({ role: 'char', data: '', time: entry.nowMs })
                }
                if (stop && tick === 1) {
                    const cancel = get(generationCancellation)
                    if (!cancel) throw new Error('Stop unavailable during batch polling')
                    cancel()
                }
                // TS keeps polling after Stop. End that background loop after witnessing one more poll.
                vi.setSystemTime(Date.now() + (tick === polls ? (24 * 60 + 11) * 60_000 : 3000))
                const resume = wake
                wake = undefined
                resume()
            }
        },
        restore() { globalThis.setTimeout = original },
    }
}

function batchBody(body: string | null, path: string, id: string) {
    if (!path.endsWith(BATCH_PATH)) return body
    const { requests } = JSON.parse(body!)
    expect(requests, id).toHaveLength(1)
    expect(requests[0].params, id).not.toHaveProperty('stream')
    const uuid = requests[0].custom_id
    expect(uuid, id).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
    return body!.replace(uuid, '{uuid}')
}

export async function recordAnthropicSend(name: 'send' | 'owner-response' | 'keepalive' | 'cloud-send' | 'bedrock-send' | 'batch-send') {
    for (const level of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})
    const storeSet = readOracleCases<Case>('native-generation/anthropic', name)
    const base = readBase(storeSet)
    const { fixture, dispose } = await startFixture(startAnthropicFixture)
    const bedrock = name === 'bedrock-send'
    const batch = name === 'batch-send'
    const observer = name === 'keepalive' ? captureObserverInterval() : undefined
    let restoreAsset: (() => void) | undefined
    const results: { database: { root?: RecordValue } }[] = []
    try {
        restoreAsset = await installTokenizerAsset(storeSet.root)
        if (bedrock || batch) vi.useFakeTimers({ toFake: ['Date'] })
        for (const entry of storeSet.cases) {
            fixture.reset()
            if (bedrock || batch) vi.setSystemTime(entry.nowMs!)
            scripted(fixture, entry)
            // The shipped preset goes through the same binding and reload as the synthetic presets.
            const profile = entry.shippedPreset
                ? { ...base, preset: { ...structuredClone(prebuiltPresets.OAI2), id: base.preset.id } }
                : base
            const input = databaseFor(withOrigins(profile, fixture), withOrigins({
                ...entry, messages: caseMessages(entry),
                root: { ...entry.root, ...(entry.credential === 'missing' ? {} : { claudeAPIKey: entry.credential === 'null' ? null
                    : entry.credential === 'empty' ? '' : entry.credential === 'invalid' ? 'invalid' : bedrock ? BEDROCK_KEY : CLAUDE_KEY }),
                ...(entry.preset?.aiModel === 'ollama-cloud' ? { ollamaApiKey: entry.ollamaKey === 'empty' ? '' : OLLAMA_KEY } : {}) },
                preset: { ...entry.preset, ...(entry.preset?.aiModel === 'reverse_proxy' ? { proxyKey: PROXY_KEY } : {}) },
            }, fixture))
            const runtime = await installCase(input, 'anthropic-' + entry.id, activateRoots)
            const effective = getDatabase()
            expect(effective.aiModel, entry.id).toBe(entry.preset?.aiModel ?? base.preset.aiModel)
            expect(Boolean(effective.useStreaming), entry.id).toBe(entry.root?.useStreaming === true)
            expectEffective(entry.id, entry, fixture)
            if (entry.shippedPreset) {
                expect(effective.maxContext, entry.id).toBe(16_000)
                expect(effective.promptTemplate, entry.id).toEqual(prebuiltPresets.OAI2.promptTemplate)
            }
            const database = safeStored(await storedRecords(), entry.shippedPreset === true)
            const before = (await storedConversation()).message
            const alerts = observeAlerts()
            const controller = new AbortController()
            const sleeps = observeRetrySleeps(entry.overload === true)
            const clock = batch ? batchClock(entry, before.length) : undefined
            const exchange = captureNetwork(fixture, sleeps.elapsed, bedrock ? entry.expectPath : undefined, batch ? entry.replies : undefined)
            const requestDelays = exchange.requestDelays
            const started = Date.now()
            let returned: boolean | undefined
            let thrown: string | null = null
            let ended: number
            let heldAfterStop: boolean | undefined
            let fetchSignalAfterStop: 'absent' | 'unaborted' | 'aborted' | undefined
            const outputs: unknown[] = []
            try {
                const send = async () => {
                    resetScriptCache()
                    const reservation = reserveGeneration(batch ? () => controller.abort() : undefined)
                    if (!reservation) throw new Error('Synthetic send could not reserve generation')
                    try {
                        return await sendChat({ historyLimit: false, signal: controller.signal }, reservation)
                    } finally {
                        reservation.release()
                    }
                }
                if (entry.action === 'stop-held') fixture.hold()
                const pending = send().catch((error: unknown) => {
                    thrown = error instanceof Error ? error.name + ': ' + error.message : String(error)
                    return undefined
                })
                if (entry.action === 'stop-held') {
                    await fixture.waitForRequests(1)
                    expect(fixture.heldCount, entry.id).toBe(1)
                    controller.abort()
                    const signal = exchange.signals[0]
                    fetchSignalAfterStop = signal == null ? 'absent' : signal.aborted ? 'aborted' : 'unaborted'
                    expect(fetchSignalAfterStop, entry.id).not.toBe('aborted')
                    await immediate()
                    heldAfterStop = fixture.heldCount === 1 && fixture.abortedCount === 0
                    fixture.release()
                }
                if (clock) await clock.drive()
                returned = await pending
                await runtime.flushPendingDataLocally('anthropic-' + entry.id + '-result')
                ended = Date.now()
                await alerts.drain()
                if (batch) {
                    const saved = await storedConversation()
                    for (const row of saved.message.slice(before.length)) outputs.push(outputObservation(row, started, ended))
                } else if (returned === true) outputs.push(outputObservation((await storedConversation()).message.at(-1), started, ended))
                if (entry.followUp) {
                    const lease = await runtime.acquireCompleteConversation('anthropic-oracle-follow-up')
                    try {
                        const character = getDatabase().characters[0]
                        appendCurrentConversationMessage(character, character.chats[0], lease.session,
                            { role: 'user', data: entry.followUp, chatId: 'follow-up' })
                        returned = await send()
                        await runtime.flushPendingDataLocally('anthropic-' + entry.id + '-follow-up')
                        ended = Date.now()
                        await alerts.drain()
                        expect(returned, entry.id).toBe(true)
                        outputs.push(outputObservation((await storedConversation()).message.at(-1), started, ended))
                    } finally {
                        lease.release()
                    }
                }
            } finally {
                clock?.restore()
                sleeps.restore()
                exchange.restore()
                alerts.unsubscribe()
            }
            expect(isGenerationReserved(), entry.id).toBe(false)
            const count = batch ? entry.replies!.length : entry.followUp ? 2 : entry.attempts ?? 1
            const outcome = scrub(JSON.stringify({ returned, thrown, alerts: alerts.shown, blocked: exchange.blocked(),
                observed: exchange.calls.length, preflights: fixture.preflights.length }))
            expect(fixture.requestCount, entry.id + ' ' + outcome).toBe(count)
            expect(exchange.calls, entry.id).toHaveLength(count)
            expect(exchange.blocked(), entry.id).toBe(0)
            if (bedrock && entry.credential === 'invalid') {
                expect(thrown, entry.id).toBe('Error: The key assigned to this request is invalid.')
                expect(alerts.shown, entry.id).toEqual([])
            } else if (bedrock && entry.failure) {
                expect(returned, entry.id).toBeFalsy()
                expect(alerts.shown, entry.id).toHaveLength(1)
            } else if (batch) {
                if (entry.id.startsWith('batch-create-')) {
                    expect(returned, entry.id).toBe(false)
                    expect(alerts.shown, entry.id).toHaveLength(1)
                } else {
                    expect(alerts.shown, entry.id).toEqual([])
                    if (entry.id === 'batch-stop') expect(returned, entry.id).toBe(false)
                    else if (['batch-succeeded', 'batch-proxy', 'batch-malformed', 'batch-canceled'].includes(entry.id)) {
                        expect(returned, entry.id).toBe(true)
                    } else expect(thrown, entry.id).toMatch(/^Error: .+/)
                }
            } else if (name !== 'owner-response') {
                expect(returned, entry.id).toBe(true)
                expect(alerts.shown, entry.id).toEqual([])
            }
            const savedChat = await storedConversation()
            const saved = savedChat.message
            const created = batch && !entry.id.startsWith('batch-create-')
            if (created) {
                expect(saved.at(-1)?.time, entry.id).toBe(started)
                expect(savedChat.isStreaming, entry.id).not.toBe(true)
            }
            if (returned === true || created) {
                expect(saved, entry.id).toHaveLength(before.length + (entry.followUp ? 3 : 1))
                expect(saved.slice(0, before.length), entry.id).toEqual(before)
            } else expect(saved, entry.id).toEqual(before)
            const requests = exchange.calls.map((call, index) => {
                const received = fixture.requests[index]
                const step = batch ? entry.replies![index] : undefined
                const path = step ? String(step.path) : entry.expectPath ?? MESSAGES_PATH
                const body = batch ? exchange.batchBodies[index] : call.body
                expect(received.path, entry.id).toBe(path)
                expect(received.origin, entry.id).toBe('primary')
                expect(received.method, entry.id).toBe(step?.method ?? 'POST')
                expect(received.text, entry.id).toBe(step?.method === 'GET' ? '' : body)
                expect(received.body.equals(Buffer.from(body ?? '')), entry.id).toBe(true)
                const actualKey = received.headers['x-api-key']
                const configured = entry.preset?.aiModel === 'reverse_proxy' ? PROXY_KEY : CLAUDE_KEY
                if (bedrock) {
                    expect(actualKey, entry.id).toBeUndefined()
                    expect(exchange.adapters[index], entry.id).toBe('plain-fetch')
                    const signed = new Headers(call.headers)
                    expect(signed.get('host'), entry.id).toBe(BEDROCK_HOST)
                    expect(signed.get('x-amz-content-sha256'), entry.id).toBe(digest(call.body!).sha256)
                    expect(signed.get('authorization'), entry.id).toBe(received.headers.authorization)
                    expect(received.headers.authorization, entry.id).toMatch(/^AWS4-HMAC-SHA256 Credential=synthetic-an15-id\//)
                } else if (entry.preset?.aiModel === 'ollama-cloud') {
                    expect(actualKey, entry.id).toBeUndefined()
                    const authorization = entry.ollamaKey === 'empty' ? 'Bearer' : 'Bearer ' + OLLAMA_KEY
                    expect(received.headers.authorization === authorization, entry.id + ' exact synthetic Ollama key').toBe(true)
                } else if (!entry.credential) expect(actualKey === configured, entry.id + ' exact synthetic key').toBe(true)
                const named = call.headers.map(([header]) => header.toLowerCase())
                return {
                    url: call.url, adapter: exchange.adapters[index], method: call.method, headers: bedrock ? call.headers : safeHeaders(call.headers),
                    body: batch ? batchBody(body, path, entry.id) : entry.shippedPreset ? defaultBody(call.body!) : call.body,
                    wire: { origin: received.origin, path: received.path, headers: safeHeaders(named.filter(header => received.headers[header] !== undefined)
                        // Fetch derives Host from the loopback URL. The signed host remains in call.headers.
                        .map(header => [header, header === 'host' && received.headers.host === new URL(fixture.origin).host
                            ? '{fixture-host}' : received.headers[header]])) },
                }
            })
            if (entry.overload) {
                expect(requestDelays, entry.id).toEqual(Array.from({ length: count }, (_, index) => index * 1000))
                expect(sleeps.elapsed(), entry.id).toBe(count * 1000)
            }
            if (entry.action === 'stop-held') expect(heldAfterStop, entry.id).toBe(true)
            let historyTokenizer: { claude: number[]; cl100k: number[] } | undefined
            if (entry.history) {
                expect(exchange.calls[0].body, entry.id).toContain('Current question marker.')
                expect(exchange.calls[0].body, entry.id).not.toContain('Old question marker.')
                expect(exchange.calls[0].body, entry.id).not.toContain('Old reply marker.')
                const messages = caseMessages(entry)!.slice(0, 2) as { data: string }[]
                const texts = messages.map(message => message.data)
                const claude = await encodeCounts(texts)
                const cl100k = await Promise.all(texts.map(async text => (await encodeWithTokenizer(text, 'tik')).length))
                expect(claude, entry.id).not.toEqual(cl100k)
                historyTokenizer = { claude, cl100k }
            }
            const first = requests[0]
            const requestTape = !batch && requests.length > 1 && requests.every(request => JSON.stringify(request) === JSON.stringify(first)) ? [first] : requests
            let keepAlive: Awaited<ReturnType<typeof driveKeepAlive>> | undefined
            if (entry.keepAliveTicks) {
                // The registration falls between these two reads, so the first tick that is 4.5 minutes after it is known.
                expect(ended! - started, entry.id).toBeLessThan(KEEP_ALIVE_INTERVAL_MS / 2)
                keepAlive = await driveKeepAlive(fixture, observer!.interval, entry, ended!)
            }
            results.push(withoutOrigins({
                database,
                requests: { count, tape: requestTape, aborted: fixture.abortedCount, ...(entry.overload
                    ? { arrivalsAfterWaitMs: requestDelays, terminalWaitMs: sleeps.elapsed() - requestDelays.at(-1)! } : {}),
                    ...(heldAfterStop === undefined ? {} : { heldAfterStop, fetchSignalAfterStop }) },
                alerts: alerts.shown.map(({ type, msg, submsg }) => {
                    const diagnostic = entry.id === 'http-500-non-json-plain-fetch'
                    if (diagnostic) expect(msg, entry.id).toContain('SyntaxError')
                    return { type, text: diagnostic ? 'JSON parse diagnostic' : scrub(msg), submsg: submsg === null ? null : scrub(submsg) }
                }),
                returned: returned ?? null, thrown: thrown === null ? null : scrub(thrown),
                ...(historyTokenizer ? { historyTokenizer } : {}),
                stored: { messageCount: saved.length, outputs,
                    ...(created ? { timeAtCreate: saved.at(-1)?.time === started } : {}),
                    ...(entry.history ? { lastMemory: savedChat.lastMemory ?? null } : {}) },
                ...(keepAlive ? { keepAlive } : {}),
            }, fixture))
        }
    } finally {
        if (bedrock || batch) vi.useRealTimers()
        observer?.restore()
        restoreAsset?.()
        await dispose()
    }
    for (const secret of [CLAUDE_KEY, PROXY_KEY, OLLAMA_KEY, BEDROCK_KEY.split(':')[1]]) expect(secretPaths(results, secret)).toEqual([])
    const compact = compactRoots(results)
    const variable = { send: 'RISUNEST_ANTHROPIC_SEND_ORACLE', 'owner-response': 'RISUNEST_ANTHROPIC_OWNER_RESPONSE_ORACLE',
        keepalive: 'RISUNEST_ANTHROPIC_KEEPALIVE_ORACLE', 'cloud-send': 'RISUNEST_ANTHROPIC_CLOUD_SEND_ORACLE',
        'bedrock-send': 'RISUNEST_ANTHROPIC_BEDROCK_SEND_ORACLE', 'batch-send': 'RISUNEST_ANTHROPIC_BATCH_SEND_ORACLE' }[name]
    writeFreshCapture(variable, { schema: storeSet.schema, cases: storeSet.cases.map((entry, index) => ({ id: entry.id, result: compact[index] })) })
    return settleOracle(storeSet, compact, {
        generator: 'benchmarks/generation-send/anthropic-' + (name === 'owner-response' ? 'owner-response-' : '') + 'oracle.test.ts',
        tsSources: [...tsSources.filter(source => name === 'cloud-send' || !source.includes('/openAI/')), 'src/ts/process/request/anthropic.ts',
            'src/ts/model/providers/anthropic.ts', 'src/ts/tokenizer.ts', 'src/ts/cbs.ts', 'src/ts/conversationMutations.ts',
            'src/ts/storage/persistentDataRuntime.svelte.ts', 'src/ts/process/templates/templates.ts',
            ...(name === 'keepalive' ? ['src/ts/observer.svelte.ts'] : []),
            ...(batch ? ['src/ts/process/streamingDisplayStream.ts', 'src/ts/process/generationState.ts', 'src/ts/util.ts'] : [])],
    })
}

export async function recordAnthropicBodyIntercepters() {
    const storeSet = readOracleCases<Case>('native-generation/anthropic', 'send')
    // Only the warmed WASM is kept: the family serves the tokenizer model itself.
    const restoreAsset = await installTokenizerAsset(storeSet.root)
    restoreAsset()
    const text = 'Synthetic intercepted reply 한글 🦊.'
    const ev = (value: unknown) => `data: ${JSON.stringify(value)}\n\n`
    return recordBodyIntercepters({
        set: 'anthropic', base: readBase(storeSet), key: CLAUDE_KEY, requestLabels: ['anthropic_http', 'anthropic_streaming'],
        url: () => API_ORIGIN + MESSAGES_PATH,
        overrides: streaming => ({
            root: { claudeAPIKey: CLAUDE_KEY, usePlainFetch: true, useStreaming: streaming, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off' },
            preset: { mainPrompt: 'Synthetic intercepted main 한글 🦊.', temperature: 37 },
        }),
        replies: {
            message: { status: 200, contentType: 'application/json', body: JSON.stringify({ id: 'msg_synthetic', type: 'message', role: 'assistant',
                model: 'claude-sonnet-4-6', content: [{ type: 'text', text }], stop_reason: 'end_turn', usage: { input_tokens: 9, output_tokens: 4 } }) },
            stream: { status: 200, contentType: 'text/event-stream', body: ev({ type: 'message_start', message: { id: 'msg_synthetic', role: 'assistant',
                content: [], usage: { input_tokens: 9 } } }) + ev({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })
                + ev({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } }) + ev({ type: 'content_block_stop', index: 0 })
                + ev({ type: 'message_stop' }) },
        },
        assets: { [TOKENIZER_PATH]: resolve(storeSet.root, 'public/token/claude/claude.json') },
        activateRoots, generator: 'benchmarks/generation-send/anthropic-oracle.test.ts',
        tsSources: ['src/ts/process/request/anthropic.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })
}
