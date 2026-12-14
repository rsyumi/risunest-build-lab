import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { Worker } from 'node:worker_threads'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import type { Database } from '../../src/ts/storage/database.svelte'

// No UI is mounted, so application startup effects stay suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// The MCP client runs as it does in the desktop Tauri app. The HTTP plugin's `fetch` (the native client) and the shell
// plugin (the child process of a stdio server, and the browser that `openURL` starts) are the process boundaries; the
// dialogs are recorded and answered by the case, and `uuid` draws numbered ids so that request bodies are reproducible.
const tape = vi.hoisted(() => ({
    uuids: 0,
    prompts: [] as ((value: string) => void)[],
    asked: [] as string[],
    alerts: [] as string[],
    invokes: [] as string[],
}))
vi.mock('uuid', async (original) => ({
    ...await original<typeof import('uuid')>(),
    v4: () => {
        tape.uuids += 1
        return `${String(tape.uuids).padStart(8, '0')}-0000-4000-8000-${String(tape.uuids).padStart(12, '0')}`
    },
}))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../../src/ts/globalApi.testSupport')).tauriHttpModule())
vi.mock('@tauri-apps/plugin-shell', async () => ({
    ...(await import('../../src/ts/globalApi.testSupport')).tauriShellModule(),
    Command: { create: vi.fn() },
}))
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../../src/ts/globalApi.testSupport')).webviewWindowModule())
vi.mock('@tauri-apps/api/core', async (original) => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    ...(await import('../../src/ts/globalApi.testSupport')).tauriCoreModule(),
    invoke: vi.fn(async (command: string) => { tape.invokes.push(command) }),
}))
vi.mock('../../src/ts/alert', async (original) => ({
    ...await original<typeof import('../../src/ts/alert')>(),
    alertError: (message: unknown) => { tape.alerts.push(String(message)) },
    alertConfirm: async () => true,
    alertInput: (message: string) => new Promise<string>(resolve => {
        tape.prompts.push(resolve)
        tape.asked.push(message)
    }),
}))

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Start = { op: string; call: 'connect' | 'listTools' | 'callTool' | 'close'; name?: string; args?: Json }
type Step =
    | { start: Start }
    | { head: { request: number; status: number; statusText?: string; headers?: [string, string][] } }
    | { chunk: { request: number; text?: string; base64?: string } }
    | { end: { request: number } }
    | { fail: { request: number; error: string } }
    | { timer: number }
    | { answer: { prompt: number; text: string } }
    | { refresh: { load: number; record: Record<string, Json> | null } }
    | { stdout: string }
type Client = { url: string } | { stdio: { command: string; args: string[] } }
type Case = OracleCase & { client: Client; steps: Step[]; engine?: string[] }
type Sent = { request: number; method: string; url: string; headers: [string, string][]; body: string | null }
type Settled = { op: string; value?: Json; undefined?: true; thrown?: string }
type Record_ = {
    sent: Sent[]; aborted: number[]; settled: Settled[]; unhandled: string[]; opened: string[]; asked: string[]
    loads: number[]; stored: Record<string, Json>[]; timers: { timer: number; ms: number }[]; writes: string[]; kills: number
}

const lane = 'services/mcp'
const sets = ['streamable', 'legacy', 'oauth', 'stdio']
const sources = [
    'src/ts/process/mcp/mcplib.ts', 'src/ts/process/mcp/mcp.ts', 'src/ts/process/mcp/stdio.ts', 'src/ts/globalApi.svelte.ts',
    'src/ts/network/tauriHttpStream.ts',
]
const realSetTimeout = globalThis.setTimeout
// The bodies the HTTP plugin gives no stream for.
const nullBodyStatus = [101, 103, 204, 205, 304]

// Node's own `Request` and `fetch`, which the happy-dom environment replaces, decide whether the plugin's `new Request`
// and `new Headers` accept a request and whether the plugin fetches its scheme, so a refused request throws what the
// platform throws before anything is sent. The recorded URL is the one the plugin's `new Request` gives, which is what
// the plugin sends. The plugin answers a `data:` URL itself, so Node's data URL processor reads it too, and the case's
// head and body for that request must be what it gives.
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
            parentPort.postMessage({ id, url: request.url, values: sent, data: { status: response.status, statusText: response.statusText, contentType: response.headers.get('content-type'), body } })
            return
        }
        if (protocol !== 'http:' && protocol !== 'https:') {
            if (readable.has(protocol)) { parentPort.postMessage({ id, harness: 'a case asks for a ' + protocol + ' URL' }); return }
            await fetch(request)
            parentPort.postMessage({ id, harness: 'fetch accepted ' + protocol })
            return
        }
        parentPort.postMessage({ id, url: request.url, values: sent })
    } catch (error) {
        parentPort.postMessage({ id, error: { name: error.name, message: error.message } })
    }
})
`
// What the data URL processor gives for a `data:` URL: the status, its text, the content type and the body (base64).
type DataAnswer = { status: number; statusText: string; contentType: string; body: string }
type PlatformAnswer = { id: number; url?: string; values?: string[]; data?: DataAnswer; error?: { name: string; message: string }; harness?: string }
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

function emptyRecord(): Record_ {
    return { sent: [], aborted: [], settled: [], unhandled: [], opened: [], asked: [], loads: [], stored: [], timers: [], writes: [], kills: 0 }
}

// A copy of a step's record without the empty categories, so that nothing later changes it.
function compact(record: Record_) {
    return JSON.parse(JSON.stringify(Object.fromEntries(Object.entries(record).filter(([, value]) => Array.isArray(value) ? value.length !== 0 : value !== 0))))
}

// A value that may be `undefined`, in a form JSON keeps.
const encode = (value: unknown): { value: Json } | { undefined: true } => value === undefined ? { undefined: true } : { value: value as Json }

type Exchange = {
    request: number
    state: 'waiting' | 'open' | 'closed'
    resolve: (response: Response) => void
    reject: (error: unknown) => void
    controller?: ReadableStreamDefaultController<Uint8Array>
    // For a `data:` URL, what the data URL processor gives and the body bytes the case has sent so far.
    data?: { answer: DataAnswer; sent: Buffer }
}

async function observe(entry: Case) {
    vi.resetModules()
    const database = await import('../../src/ts/storage/database.svelte')
    const http = await import('@tauri-apps/plugin-http')
    const shell = await import('@tauri-apps/plugin-shell')
    const mcplib = await import('../../src/ts/process/mcp/mcplib')
    const mcp = await import('../../src/ts/process/mcp/mcp')
    database.setDatabaseLite(database.normalizeDatabaseDefaults({
        characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database))

    // Failures of the harness itself, which the client would otherwise catch as its own.
    const harness: string[] = []
    let current = emptyRecord()
    const steps: Record<string, unknown>[] = []
    // Work outside the microtask queue that a step must wait for: platform checks and digests.
    let busy = 0
    const exchanges: Exchange[] = []
    const timers: (() => void)[] = []
    const loads: ((record: unknown) => void)[] = []
    let stdout: ((line: string) => void) | undefined
    const pending = new Set<string>()
    tape.prompts.length = 0
    tape.asked.length = 0
    tape.alerts.length = 0
    tape.invokes.length = 0

    const digest = crypto.subtle.digest.bind(crypto.subtle)
    vi.spyOn(crypto.subtle, 'digest').mockImplementation(async (...args: Parameters<typeof digest>) => {
        busy += 1
        try { return await digest(...args) } finally { busy -= 1 }
    })

    vi.mocked(http.fetch).mockImplementation(async (input: unknown, init?: unknown) => {
        const options = (init ?? {}) as Record<string, unknown>
        const url = String(input)
        const method = String(options.method)
        const given = Object.entries((options.headers ?? {}) as Record<string, unknown>).map(([name, value]) => [name, String(value)] as [string, string])
        busy += 1
        let verdict: PlatformAnswer
        try {
            verdict = await new Promise<PlatformAnswer>(resolve => {
                const id = nextAnswer++
                answers.set(id, resolve)
                platform.postMessage({ id, url, method, names: given.map(([name]) => name), values: given.map(([, value]) => value) })
            })
        } finally {
            busy -= 1
        }
        if (verdict.harness !== undefined || (verdict.error !== undefined && verdict.error.name !== 'TypeError')) {
            harness.push(verdict.harness ?? `${verdict.error!.name}: ${verdict.error!.message}`)
            throw new Error('Harness failure')
        }
        if (verdict.error !== undefined) throw new TypeError(verdict.error.message)
        const request = exchanges.length + 1
        const body = typeof options.dataText === 'string' ? options.dataText : options.body === undefined ? null : `<${typeof options.body} body>`
        current.sent.push({ request, method, url: verdict.url!, headers: given.map(([name], index) => [name, verdict.values![index]]), body })
        return new Promise<Response>((resolve, reject) => {
            const exchange: Exchange = { request, state: 'waiting', resolve, reject }
            if (verdict.data !== undefined) exchange.data = { answer: verdict.data, sent: Buffer.alloc(0) }
            exchanges.push(exchange)
            // The plugin rejects a request aborted before its head and errors the body of one aborted after it.
            ;(options.signal as AbortSignal | undefined)?.addEventListener('abort', () => {
                current.aborted.push(request)
                if (exchange.state === 'waiting') reject(new Error('Request cancelled'))
                else if (exchange.state === 'open') exchange.controller?.error('Request cancelled')
                exchange.state = 'closed'
            })
        })
    })
    vi.mocked(shell.open).mockImplementation(async (url: string) => { current.opened.push(url) })
    vi.mocked(shell.Command.create).mockImplementation(((_command: string, _args: string | string[], _options?: unknown) => ({
        on: vi.fn(),
        stdout: { on: (event: string, listener: (line: string) => void) => { if (event === 'data') stdout = listener } },
        spawn: async () => ({
            write: async (data: string) => { current.writes.push(data) },
            kill: async () => { current.kills += 1 },
        }),
    })) as unknown as typeof shell.Command.create)

    // The one-second waits of a stdio start fire when the case says so; the native request's idle timer never fires.
    vi.stubGlobal('setTimeout', (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        if (ms === 1000) {
            timers.push(() => callback(...args))
            current.timers.push({ timer: timers.length, ms })
            return 0
        }
        if (ms === 600_000) return 0
        return realSetTimeout(callback, ms, ...args)
    })
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'log').mockImplementation(() => {})

    // Every client of the app shares the document's "mcp-sse" listeners, and the ids restart with each case, so the
    // listeners a case leaves waiting are removed when it ends instead of answering the next case's messages.
    const listening = new Set<EventListenerOrEventListenerObject>()
    const addListener = document.addEventListener.bind(document)
    const removeListener = document.removeEventListener.bind(document)
    vi.spyOn(document, 'addEventListener').mockImplementation((type: string, listener: EventListenerOrEventListenerObject | null, options?: boolean | AddEventListenerOptions) => {
        if (type === 'mcp-sse' && listener) listening.add(listener)
        addListener(type, listener, options)
    })
    vi.spyOn(document, 'removeEventListener').mockImplementation((type: string, listener: EventListenerOrEventListenerObject | null, options?: boolean | EventListenerOptions) => {
        if (type === 'mcp-sse' && listener) listening.delete(listener)
        removeListener(type, listener, options)
    })

    // `connectSSE` is never awaited, so a stream that fails leaves its rejection unhandled; the app's global handler
    // reports it. Observing the promise here records it without changing what the client does.
    const proto = mcplib.MCPClient.prototype as unknown as { connectSSE: (...args: unknown[]) => Promise<void> }
    const connect = proto.connectSSE
    proto.connectSSE = function (...args: unknown[]) {
        const promise = connect.apply(this, args)
        promise.catch(error => { current.unhandled.push(String(error)) })
        return promise
    }

    async function settle() {
        let quiet = 0
        while (quiet < 8) {
            await new Promise(resolve => realSetTimeout(resolve, 0))
            quiet = busy === 0 ? quiet + 1 : 0
        }
    }

    function track(op: string, run: () => unknown) {
        if (pending.has(op)) harness.push(`operation ${op} started twice`)
        pending.add(op)
        let promise: Promise<unknown>
        try { promise = Promise.resolve(run()) } catch (error) { promise = Promise.reject(error) }
        promise.then(
            value => { pending.delete(op); current.settled.push({ op, ...encode(value) }) },
            error => { pending.delete(op); current.settled.push({ op, thrown: String(error) }) },
        )
    }

    tape.uuids = 0
    const stdioUrl = 'stdio' in entry.client ? `stdio:${JSON.stringify(entry.client.stdio)}` : null
    let client: InstanceType<typeof mcplib.MCPClient> | undefined
    if ('url' in entry.client) {
        // As `initializeMCPs` creates an HTTP client, with the refresh token store as the host's.
        client = new mcplib.MCPClient(entry.client.url)
        client.registerRefreshToken = (arg) => { current.stored.push(Object.fromEntries(Object.entries(arg).map(([key, value]) => [key, encode(value)])) as Record<string, Json>) }
        client.getRefreshToken = () => new Promise(resolve => {
            loads.push(resolve as (record: unknown) => void)
            current.loads.push(loads.length)
        })
    }
    const stdioClient = () => {
        const found = mcp.MCPs[stdioUrl!] as InstanceType<typeof mcplib.MCPClient> | undefined
        if (!found) harness.push('the stdio client was not created')
        return found!
    }
    const target = () => client ?? stdioClient()

    const exchange = (request: number) => {
        const found = exchanges[request - 1]
        if (!found) harness.push(`request ${request} was not sent`)
        return found
    }

    for (const step of entry.steps) {
        current = emptyRecord()
        tape.asked.length = 0
        if ('start' in step) {
            const { op, call } = step.start
            if (call === 'connect') {
                if (stdioUrl !== null) {
                    // Approval and spawn are the host's; the start of the stdio session is the ping loop and handshake.
                    mcp.MCPs['internal:risuai'] = { checkHandshake: async () => ({}), destroy: () => {} } as never
                    track(op, async () => {
                        await mcp.initializeMCPs([stdioUrl])
                        return (mcp.MCPs[stdioUrl] as InstanceType<typeof mcplib.MCPClient> | undefined)?.serverInfo
                    })
                } else track(op, () => client!.checkHandshake())
            }
            else if (call === 'listTools') track(op, () => target().getToolList())
            else if (call === 'callTool') track(op, () => target().callTool(step.start.name!, step.start.args))
            else track(op, () => target().destroy())
        }
        else if ('head' in step) {
            const found = exchange(step.head.request)
            if (found?.state !== 'waiting') harness.push(`request ${step.head.request} is not waiting for its head`)
            else {
                if (found.data !== undefined) {
                    const { answer } = found.data
                    const headers = (step.head.headers ?? []).map(([name, value]) => [name.toLowerCase(), value])
                    if (step.head.status !== answer.status || (step.head.statusText ?? '') !== answer.statusText
                        || JSON.stringify(headers) !== JSON.stringify([['content-type', answer.contentType]])) {
                        harness.push(`the head of request ${step.head.request} is not what the data URL processor gives`)
                    }
                }
                const status = step.head.status
                const body = nullBodyStatus.includes(status) ? null : new ReadableStream<Uint8Array>({ start: controller => { found.controller = controller } })
                found.state = body === null ? 'closed' : 'open'
                found.resolve(new Response(body, { status, statusText: step.head.statusText ?? '', headers: step.head.headers ?? [] }))
            }
        }
        else if ('chunk' in step) {
            const found = exchange(step.chunk.request)
            if (found?.state !== 'open') harness.push(`request ${step.chunk.request} has no open body`)
            else {
                const bytes = step.chunk.base64 !== undefined ? new Uint8Array(Buffer.from(step.chunk.base64, 'base64')) : new TextEncoder().encode(step.chunk.text!)
                if (found.data !== undefined) {
                    found.data.sent = Buffer.concat([found.data.sent, bytes])
                    if (!Buffer.from(found.data.answer.body, 'base64').subarray(0, found.data.sent.length).equals(found.data.sent)) {
                        harness.push(`the body of request ${step.chunk.request} is not what the data URL processor gives`)
                    }
                }
                found.controller!.enqueue(bytes)
            }
        }
        else if ('end' in step) {
            const found = exchange(step.end.request)
            if (found?.state !== 'open') harness.push(`request ${step.end.request} has no open body`)
            else {
                if (found.data !== undefined && found.data.sent.toString('base64') !== found.data.answer.body) {
                    harness.push(`the body of request ${step.end.request} is not what the data URL processor gives`)
                }
                found.controller!.close()
                found.state = 'closed'
            }
        }
        else if ('fail' in step) {
            const found = exchange(step.fail.request)
            if (found?.data !== undefined) harness.push(`request ${step.fail.request} reads a data: URL, which does not fail`)
            if (found?.state === 'waiting') found.reject(new TypeError(step.fail.error))
            else if (found?.state === 'open') found.controller!.error(new TypeError(step.fail.error))
            else harness.push(`request ${step.fail.request} cannot fail`)
            if (found) found.state = 'closed'
        }
        else if ('timer' in step) {
            const fire = timers[step.timer - 1]
            if (!fire) harness.push(`timer ${step.timer} was not started`)
            else fire()
        }
        else if ('answer' in step) {
            const resolve = tape.prompts[step.answer.prompt - 1]
            if (!resolve) harness.push(`prompt ${step.answer.prompt} was not shown`)
            else resolve(step.answer.text)
        }
        else if ('refresh' in step) {
            const resolve = loads[step.refresh.load - 1]
            if (!resolve) harness.push(`refresh ${step.refresh.load} was not asked for`)
            else resolve(step.refresh.record ?? undefined)
        }
        else {
            if (!stdout) harness.push('no stdout listener')
            else stdout(step.stdout)
        }
        await settle()
        current.asked.push(...tape.asked)
        steps.push(compact(current))
    }
    if (tape.alerts.length !== 0) harness.push(`alerts: ${tape.alerts.join('; ')}`)
    if (tape.invokes.length !== 0) harness.push(`invokes: ${tape.invokes.join(', ')}`)
    for (const listener of listening) removeListener('mcp-sse', listener)
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
    proto.connectSSE = connect
    if (harness.length !== 0) throw new Error(`${entry.id}: ${harness.join('; ')}`)
    return { steps, pending: [...pending].sort(), uuids: tape.uuids }
}

describe('MCP client sessions', () => {
    for (const name of sets) {
        it(`matches the committed ${name} cases`, { timeout: 600_000 }, async () => {
            const set = readOracleCases<Case>(lane, name)
            const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as { cases: Case[] }
            if (fixture.cases.length !== set.cases.length) throw new Error('case count')
            const results: unknown[] = []
            for (const entry of set.cases) {
                const result = await observe(entry)
                if (entry.id === 'stdio-quiet-server-connects') {
                    expect(result.pending, entry.id).toEqual([])
                    expect(result.steps.at(-1), entry.id).toMatchObject({
                        writes: ['{"jsonrpc":"2.0","method":"notifications/initialized"}\n'],
                        settled: [{ op: 'c', value: { serverInfo: { name: 'Synthetic MCP' } } }],
                    })
                }
                results.push(result)
            }
            settleOracle(set, results, { generator: import.meta.url, tsSources: sources })
        })
    }
})
