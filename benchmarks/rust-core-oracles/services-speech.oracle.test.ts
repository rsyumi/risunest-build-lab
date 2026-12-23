import { afterAll, afterEach, beforeAll, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { Worker } from 'node:worker_threads'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import type { character, Database } from '../../src/ts/storage/database.svelte'
import type { BlobStore } from '../../src/ts/storage/blobStore'

// No UI is mounted, so application startup effects stay suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// Speech runs as it does in the Tauri app. `fetch` (the WebView), the HTTP plugin's `fetch` (native), the blob store
// behind `loadAsset` and Web Audio are the boundaries; any other command a run invokes is recorded, and the alert is
// recorded instead of shown.
const tape = vi.hoisted(() => ({ alerts: [] as string[], invokes: [] as string[], assets: {} as Record<string, string>, reads: [] as string[] }))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
// The recorded engine is the TypeScript one, so nothing goes to the app core.
vi.mock('../../src/ts/translator/nativeTranslation', async (original) => ({
    ...await original<typeof import('../../src/ts/translator/nativeTranslation')>(), nativeTranslationRoute: () => false,
}))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../../src/ts/globalApi.testSupport')).tauriHttpModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../../src/ts/globalApi.testSupport')).webviewWindowModule())
vi.mock('@tauri-apps/api/core', async (original) => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    ...(await import('../../src/ts/globalApi.testSupport')).tauriCoreModule(),
    invoke: vi.fn(async (command: string) => { tape.invokes.push(command) }),
}))
vi.mock('../../src/ts/alert', async (original) => ({
    ...await original<typeof import('../../src/ts/alert')>(),
    alertError: (message: string | Error) => { tape.alerts.push(String(message)) },
}))
type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Reply = { status?: number; headers?: [string, string][]; json?: Json; text?: string; bytes?: string; throws?: string }
type SayCase = OracleCase & {
    text: string
    character: Record<string, Json>
    unset?: string[]
    db?: Record<string, Json>
    hook?: { text?: string; skip?: boolean }
    assets?: Record<string, string>
    decode?: 'fail'
    replies: Reply[]
    // See services-speech.cases.mjs.
    engine?: string
}
type VoiceCase = OracleCase & { list: 'elevenlabs' | 'voicevox' | 'novelai' | 'openai'; db?: Record<string, Json>; replies: Reply[]; engine?: string }
type SayFixture = { schema: number; userAgent: string; httpError: string; baseDb: Record<string, Json>; baseCharacter: Record<string, Json>; cases: SayCase[] }
type VoiceFixture = { schema: number; baseDb: Record<string, Json>; cases: VoiceCase[] }
type Sent = { transport: 'webview' | 'native'; method: string; url: string; headers: [string, string][]; body: string | null }
type CacheOp = ['get', string, string | null] | ['set', string, string]
// What playback received: the type the postprocessors saw, the bytes decoded, and the gain node's value when one was made.
type Played = { mime: string; audio: string | null; gain: number | null }
type SayResult = {
    hookText: string | null
    requests: Sent[]
    sleeps: (number | string)[]
    assets: string[]
    cache: CacheOp[]
    alerts: string[]
    playbacks: Played[]
}

const lane = 'services/speech'
const saySources = [
    'src/ts/process/tts.ts', 'src/ts/process/ttsShared.ts', 'src/ts/process/ttsHooks.ts', 'src/ts/translator/translator.ts',
    'src/ts/translator/webTranslator.ts', 'src/ts/globalApi.svelte.ts',
    'src/ts/network/providerDiagnostics.ts', 'src/ts/util/byteBudgetLru.ts', 'src/ts/util.ts',
    'src/ts/storage/accountAssetAccess.ts', 'src/ts/storage/platformBlobStore.ts',
]
const voiceSources = ['src/ts/process/tts.ts']

// The product installs the `buffer` package as the global `Buffer` (src/ts/polyfill.ts); Node's own `Buffer` hands out
// pooled memory and decodes text differently.
const PolyfillBuffer = (createRequire(import.meta.url)('buffer/index.js') as { Buffer: typeof Buffer }).Buffer
// The session cache's keys start with the JSON array of the settings a translation depends on.
const translationKey = (key: unknown): key is string => typeof key === 'string' && /^\[(true|false),/.test(key)
const realSetTimeout = globalThis.setTimeout
// The page the WebView resolves a relative `fetch` URL against.
const documentBase = 'http://tauri.localhost/'

// Node's own `Request` and `fetch`, which the happy-dom environment replaces, decide whether a request can be made, so
// a refused request throws what the platform throws. A request that can be made is answered from the case's replies
// and never fetched, except a `data:` URL: the platform reads it itself, so Node's data URL processor reads it too, and
// the case's reply must be what it gives.
const platformSource = `
const { parentPort } = require('node:worker_threads')
const readable = new Set(['ws:', 'wss:', 'blob:', 'file:', 'about:'])
parentPort.on('message', async ({ id, url, base, method, names, values }) => {
    try {
        const target = base === null ? url : new URL(url, base).href
        const request = new Request(target, { method, headers: names.map((name, index) => [name, values[index]]) })
        const protocol = new URL(target).protocol
        const sent = names.map(name => request.headers.get(name))
        if (protocol === 'data:') {
            let response
            try { response = await fetch(request) } catch { parentPort.postMessage({ id, harness: 'the data URL processor refuses ' + target }); return }
            const body = Buffer.from(await response.arrayBuffer()).toString('base64')
            parentPort.postMessage({ id, values: sent, data: { status: response.status, contentType: response.headers.get('content-type'), body } })
            return
        }
        if (protocol !== 'http:' && protocol !== 'https:') {
            if (readable.has(protocol)) { parentPort.postMessage({ id, harness: 'a case asks for a ' + protocol + ' URL' }); return }
            await fetch(request)
            parentPort.postMessage({ id, harness: 'fetch accepted ' + protocol })
            return
        }
        parentPort.postMessage({ id, values: sent })
    } catch (error) {
        parentPort.postMessage({ id, error: { name: error.name, message: error.message } })
    }
})
`
// What the data URL processor gives for a `data:` URL: the status, the content type and the body (base64).
type DataAnswer = { status: number; contentType: string; body: string }
type PlatformAnswer = { id: number; values?: string[]; data?: DataAnswer; error?: { name: string; message: string }; harness?: string }
let platform: Worker
const answers = new Map<number, (answer: PlatformAnswer) => void>()
let nextAnswer = 0

beforeAll(() => {
    platform = new Worker(platformSource, { eval: true })
    platform.on('message', (answer: PlatformAnswer) => {
        answers.get(answer.id)?.(answer)
        answers.delete(answer.id)
    })
})

afterAll(async () => {
    await platform.terminate()
})

afterEach(() => {
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

function plainHeaders(headers: unknown): Record<string, string> {
    if (headers === undefined) return {}
    if (typeof headers !== 'object' || headers === null || headers instanceof Headers || Array.isArray(headers)) throw new Error('Headers are not a plain object')
    return Object.fromEntries(Object.entries(headers as Record<string, unknown>).map(([name, value]) => [name, String(value)]))
}

const base64 = (bytes: Uint8Array) => btoa(Array.from(bytes, byte => String.fromCharCode(byte)).join(''))
const fromBase64 = (data: string) => Uint8Array.from(atob(data), character => character.charCodeAt(0))

// The network of one case: every request is checked as the platform checks it, recorded, and answered from the tape.
function network(replies: Reply[], requests: Sent[], harness: string[]) {
    const queue = structuredClone(replies)
    async function answer(transport: Sent['transport'], input: unknown, init: Record<string, unknown>, body: unknown) {
        const url = String(input)
        const method = init.method === undefined ? 'GET' : String(init.method)
        const headers = plainHeaders(init.headers)
        const names = Object.keys(headers)
        const verdict = await new Promise<PlatformAnswer>(resolve => {
            const id = nextAnswer++
            answers.set(id, resolve)
            platform.postMessage({ id, url, base: transport === 'webview' ? documentBase : null, method, names, values: names.map(name => headers[name]) })
        })
        if (verdict.harness !== undefined || (verdict.error !== undefined && verdict.error.name !== 'TypeError')) {
            harness.push(verdict.harness ?? `${verdict.error!.name}: ${verdict.error!.message}`)
            throw new Error('Harness failure')
        }
        if (verdict.error !== undefined) throw new TypeError(verdict.error.message)
        requests.push({ transport, method, url, headers: names.map((name, index) => [name, verdict.values![index]]), body: typeof body === 'string' ? body : null })
        const next = queue.shift()
        if (next === undefined) {
            harness.push('a request found no scripted reply')
            throw new Error('No scripted reply')
        }
        const bytes = next.bytes !== undefined ? fromBase64(next.bytes) : new TextEncoder().encode(next.text !== undefined ? next.text : JSON.stringify(next.json ?? null))
        if (verdict.data !== undefined) {
            const headers = (next.headers ?? []).map(([name, value]) => [name.toLowerCase(), value])
            const typed = next.headers === undefined || JSON.stringify(headers) === JSON.stringify([['content-type', verdict.data.contentType]])
            if (next.throws !== undefined || (next.status ?? 200) !== verdict.data.status || base64(bytes) !== verdict.data.body || !typed) {
                harness.push(`the reply to ${url} is not what the data URL processor gives`)
                throw new Error('Harness failure')
            }
        }
        if (next.throws !== undefined) throw new TypeError(next.throws)
        const response = new Response(bytes, { status: next.status ?? 200, headers: next.headers ?? [] })
        if ([...response.headers.keys()].length !== (next.headers ?? []).length) harness.push('a response carries a header the case did not give')
        return response
    }
    return { answer, left: () => queue.length }
}

async function install(baseDb: Record<string, Json>, db: Record<string, Json> | undefined, replies: Reply[], harness: string[]) {
    // Every case starts on fresh modules: the translation cache and the TTS hooks live in them.
    vi.resetModules()
    const database = await import('../../src/ts/storage/database.svelte')
    const http = await import('@tauri-apps/plugin-http')
    const blobs = await import('../../src/ts/storage/platformBlobStore')
    database.setDatabaseLite(database.normalizeDatabaseDefaults({
        ...baseDb, ...db, characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database))
    // The stored assets: `loadAsset` reads only `read`, and throws `Missing asset: <id>` itself for an id the store
    // does not hold.
    const assets = {
        async read(key: string) {
            tape.reads.push(key)
            const data = tape.assets[key]
            return data === undefined ? null : fromBase64(data)
        },
    }
    blobs.configureActiveBlobStore({} as never, assets as unknown as BlobStore, { alreadyGuarded: true })
    const requests: Sent[] = []
    const net = network(replies, requests, harness)
    vi.stubGlobal('fetch', async (input: unknown, init: Record<string, unknown> = {}) => net.answer('webview', input, init, init.body))
    vi.mocked(http.fetch).mockImplementation(async (input: unknown, init?: unknown) => {
        const options = (init ?? {}) as Record<string, unknown>
        return net.answer('native', input, options, options.dataText ?? options.body)
    })
    vi.stubGlobal('Buffer', PolyfillBuffer)
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.spyOn(console, 'log').mockImplementation(() => {})
    tape.alerts.length = 0
    tape.invokes.length = 0
    tape.reads.length = 0
    return { requests, left: net.left }
}

// The part of the last alert the TypeScript code writes must match the annotation; the rest is an engine error.
function checkEngine(id: string, engine: string | undefined, message: string | undefined) {
    if (engine === undefined) return
    if (message === undefined) throw new Error(`${id}: an engine case raised nothing`)
    if (!message.startsWith(engine) || !/^[A-Za-z]*Error: /.test(message.slice(engine.length))) {
        throw new Error(`${id}: ${JSON.stringify(message)} does not end in an engine error after ${JSON.stringify(engine)}`)
    }
}

async function observeSay(fixture: SayFixture, entry: SayCase): Promise<SayResult> {
    const harness: string[] = []
    const { requests, left } = await install(fixture.baseDb, entry.db, entry.replies, harness)
    const lru = await import('../../src/ts/util/byteBudgetLru')
    const hooks = await import('../../src/ts/process/ttsHooks')
    const tts = await import('../../src/ts/process/tts')
    const { language } = await import('../../src/lang')
    if (language.errors.httpError !== fixture.httpError) throw new Error(`httpError reads ${JSON.stringify(language.errors.httpError)}`)
    const result: SayResult = { hookText: null, requests, sleeps: [], assets: [], cache: [], alerts: [], playbacks: [] }
    tape.assets = entry.assets ?? {}

    const proto = lru.ByteBudgetLru.prototype as unknown as { get(key: unknown): unknown; set(key: unknown, value: unknown): unknown }
    const get = proto.get
    const set = proto.set
    proto.get = function (key) {
        const value = get.call(this, key)
        if (translationKey(key)) result.cache.push(['get', key, value === undefined ? null : String(value)])
        return value
    }
    proto.set = function (key, value) {
        if (translationKey(key)) result.cache.push(['set', key, String(value)])
        return set.call(this, key, value)
    }

    let hooked = 0
    hooks.registerTTSPreprocessor(context => {
        hooked += 1
        result.hookText = context.text
        return entry.hook
    })
    hooks.registerTTSPostprocessor(context => {
        result.playbacks.push({ mime: context.mimeType, audio: null, gain: null })
    })
    const played = () => {
        const last = result.playbacks.at(-1)
        if (last === undefined) throw new Error('Playback without a postprocessor call')
        return last
    }
    class RecordingAudioContext {
        destination = {}
        async decodeAudioData(buffer: ArrayBuffer) {
            const last = played()
            if (last.audio !== null) harness.push('audio was decoded twice')
            last.audio = base64(new Uint8Array(buffer))
            if (entry.decode === 'fail') throw new DOMException('Unable to decode audio data', 'EncodingError')
            return { duration: 1 }
        }
        createBufferSource() { return { buffer: null, connect() {}, start() {} } }
        createGain() {
            return {
                gain: { set value(value: unknown) { played().gain = Number(value) } },
                connect() {},
            }
        }
    }
    vi.stubGlobal('AudioContext', RecordingAudioContext)
    // A wait resolves at once and is recorded; the native idle timer of a plugin request is not a wait.
    vi.stubGlobal('setTimeout', (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        if (ms === 600_000) return realSetTimeout(callback, ms, ...args)
        result.sleeps.push(typeof ms === 'number' && Number.isFinite(ms) ? ms : String(ms))
        return realSetTimeout(callback, 0, ...args)
    })
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(fixture.userAgent)

    const character = { ...fixture.baseCharacter, ...entry.character } as Record<string, Json>
    for (const field of entry.unset ?? []) delete character[field]
    try {
        if (globalThis.Buffer !== PolyfillBuffer) harness.push('the Buffer polyfill is not installed')
        await tts.sayTTS(character as unknown as character, entry.text)
    } catch (error) {
        harness.push(`sayTTS threw ${String(error)}`)
    } finally {
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
        proto.get = get
        proto.set = set
    }
    result.alerts = [...tape.alerts]
    result.assets = [...tape.reads]
    if (hooked > 1) harness.push('the preprocessor ran more than once')
    if (tape.invokes.length !== 0) harness.push(`the run invoked ${tape.invokes.join(', ')}`)
    if (result.playbacks.some(playback => playback.audio === null)) harness.push('a postprocessed audio was not decoded')
    if (harness.length !== 0) throw new Error(`${entry.id}: ${harness.join('; ')}`)
    if (left() !== 0) throw new Error(`${entry.id}: ${left()} scripted replies were not requested`)
    checkEngine(entry.id, entry.engine, result.alerts.at(-1))
    return result
}

// `undefined` survives JSON as `{ "$undefined": true }`.
function encode(value: unknown): unknown {
    if (value === undefined) return { $undefined: true }
    if (Array.isArray(value)) return value.map(encode)
    if (typeof value === 'object' && value !== null) return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, encode(item)]))
    return value
}

async function observeVoices(fixture: VoiceFixture, entry: VoiceCase) {
    const harness: string[] = []
    const { requests, left } = await install(fixture.baseDb, entry.db, entry.replies, harness)
    const tts = await import('../../src/ts/process/tts')
    let outcome: { returned: unknown } | { thrown: string }
    try {
        const lists = {
            elevenlabs: () => tts.getElevenTTSVoices(),
            voicevox: () => tts.getVOICEVOXVoices(),
            novelai: async () => tts.getNovelAIVoices(),
            openai: async () => tts.oaiVoices,
        }
        outcome = { returned: encode(await lists[entry.list]()) }
    } catch (error) {
        outcome = { thrown: String(error) }
    } finally {
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
    }
    if (tape.invokes.length !== 0) harness.push(`the run invoked ${tape.invokes.join(', ')}`)
    if (harness.length !== 0) throw new Error(`${entry.id}: ${harness.join('; ')}`)
    if (left() !== 0) throw new Error(`${entry.id}: ${left()} scripted replies were not requested`)
    checkEngine(entry.id, entry.engine, 'thrown' in outcome ? outcome.thrown : undefined)
    return { requests, outcome }
}

describe('Speech requests and responses', () => {
    it('matches the committed sayTTS runs', { timeout: 600_000 }, async () => {
        const set = readOracleCases<SayCase>(lane, 'say')
        const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as SayFixture
        const results: unknown[] = []
        for (const entry of set.cases) results.push(await observeSay(fixture, entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: saySources })
    })

    it('matches the committed voice lists', { timeout: 600_000 }, async () => {
        const set = readOracleCases<VoiceCase>(lane, 'voices')
        const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as VoiceFixture
        const results: unknown[] = []
        for (const entry of set.cases) results.push(await observeVoices(fixture, entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: voiceSources })
    })
})
