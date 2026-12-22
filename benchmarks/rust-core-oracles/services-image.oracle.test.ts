import { afterAll, afterEach, beforeAll, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { Worker } from 'node:worker_threads'
import { Buffer as AppBuffer } from 'buffer'
import { get } from 'svelte/store'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import type { Database, character } from '../../src/ts/storage/database.svelte'

// No UI is mounted, so application startup effects stay suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// `generateAIImage` runs as it does in the Tauri app. `fetch` (the WebView) and the HTTP plugin's `fetch` (native) are
// the network boundaries; any other command a run invokes is recorded, the alert is recorded instead of shown, and the
// inlay writer is recorded so that a run which writes one fails the oracle.
const tape = vi.hoisted(() => ({ alerts: [] as unknown[], invokes: [] as string[], inlayWrites: 0 }))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
// The recorded engine is the TypeScript one, so nothing goes to the app core.
vi.mock('../../src/ts/process/nativeImage', async (original) => ({
    ...await original<typeof import('../../src/ts/process/nativeImage')>(), nativeImageRoute: () => false,
}))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../../src/ts/globalApi.testSupport')).tauriHttpModule())
vi.mock('@tauri-apps/plugin-fs', async () => (await import('../../src/ts/globalApi.testSupport')).tauriFsModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../../src/ts/globalApi.testSupport')).webviewWindowModule())
vi.mock('@tauri-apps/api/core', async (original) => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    ...(await import('../../src/ts/globalApi.testSupport')).tauriCoreModule(),
    invoke: vi.fn(async (command: string) => { tape.invokes.push(command) }),
}))
vi.mock('../../src/ts/alert', async (original) => ({
    ...await original<typeof import('../../src/ts/alert')>(),
    alertError: (message: unknown) => { tape.alerts.push(message) },
}))
vi.mock('../../src/ts/process/files/inlays', async (original) => ({
    ...await original<typeof import('../../src/ts/process/files/inlays')>(),
    writeInlayImage: async () => { tape.inlayWrites++; return 'inlay-id' },
}))
// NovelAI draws its seeds from `Math.random` through lodash, which keeps the function it finds when it loads, so the
// case's tape replaces `Math.random` before anything is imported and answers only while a NovelAI case or a polling
// case (ComfyUI draws its seeds from `Math.random` directly) runs.
const randomTape = vi.hoisted(() => {
    const state = { active: false, values: [] as number[], draws: 0, overrun: false }
    const random = Math.random
    Math.random = () => {
        if (!state.active) return random()
        const value = state.values[state.draws++]
        if (value === undefined) { state.overrun = true; return 0 }
        return value
    }
    return state
})

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Reply = { status?: number; json?: Json; text?: string; base64?: string; headers?: Record<string, string>; throws?: string; rejects?: string; elapse?: number }
type Call = { prompt: string; neg: string; returnSdData: string }
type Case = OracleCase & { db: Record<string, Json>; unset?: string[]; call: Call; replies: Reply[]; engine?: string } & NovelaiCase & Polling
// NovelAI's inputs beyond the database: `Math.random`'s values, `options`, the character (its `image` left out when
// the key is absent), the bytes `readImage` returns for a path (base64; a path not listed throws), and the PNG the
// canvas encodes (base64; null for no blob).
type NovelaiCase = {
    random?: number[]; options?: { orientation?: 'landscape' | 'portrait' }; character?: { image?: string }
    assets?: Record<string, string>; canvas?: string | null
}
// The polling sets' inputs beyond `random` and `character`: what the file plugin's `readFile` gives `readImage`
// (bytes, nothing, or a thrown string), `localStorage.fallbackRisuToken`, and the nightly account server.
type Asset = { base64?: string; missing?: true; throws?: string }
type Polling = { asset?: Asset; fallbackToken?: string; hub?: 'nightly' }
type Fixture = { schema: number; now: number; boundaryTape: number[]; baseDb: Record<string, Json>; cases: Case[] }
type Sent = { transport: 'webview' | 'native'; method: string; url: string; headers: [string, string][]; body: string | null }
type Alert = { message: string } | { error: string }
type Result = {
    // The database fields the run read, after the startup normalization.
    db: Record<string, Json>
    requests: Sent[]
    // `pending` where the call never settles.
    outcome: { resolved: string | false } | { rejected: string } | { pending: true }
    alerts: Alert[]
    // `CharEmotion[chaId]` after the run, or null when the run left it unset.
    emotion: Json
    // NovelAI: what the run asked of the host besides requests, in order, and how many values it drew.
    needs?: NovelaiNeed[]
    randomDraws?: number
    // The polling sets: each `setTimeout` waited out with the number of requests sent before it, the file `readImage`
    // read, and for kei the database's `account` after the run and the account server; `randomDraws` as for NovelAI.
    waits?: { before: number; ms: number }[]
    assetRead?: string | null
    account?: { value: Json } | null
    hubUrl?: string
}
// `readImage`; the canvas, with the image as the WebView's `fetch` decodes its URL (null where that fails), its size
// where it loads, then what was drawn and the PNG returned; `processZip`, with the archive where it is bytes, then the
// entry it took (base64), `none` or the error it threw.
type NovelaiNeed =
    | { kind: 'readImage'; path: string; bytes?: string; error?: string }
    | {
        kind: 'letterbox'; image?: string | null; size?: [number, number] | null; side?: [number, number]
        fill?: { style: unknown; rect: number[] }; draw?: number[]; type?: string; png?: string | null
    }
    | { kind: 'archive'; archive: string | null; entry?: string; none?: true; error?: string }

const lane = 'services/image'
const sources = [
    'src/ts/process/stableDiff.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/network/providerDiagnostics.ts', 'src/ts/stores.svelte.ts',
]

// The stored fields image generation reads; the Rust settings carry the same list.
const databaseKeys = [
    'sdProvider', 'usePlainFetch', 'webUiUrl', 'sdSteps', 'sdCFG', 'sdConfig', 'openAIKey', 'dallEQuality', 'stabilityModel',
    'stabilityKey', 'stabllityStyle', 'falModel', 'falToken', 'falLora', 'falLoraScale', 'ImagenModel', 'ImagenImageSize',
    'ImagenAspectRatio', 'ImagenPersonGeneration', 'google', 'openaiCompatImage',
]
const novelaiKeys = ['NAIImgUrl', 'NAIApiKey', 'NAIImgModel', 'NAII2I', 'NAIImgConfig']
const novelaiSources = ['src/ts/process/processzip.ts']
// The further stored fields the polling sets read, and the TS they run beside `sources`.
const pollingKeys: Record<string, string[]> = {
    comfy: ['comfyUiUrl', 'comfyConfig'], comfyui: ['comfyUiUrl', 'comfyConfig'], wavespeed: ['wavespeedImage'], kei: ['keiServerURL', 'account'],
}
const pollingSources = ['src/ts/network/tauriHttpStream.ts', 'src/ts/kei/kei.ts', 'src/ts/characterCards.ts']
// The idle timer of a native request, which a run that finishes its requests never reaches.
const requestIdleMs = 600_000
const chaId = 'synthetic-character'
// The characters a multipart boundary of the WebView is drawn from, as Blink draws them.
const boundaryAlphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789AB'

// Node's own `Request`, which the happy-dom environment replaces, decides whether a request can be made, so a refused
// request throws what the platform throws (`new Request` checks the URL's credentials and the header values; `fetch`
// refuses a scheme it does not fetch before any network access). A multipart body is encoded by Node's `FormData`
// encoder, which follows the same HTML algorithm as the WebView's; only its boundary differs, and the caller replaces
// it. A request that can be made is answered from the case's replies and never fetched, except a `data:` URL: the
// platform reads it itself, so Node's data URL processor reads it too, and the case's reply must be what it gives.
const platformSource = `
const { parentPort } = require('node:worker_threads')
const readable = new Set(['ws:', 'wss:', 'blob:', 'file:', 'about:'])
async function readData(request) {
    try {
        const response = await fetch(request)
        const body = Buffer.from(await response.arrayBuffer()).toString('base64')
        return { status: response.status, contentType: response.headers.get('content-type'), body }
    } catch { return null }
}
parentPort.on('message', async ({ id, url, method, names, values, form, dataUrl }) => {
    if (dataUrl !== undefined) {
        // An image element loads a data URL as \`fetch\` does: the URL parser, then the data URL processor.
        try { parentPort.postMessage({ id, bytes: new Uint8Array(await (await fetch(dataUrl)).arrayBuffer()) }) }
        catch { parentPort.postMessage({ id, bytes: null }) }
        return
    }
    try {
        let body
        if (form) {
            body = new FormData()
            for (const [name, value] of form) body.append(name, value)
        }
        const request = new Request(url, { method, headers: names.map((name, index) => [name, values[index]]), body })
        const protocol = new URL(url).protocol
        let data
        if (protocol === 'data:') {
            data = await readData(request.clone())
            if (data === null) { parentPort.postMessage({ id, harness: 'the data URL processor refuses ' + url }); return }
        } else if (protocol !== 'http:' && protocol !== 'https:') {
            if (readable.has(protocol)) { parentPort.postMessage({ id, harness: 'a case asks for a ' + protocol + ' URL' }); return }
            await fetch(request)
            parentPort.postMessage({ id, harness: 'fetch accepted ' + protocol })
            return
        }
        const encoded = form ? { contentType: request.headers.get('content-type'), text: await request.text() } : undefined
        parentPort.postMessage({ id, values: names.map(name => request.headers.get(name)), encoded, data })
    } catch (error) {
        parentPort.postMessage({ id, error: { name: error.name, message: error.message } })
    }
})
`
// What the data URL processor gives for a `data:` URL: the status, the content type and the body (base64).
type DataAnswer = { status: number; contentType: string; body: string }
type PlatformAnswer = {
    id: number; values?: string[]; encoded?: { contentType: string; text: string }; error?: { name: string; message: string }; harness?: string
    bytes?: Uint8Array | null; data?: DataAnswer
}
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

function formEntries(body: unknown): [string, string][] | undefined {
    if (!(body instanceof FormData)) return undefined
    return [...body.entries()].map(([name, value]) => {
        if (typeof value !== 'string') throw new Error('A form entry is a file')
        return [name, value]
    })
}

// The part of a message the TypeScript code writes must match the annotation; the rest is an engine error rendering.
function checkEngine(entry: Case, result: Result) {
    if (entry.engine === undefined) return
    const alert = result.alerts[0]
    const message = alert !== undefined ? ('message' in alert ? alert.message : alert.error) : 'rejected' in result.outcome ? result.outcome.rejected : undefined
    if (message === undefined) throw new Error(`${entry.id}: an engine case neither alerted nor rejected`)
    if (!message.startsWith(entry.engine) || !/^[A-Za-z]*Error: /.test(message.slice(entry.engine.length))) {
        throw new Error(`${entry.id}: ${JSON.stringify(message)} does not end in an engine error after ${JSON.stringify(entry.engine)}`)
    }
}

function replyResponse(reply: Reply) {
    const status = reply.status ?? 200
    const headers = reply.headers ?? {}
    if (reply.base64 !== undefined) return new Response(AppBuffer.from(reply.base64, 'base64'), { status, headers })
    return new Response(reply.text !== undefined ? reply.text : JSON.stringify(reply.json ?? null), { status, headers })
}

// The width and height a PNG or baseline JPEG declares, as an image element reports them once it loads; null for
// anything else, which this harness treats as an image that does not load.
function imageSize(bytes: Uint8Array): [number, number] | null {
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    const positive = (size: [number, number]) => size[0] > 0 && size[1] > 0 ? size : null
    const signature = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]
    if (bytes.length >= 24 && signature.every((byte, index) => bytes[index] === byte) && AppBuffer.from(bytes.subarray(12, 16)).toString('latin1') === 'IHDR') {
        return positive([view.getUint32(16), view.getUint32(20)])
    }
    if (bytes[0] !== 0xff || bytes[1] !== 0xd8) return null
    for (let at = 2; at + 9 <= bytes.length && bytes[at] === 0xff; at += 2 + view.getUint16(at + 2)) {
        if (bytes[at + 1] >= 0xc0 && bytes[at + 1] <= 0xc2) return positive([view.getUint16(at + 7), view.getUint16(at + 5)])
    }
    return null
}

const base64 = (bytes: Uint8Array) => AppBuffer.from(bytes).toString('base64')

// `readImage`, the canvas and `processZip` for one NovelAI case, recorded into `needs`. `hung` settles where the
// reference image does not load: the image element never calls `onload`, so the call never settles.
async function startNovelai(entry: Case, needs: NovelaiNeed[]) {
    const globalApi = await import('../../src/ts/globalApi.svelte')
    const processzip = await import('../../src/ts/process/processzip')
    let hang = () => {}
    const hung = new Promise<void>(resolve => { hang = resolve })
    vi.spyOn(globalApi, 'readImage').mockImplementation(async (path: unknown) => {
        // On Tauri the first thing `readImage` does is `data.startsWith('assets/')`.
        if (typeof path !== 'string') return (path as { startsWith(prefix: string): boolean }).startsWith('assets/') as never
        const stored = entry.assets?.[path]
        if (stored === undefined) {
            const error = new Error(`Missing asset: ${path}`)
            needs.push({ kind: 'readImage', path, error: String(error) })
            throw error
        }
        needs.push({ kind: 'readImage', path, bytes: stored })
        return new Uint8Array(AppBuffer.from(stored, 'base64'))
    })
    let letterbox: Extract<NovelaiNeed, { kind: 'letterbox' }> | undefined
    class LoadingImage {
        width = 0
        height = 0
        onload: (() => void) | null = null
        set src(url: string) {
            void (async () => {
                const verdict = await new Promise<PlatformAnswer>(resolve => {
                    const id = nextAnswer++
                    answers.set(id, resolve)
                    platform.postMessage({ id, dataUrl: url })
                })
                const bytes = verdict.bytes ?? null
                const size = bytes === null ? null : imageSize(bytes)
                if (letterbox !== undefined) {
                    letterbox.image = bytes === null ? null : base64(bytes)
                    letterbox.size = size
                }
                if (size === null) { hang(); return }
                [this.width, this.height] = size
                this.onload?.()
            })()
        }
    }
    vi.stubGlobal('Image', LoadingImage)
    const createElement = document.createElement.bind(document)
    vi.spyOn(document, 'createElement').mockImplementation(((tag: string, options?: ElementCreationOptions) => {
        if (tag !== 'canvas') return createElement(tag, options)
        const record: Extract<NovelaiNeed, { kind: 'letterbox' }> = { kind: 'letterbox' }
        letterbox = record
        needs.push(record)
        const context = {
            fillStyle: undefined as unknown,
            fillRect: (...rect: number[]) => { record.fill = { style: context.fillStyle, rect } },
            drawImage: (_image: unknown, ...draw: number[]) => { record.draw = draw },
        }
        const canvas = {
            width: 300,
            height: 150,
            getContext: (kind: string) => kind === '2d' ? context : null,
            toBlob: (callback: (blob: Blob | null) => void, type: string) => {
                record.side = [canvas.width, canvas.height]
                record.type = type
                const png = entry.canvas ?? null
                record.png = png
                setTimeout(() => callback(png === null ? null : new Blob([AppBuffer.from(png, 'base64')], { type })))
            },
        }
        return canvas as unknown as HTMLElement
    }) as typeof document.createElement)
    const processZip = processzip.processZip
    vi.spyOn(processzip, 'processZip').mockImplementation(async (data: Uint8Array) => {
        const record: Extract<NovelaiNeed, { kind: 'archive' }> = { kind: 'archive', archive: data instanceof Uint8Array ? base64(data) : null }
        needs.push(record)
        try {
            const url = await processZip(data)
            const prefix = 'data:image/png;base64,'
            if (!url.startsWith(prefix)) throw new Error(`processZip returned ${url.slice(0, 40)}`)
            record.entry = url.slice(prefix.length)
            return url
        } catch (error) {
            if (error instanceof Error && error.message === 'No image found in ZIP file' && !('code' in error)) record.none = true
            else record.error = String(error)
            throw error
        }
    })
    return { hung }
}

describe('generateAIImage requests and responses', () => {
    for (const name of ['webui', 'dalle', 'stability', 'fal', 'imagen', 'openai-compat', 'selection', 'novelai', 'comfy', 'comfyui', 'wavespeed', 'kei']) {
        it(`matches the committed ${name} cases`, { timeout: 600_000 }, async () => {
            const set = readOracleCases<Case>(lane, name)
            const novelai = name === 'novelai'
            const polling = pollingKeys[name] !== undefined
            const keys = [...databaseKeys, ...novelai ? novelaiKeys : pollingKeys[name] ?? []]
            if (novelai) {
                // lodash's `random` draws through the tape.
                const random = (await import('lodash/random')).default
                Object.assign(randomTape, { active: true, values: [0.5], draws: 0, overrun: false })
                const drawn = random(0, 9)
                randomTape.active = false
                if (drawn !== 5 || randomTape.draws !== 1) throw new Error('lodash does not draw from the tape')
            }
            const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as Fixture
            const database = await import('../../src/ts/storage/database.svelte')
            const stores = await import('../../src/ts/stores.svelte')
            const http = await import('@tauri-apps/plugin-http')
            const fs = await import('@tauri-apps/plugin-fs')
            const characterCards = await import('../../src/ts/characterCards')
            const stableDiff = await import('../../src/ts/process/stableDiff')
            const boundary = '----WebKitFormBoundary' + fixture.boundaryTape.map(value => boundaryAlphabet[Math.floor(value * 64)]).join('')

            const results: Result[] = []
            for (const entry of set.cases) {
                const raw: Record<string, unknown> = { ...fixture.baseDb, ...entry.db }
                for (const key of entry.unset ?? []) delete raw[key]
                database.setDatabaseLite(database.normalizeDatabaseDefaults({
                    ...raw, characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
                } as unknown as Database))
                const db = database.getDatabase() as unknown as Record<string, Json>
                const snapshot = Object.fromEntries(keys.filter(key => db[key] !== undefined).map(key => [key, JSON.parse(JSON.stringify(db[key])) as Json]))
                stores.CharEmotion.set({})
                const clock = { now: fixture.now }
                const timers: { id: number; ms: number; run: () => void }[] = []
                const waits: { before: number; ms: number }[] = []
                const assetReads: string[] = []
                let nextTimer = 1
                let inFlight = 0

                const queue: Reply[] = structuredClone(entry.replies)
                // Failures of the harness itself, which the code under test would otherwise catch and report as its own.
                const harness: string[] = []
                const requests: Sent[] = []
                tape.alerts.length = 0
                tape.invokes.length = 0
                tape.inlayWrites = 0

                async function answer(transport: Sent['transport'], input: unknown, init: Record<string, unknown>, body: unknown) {
                    const url = String(input)
                    const method = String(init.method ?? 'GET')
                    const headers = plainHeaders(init.headers)
                    const names = Object.keys(headers)
                    const form = formEntries(body)
                    inFlight++
                    const verdict = await new Promise<PlatformAnswer>(resolve => {
                        const id = nextAnswer++
                        answers.set(id, resolve)
                        platform.postMessage({ id, url, method, names, values: names.map(name => headers[name]), form })
                    }).finally(() => { inFlight-- })
                    if (verdict.harness !== undefined || (verdict.error !== undefined && verdict.error.name !== 'TypeError')) {
                        harness.push(verdict.harness ?? `${verdict.error!.name}: ${verdict.error!.message}`)
                        throw new Error('Harness failure')
                    }
                    if (verdict.error !== undefined) throw new TypeError(verdict.error.message)
                    const sent: [string, string][] = names.map((name, index) => [name, verdict.values![index]])
                    let text: string | null = typeof body === 'string' ? body : null
                    if (verdict.encoded !== undefined) {
                        const own = /boundary=(.+)$/.exec(verdict.encoded.contentType)?.[1]
                        if (own === undefined) { harness.push('the multipart body has no boundary'); throw new Error('Harness failure') }
                        sent.push(['content-type', verdict.encoded.contentType.replace(own, boundary)])
                        text = verdict.encoded.text.replaceAll(own, boundary)
                    } else if (body !== undefined && body !== null && typeof body !== 'string') {
                        harness.push('a request body is neither text nor a form')
                    }
                    requests.push({ transport, method, url, headers: sent, body: text })
                    const next = queue.shift()
                    if (next === undefined) {
                        harness.push('a request found no scripted reply')
                        throw new Error('No scripted reply')
                    }
                    if (verdict.data !== undefined) {
                        const body = next.base64 ?? AppBuffer.from(next.text !== undefined ? next.text : JSON.stringify(next.json ?? null)).toString('base64')
                        const headers = Object.entries(next.headers ?? {}).map(([name, value]) => [name.toLowerCase(), value])
                        const typed = next.headers === undefined || JSON.stringify(headers) === JSON.stringify([['content-type', verdict.data.contentType]])
                        if (next.throws !== undefined || next.rejects !== undefined || (next.status ?? 200) !== verdict.data.status || body !== verdict.data.body || !typed) {
                            harness.push(`the reply to ${url} is not what the data URL processor gives`)
                            throw new Error('Harness failure')
                        }
                    }
                    clock.now += next.elapse ?? 0
                    if (next.throws !== undefined) throw new TypeError(next.throws)
                    if (next.rejects !== undefined) {
                        if (transport !== 'native') { harness.push('a webview request was scripted to reject with a string'); throw new Error('Harness failure') }
                        // The HTTP plugin rejects with its error's text, a string.
                        throw next.rejects
                    }
                    return replyResponse(next)
                }
                vi.stubGlobal('fetch', async (input: unknown, init: Record<string, unknown> = {}) => answer('webview', input, init, init.body))
                vi.mocked(http.fetch).mockImplementation(async (input: unknown, init?: unknown) => {
                    const options = (init ?? {}) as Record<string, unknown>
                    return answer('native', input, options, options.dataText ?? options.body)
                })
                // The app installs the `buffer` package as `Buffer`; Node's own differs in what it accepts and says.
                vi.stubGlobal('Buffer', AppBuffer)
                vi.spyOn(Date, 'now').mockImplementation(() => clock.now)
                vi.spyOn(console, 'error').mockImplementation(() => {})
                vi.spyOn(console, 'log').mockImplementation(() => {})
                vi.spyOn(console, 'warn').mockImplementation(() => {})
                if (polling) {
                    // Timers wait for the driver below, which runs one only when the call waits on nothing else.
                    vi.stubGlobal('setTimeout', (run: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
                        const id = nextTimer++
                        timers.push({ id, ms: Number(ms ?? 0), run: () => run(...args) })
                        return id
                    })
                    vi.stubGlobal('clearTimeout', (id: unknown) => {
                        const at = timers.findIndex(timer => timer.id === id)
                        if (at !== -1) timers.splice(at, 1)
                    })
                    vi.mocked(fs.readFile).mockImplementation(async (path: string | URL) => {
                        assetReads.push(String(path))
                        if (entry.asset === undefined) { harness.push('a case without an asset read a file'); throw new Error('Harness failure') }
                        if (entry.asset.throws !== undefined) throw entry.asset.throws
                        if (entry.asset.missing) return undefined as unknown as Uint8Array<ArrayBuffer>
                        return new Uint8Array(AppBuffer.from(entry.asset.base64 ?? '', 'base64'))
                    })
                    if (entry.fallbackToken !== undefined) localStorage.setItem('fallbackRisuToken', entry.fallbackToken)
                    else localStorage.removeItem('fallbackRisuToken')
                    characterCards.applyHubSelection({ getItem: (key: string) => (key === 'hub' && entry.hub === 'nightly' ? 'nightly' : null) } as unknown as Parameters<typeof characterCards.applyHubSelection>[0])
                }
                const hubUrl = characterCards.hubURL

                // Runs the earliest pending timer below the request idle timer once no request is in flight and the
                // call has stopped for a turn; a zero delay is a turn of the event loop, not a wait.
                async function drive<T>(run: Promise<T>): Promise<T> {
                    let settled = false
                    run.then(() => { settled = true }, () => { settled = true })
                    for (let idle = 0; !settled;) {
                        await new Promise(resolve => setImmediate(resolve))
                        if (settled || inFlight > 0) { idle = 0; continue }
                        const due = timers.filter(timer => timer.ms < requestIdleMs).sort((a, b) => a.ms - b.ms || a.id - b.id)[0]
                        if (due === undefined) {
                            if (++idle > 10_000) throw new Error(`${entry.id}: the call waits on nothing`)
                            continue
                        }
                        idle = 0
                        timers.splice(timers.indexOf(due), 1)
                        if (due.ms > 0) {
                            clock.now += due.ms
                            waits.push({ before: requests.length, ms: due.ms })
                        }
                        due.run()
                    }
                    return run
                }

                const needs: NovelaiNeed[] = []
                const pending = Symbol('pending')
                const hung = novelai ? (await startNovelai(entry, needs)).hung.then(() => pending) : new Promise<never>(() => {})
                Object.assign(randomTape, { active: novelai || polling, values: entry.random ?? [], draws: 0, overrun: false })

                let outcome: Result['outcome']
                try {
                    const character = { chaId, ...(entry.character ?? { image: '' }), newGenData: { prompt: '', negative: '', instructions: '', emotionInstructions: '' } }
                    const generated = stableDiff.generateAIImage(entry.call.prompt, character as unknown as character, entry.call.neg, entry.call.returnSdData, entry.options)
                    const value = await Promise.race([polling ? drive(generated) : generated, hung])
                    if (value === pending) {
                        outcome = { pending: true }
                    } else {
                        if (typeof value !== 'string' && value !== false) throw new Error(`${entry.id}: resolved to a ${typeof value}`)
                        outcome = { resolved: value }
                    }
                } catch (error) {
                    if (error instanceof Error && error.message.startsWith(`${entry.id}:`)) throw error
                    outcome = { rejected: String(error) }
                } finally {
                    randomTape.active = false
                    vi.unstubAllGlobals()
                    vi.restoreAllMocks()
                    if (polling) {
                        localStorage.removeItem('fallbackRisuToken')
                        characterCards.applyHubSelection({ getItem: () => null } as unknown as Parameters<typeof characterCards.applyHubSelection>[0])
                    }
                }
                const account = (database.getDatabase() as unknown as Record<string, Json | undefined>).account
                if (randomTape.overrun) harness.push('the case drew more random values than it lists')
                const alerts: Alert[] = tape.alerts.map(message => {
                    if (typeof message === 'string') return { message }
                    if (message instanceof Error) return { error: String(message) }
                    throw new Error(`${entry.id}: alertError received a ${typeof message}`)
                })
                const emotions = get(stores.CharEmotion) as Record<string, Json>
                if (Object.keys(emotions).some(key => key !== chaId)) throw new Error(`${entry.id}: an emotion was set for another character`)
                if (tape.invokes.length !== 0) throw new Error(`${entry.id}: the run invoked ${tape.invokes.join(', ')}`)
                if (tape.inlayWrites !== 0) throw new Error(`${entry.id}: the run wrote an inlay`)
                if (harness.length !== 0) throw new Error(`${entry.id}: ${harness.join('; ')}`)
                if (queue.length !== 0) throw new Error(`${entry.id}: ${queue.length} scripted replies were not requested`)
                const result: Result = { db: snapshot, requests, outcome, alerts, emotion: emotions[chaId] ?? null }
                if (novelai) Object.assign(result, { needs, randomDraws: randomTape.draws })
                if (polling) {
                    if (assetReads.length > 1) throw new Error(`${entry.id}: read ${assetReads.length} files`)
                    Object.assign(result, { waits, randomDraws: randomTape.draws, assetRead: assetReads[0] ?? null })
                    if (name === 'kei') Object.assign(result, { account: account === undefined ? null : { value: JSON.parse(JSON.stringify(account)) as Json }, hubUrl })
                }
                checkEngine(entry, result)
                results.push(result)
            }
            const tsSources = novelai ? [...sources, ...novelaiSources] : polling ? [...sources, ...pollingSources] : sources
            settleOracle(set, results, { generator: import.meta.url, tsSources })
        })
    }
})
