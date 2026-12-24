import { afterAll, afterEach, beforeAll, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { Worker } from 'node:worker_threads'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import type { Database } from '../../src/ts/storage/database.svelte'
import type { TranslateHTMLContext } from '../../src/ts/translator/translator'

// No UI is mounted, so application startup effects stay suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// The translator runs as it does in the Tauri app. `fetch` (the WebView) and the HTTP plugin's `fetch` (native) are the
// network boundaries; any other command a run invokes is recorded, and the alert is recorded instead of shown.
const tape = vi.hoisted(() => ({ alerts: [] as string[], invokes: [] as string[] }))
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
type Reply = { status?: number; json?: Json; text?: string; throws?: string }
type Run = {
    call: 'translate' | 'runTranslator'
    text: string
    reverse: boolean
    from?: string
    target?: string
    errorMode?: 'alert' | 'throw'
    // `false` passes a capture context that is not a live row, which skips the session cache.
    live?: boolean
    // Assigned to the database before this run.
    db?: Record<string, Json>
    // See services-translation.cases.mjs.
    engine?: string
}
type Case = OracleCase & { db?: Record<string, Json>; runs: Run[]; replies: Reply[] }
type Fixture = { schema: number; userAgent: string; baseDb: Record<string, Json>; cases: Case[] }
type Sent = { transport: 'webview' | 'native'; method: string; url: string; headers: [string, string][]; body: string | null }
type CacheOp = ['get', string, string | null] | ['set', string, string]
// A page handed to `DOMParser` and what the selector expression the translator applies to it returned.
type Parse = { html: string; selector: string | null; value: string | null }
type RunResult = { requests: Sent[]; cache: CacheOp[]; parses: Parse[]; alerts: string[]; outcome: { resolved: string } | { thrown: string } }

const lane = 'services/translation'
const sources = [
    'src/ts/translator/translator.ts', 'src/ts/translator/webTranslator.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/network/tauriHttpStream.ts', 'src/ts/network/providerDiagnostics.ts',
    'src/ts/util/byteBudgetLru.ts',
]

// The session cache's keys start with the JSON array of the settings a translation depends on.
const translationKey = (key: unknown): key is string => typeof key === 'string' && /^\[(true|false),/.test(key)
const realSetTimeout = globalThis.setTimeout

// Node's own `Request` and `fetch`, which the happy-dom environment replaces, decide whether a request can be made, so
// a refused request throws what the platform throws: `new Request` checks the URL's credentials and the header values,
// and `fetch` refuses a scheme it does not fetch before any network access. A request that can be made is answered from
// the case's replies and never fetched, except a `data:` URL: the platform reads it itself, so Node's data URL
// processor reads it too, and the case's reply must be what it gives.
const platformSource = `
const { parentPort } = require('node:worker_threads')
const readable = new Set(['ws:', 'wss:', 'blob:', 'file:', 'about:'])
parentPort.on('message', async ({ id, url, method, names, values }) => {
    try {
        const request = new Request(url, { method, headers: names.map((name, index) => [name, values[index]]) })
        const protocol = new URL(url).protocol
        const sent = names.map(name => request.headers.get(name))
        if (protocol === 'data:') {
            let response
            try { response = await fetch(request) } catch { parentPort.postMessage({ id, harness: 'the data URL processor refuses ' + url }); return }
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

// The part of a message the TypeScript code writes must match the annotation; the rest is an engine error rendering.
function checkEngine(entry: Case, run: Run, result: RunResult) {
    if (run.engine === undefined) return
    const message = 'thrown' in result.outcome ? result.outcome.thrown : result.alerts[0]
    if (message === undefined) throw new Error(`${entry.id}: an engine run neither threw nor alerted`)
    const prefix = run.engine === '' ? '' : 'thrown' in result.outcome ? `Error: ${run.engine}` : run.engine
    if (!message.startsWith(prefix) || !/^[A-Za-z]*Error: /.test(message.slice(prefix.length))) {
        throw new Error(`${entry.id}: ${JSON.stringify(message)} does not end in an engine error after ${JSON.stringify(prefix)}`)
    }
}

async function observe(fixture: Fixture, entry: Case) {
    // Every case starts on a fresh translator: its session cache and the remembered Google client live in the module.
    vi.resetModules()
    const database = await import('../../src/ts/storage/database.svelte')
    const lru = await import('../../src/ts/util/byteBudgetLru')
    const http = await import('@tauri-apps/plugin-http')
    const translator = await import('../../src/ts/translator/translator')
    database.setDatabaseLite(database.normalizeDatabaseDefaults({
        ...fixture.baseDb, ...entry.db, characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database))

    const queue: Reply[] = structuredClone(entry.replies)
    // Failures of the harness itself, which the translator would otherwise catch and report as its own.
    const harness: string[] = []
    let current: RunResult = { requests: [], cache: [], parses: [], alerts: [], outcome: { resolved: '' } }
    const sleeps: number[] = []

    const proto = lru.ByteBudgetLru.prototype as unknown as { get(key: unknown): unknown; set(key: unknown, value: unknown): unknown }
    const get = proto.get
    const set = proto.set
    proto.get = function (key) {
        const value = get.call(this, key)
        if (translationKey(key)) current.cache.push(['get', key, value === undefined ? null : String(value)])
        return value
    }
    proto.set = function (key, value) {
        if (translationKey(key)) current.cache.push(['set', key, String(value)])
        return set.call(this, key, value)
    }

    async function answer(transport: Sent['transport'], input: unknown, init: Record<string, unknown>, body: unknown) {
        const url = String(input)
        const method = String(init.method)
        const headers = plainHeaders(init.headers)
        const names = Object.keys(headers)
        const verdict = await new Promise<PlatformAnswer>(resolve => {
            const id = nextAnswer++
            answers.set(id, resolve)
            platform.postMessage({ id, url, method, names, values: names.map(name => headers[name]) })
        })
        if (verdict.harness !== undefined || (verdict.error !== undefined && verdict.error.name !== 'TypeError')) {
            harness.push(verdict.harness ?? `${verdict.error!.name}: ${verdict.error!.message}`)
            throw new Error('Harness failure')
        }
        if (verdict.error !== undefined) throw new TypeError(verdict.error.message)
        current.requests.push({ transport, method, url, headers: names.map((name, index) => [name, verdict.values![index]]), body: typeof body === 'string' ? body : null })
        const next = queue.shift()
        if (next === undefined) {
            harness.push('a request found no scripted reply')
            throw new Error('No scripted reply')
        }
        if (verdict.data !== undefined) {
            const body = Buffer.from(next.text !== undefined ? next.text : JSON.stringify(next.json ?? null)).toString('base64')
            if (next.throws !== undefined || (next.status ?? 200) !== verdict.data.status || body !== verdict.data.body) {
                harness.push(`the reply to ${url} is not what the data URL processor gives`)
                throw new Error('Harness failure')
            }
        }
        if (next.throws !== undefined) throw new TypeError(next.throws)
        return new Response(next.text !== undefined ? next.text : JSON.stringify(next.json ?? null), { status: next.status ?? 200 })
    }
    vi.stubGlobal('fetch', async (input: unknown, init: Record<string, unknown> = {}) => answer('webview', input, init, init.body))
    vi.mocked(http.fetch).mockImplementation(async (input: unknown, init?: unknown) => {
        const options = (init ?? {}) as Record<string, unknown>
        return answer('native', input, options, options.dataText ?? options.body)
    })

    // The page the translator parses and the value of the one selector it applies, from happy-dom's DOM.
    const RealParser = globalThis.DOMParser
    class RecordingParser {
        parseFromString(html: string, type: string) {
            if (type !== 'text/html') harness.push(`DOMParser asked for ${type}`)
            const document = new RealParser().parseFromString(html, 'text/html')
            const parse: Parse = { html, selector: null, value: null }
            current.parses.push(parse)
            const select = document.querySelector.bind(document)
            document.querySelector = ((selector: string) => {
                if (parse.selector !== null) harness.push('a parsed page was queried twice')
                const element = select(selector)
                parse.selector = selector
                parse.value = element?.textContent?.trim() ?? null
                return element
            }) as typeof document.querySelector
            return document
        }
    }
    vi.stubGlobal('DOMParser', RecordingParser)

    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(fixture.userAgent)
    // A translation that waited would call `sleep`; the native idle timer of a plugin request is not a wait.
    vi.stubGlobal('setTimeout', (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        if (typeof ms === 'number' && ms > 0 && ms !== 600_000) sleeps.push(ms)
        return realSetTimeout(callback, ms, ...args)
    })
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.spyOn(console, 'log').mockImplementation(() => {})

    const runs: RunResult[] = []
    try {
        for (const run of entry.runs) {
            if (run.db) Object.assign(database.getDatabase(), run.db)
            current = { requests: [], cache: [], parses: [], alerts: [], outcome: { resolved: '' } }
            tape.alerts.length = 0
            tape.invokes.length = 0
            const context = run.live === false ? { scriptContext: { parserContext: {} } } as unknown as TranslateHTMLContext : undefined
            const mode = run.errorMode ?? 'alert'
            try {
                const result = run.call === 'translate'
                    ? await translator.translate(run.text, run.reverse, context, mode)
                    : await translator.runTranslator(run.text, run.reverse, run.from!, run.target!, undefined, context, mode)
                if (typeof result !== 'string') throw new Error(`${entry.id}: the run resolved to a ${typeof result}`)
                current.outcome = { resolved: result }
            } catch (error) {
                if (error instanceof Error && error.message.startsWith(`${entry.id}:`)) throw error
                current.outcome = { thrown: String(error) }
            }
            current.alerts = [...tape.alerts]
            if (tape.invokes.length !== 0) throw new Error(`${entry.id}: the run invoked ${tape.invokes.join(', ')}`)
            if (current.parses.some(parse => parse.selector === null)) harness.push('a parsed page was not queried')
            checkEngine(entry, run, current)
            runs.push(current)
        }
    } finally {
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
    }
    if (harness.length !== 0) throw new Error(`${entry.id}: ${harness.join('; ')}`)
    if (queue.length !== 0) throw new Error(`${entry.id}: ${queue.length} scripted replies were not requested`)
    return { runs, sleeps }
}

describe('Translation requests and responses', () => {
    for (const name of ['requests', 'responses']) {
        it(`matches the committed ${name}`, { timeout: 600_000 }, async () => {
            const set = readOracleCases<Case>(lane, name)
            const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as Fixture
            const results: unknown[] = []
            for (const entry of set.cases) results.push(await observe(fixture, entry))
            settleOracle(set, results, { generator: import.meta.url, tsSources: sources })
        })
    }
})
