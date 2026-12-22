import { afterEach, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// No UI is mounted, so application startup effects stay suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// The built-ins run as they do in the Tauri app. The HTTP plugin's `fetch` (native) is the network boundary, the
// prompt answers from the case, and the local embedding model is the `runEmbedding` boundary. A command a run invokes
// and an alert are recorded and fail the case.
const boundary = vi.hoisted(() => ({
    prompt: null as null | ((message: string) => Promise<string>),
    local: null as unknown,
    invokes: [] as string[],
    alerts: [] as string[],
}))
vi.mock('../../src/ts/platform', async () => (await import('../../src/ts/platform.testSupport')).platformModule({ runtime: 'tauri', os: 'windows' }))
// The recorded client is the TypeScript one, so the app core is not asked for an order.
vi.mock('../../src/ts/process/mcp/nativeMcp', async (original) => ({
    ...await original<typeof import('../../src/ts/process/mcp/nativeMcp')>(), nativeMcpRoute: () => false,
}))
vi.mock('@tauri-apps/plugin-http', async () => (await import('../../src/ts/globalApi.testSupport')).tauriHttpModule())
vi.mock('@tauri-apps/api/webviewWindow', async () => (await import('../../src/ts/globalApi.testSupport')).webviewWindowModule())
vi.mock('@tauri-apps/api/core', async (original) => ({
    ...await original<typeof import('@tauri-apps/api/core')>(),
    ...(await import('../../src/ts/globalApi.testSupport')).tauriCoreModule(),
    invoke: vi.fn(async (command: string) => { boundary.invokes.push(command) }),
}))
vi.mock('../../src/ts/alert', async (original) => ({
    ...await original<typeof import('../../src/ts/alert')>(),
    alertError: (message: string | Error) => { boundary.alerts.push(String(message)) },
    alertInput: (async (message: string) => boundary.prompt!(message)) satisfies typeof import('../../src/ts/alert')['alertInput'],
}))
vi.mock('../../src/ts/process/transformers', async (original) => ({
    ...(await original<typeof import('../../src/ts/process/transformers')>()),
    runEmbedding: (async (...args) => (boundary.local as typeof import('../../src/ts/process/transformers')['runEmbedding'])(...args)) satisfies typeof import('../../src/ts/process/transformers')['runEmbedding'],
}))

import * as http from '@tauri-apps/plugin-http'
import { DiceClient } from '../../src/ts/process/mcp/dice'
import { GoogleSearchClient } from '../../src/ts/process/mcp/googlesearchclient'
import { GraphMemClient } from '../../src/ts/process/mcp/graphmem'
import { callTool } from '../../src/ts/process/mcp/mcp'
import { HypaProcesser } from '../../src/ts/process/memory/hypamemory'
import { getChatVar } from '../../src/ts/parser/chatVar.svelte'
import { getDatabase, normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Case = OracleCase & {
    op: 'connect' | 'serverInfo' | 'listTools' | 'close' | 'callTool' | 'route'
    name?: string
    args?: Json
    tape?: number[]
    engine?: boolean
}
// What the method resolved with, as `JSON.stringify` writes it, or what it threw as `String(error)`; `draws` counts
// the `Math.random` calls.
type Result = ({ returned: string } | { undefined: true } | { thrown: string }) & { draws: number }

const lane = 'services/tools'
const sources = ['src/ts/process/mcp/dice.ts', 'src/ts/process/mcp/internalmcp.ts', 'src/ts/process/mcp/mcp.ts']
const moduleId = 'synthetic-dice-module'

afterEach(() => {
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

// The selected character uses one module whose MCP entry is `internal:dice`.
function selectDice() {
    setDatabaseLite(normalizeDatabaseDefaults({
        characters: [{ chaId: 'synthetic-character', name: 'Synthetic', chatPage: 0, chats: [{ message: [], note: '', name: 'Chat 1', localLore: [] }] }],
        botPresets: [], plugins: [],
        modules: [{ name: 'Synthetic dice', description: 'Synthetic dice for the oracle.', id: moduleId, lorebook: [], mcp: { url: 'internal:dice' } }],
        enabledModules: [moduleId],
    } as unknown as Database))
    selectedCharID.set(0)
}

async function observe(entry: Case): Promise<Result> {
    const tape = [...(entry.tape ?? [])]
    let draws = 0
    let overrun = false
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(Math, 'random').mockImplementation(() => {
        if (draws >= tape.length) {
            overrun = true
            throw new Error('Harness: the tape ran out')
        }
        return tape[draws++]
    })
    const encode = (value: unknown): Result => value === undefined ? { undefined: true, draws } : { returned: JSON.stringify(value), draws }
    let result: Result
    try {
        const client = new DiceClient()
        switch (entry.op) {
            case 'connect': result = encode(await client.checkHandshake()); break
            case 'serverInfo': result = encode(client.serverInfo); break
            case 'listTools': result = encode(await client.getToolList()); break
            case 'close': result = encode(client.destroy()); break
            case 'callTool': result = encode(await client.callTool(entry.name!, 'args' in entry ? structuredClone(entry.args) : undefined)); break
            case 'route':
                selectDice()
                result = encode(await callTool(entry.name!, structuredClone(entry.args)))
                break
        }
    } catch (error) {
        result = { thrown: String(error), draws }
    } finally {
        vi.restoreAllMocks()
    }
    if (overrun) throw new Error(`${entry.id}: the run drew past its tape`)
    if (draws !== tape.length) throw new Error(`${entry.id}: the run drew ${draws} of ${tape.length} tape values`)
    if (entry.engine && !('thrown' in result!)) throw new Error(`${entry.id}: an engine case did not throw`)
    return result!
}

describe('the internal:dice client', () => {
    it('matches the committed cases', async () => {
        const set = readOracleCases<Case>(lane, 'dice')
        const results: Result[] = []
        for (const entry of set.cases) results.push(await observe(entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: sources })
    })
})

// The clients of googlesearch and graphmem catch what they throw and return it as text, so a failure of the harness
// is kept apart and fails the case after the run.

type Op = { op: 'connect' | 'serverInfo' | 'listTools' | 'close' } | { op: 'callTool'; name: string; args?: Json; engine?: string }
type HttpReply = { status?: number; json?: Json; text?: string; bytes?: number[]; throws?: string; rejects?: string }
type Outcome = { returned: string } | { undefined: true } | { thrown: string }
type Client = GoogleSearchClient | GraphMemClient

function respond(next: HttpReply): Response {
    if (next.throws !== undefined) throw new TypeError(next.throws)
    // The plugin's `invoke` rejects with the error text, which is not an `Error`.
    if (next.rejects !== undefined) throw next.rejects
    const body = next.bytes !== undefined ? new Uint8Array(next.bytes) : next.text !== undefined ? next.text : JSON.stringify(next.json ?? null)
    return new Response(body, { status: next.status ?? 200 })
}

async function run(client: Client, op: Op): Promise<Outcome> {
    const encode = (value: unknown): Outcome => value === undefined ? { undefined: true } : { returned: JSON.stringify(value) }
    try {
        switch (op.op) {
            case 'connect': return encode(await client.checkHandshake())
            case 'serverInfo': return encode(client.serverInfo)
            case 'listTools': return encode(await client.getToolList())
            case 'close': return encode(client.destroy())
            case 'callTool': return encode(await client.callTool(op.name, 'args' in op ? structuredClone(op.args) : undefined))
        }
    } catch (error) {
        return { thrown: String(error) }
    }
}

// The text an op returns must start with the prefix its case names, which is the part the TypeScript code writes.
function checkEngine(id: string, op: Op, outcome: Outcome) {
    if (op.op !== 'callTool' || op.engine === undefined) return
    const parts = 'returned' in outcome ? JSON.parse(outcome.returned) as { text?: unknown }[] : []
    if (parts.length !== 1 || typeof parts[0].text !== 'string' || !parts[0].text.startsWith(op.engine) || parts[0].text === op.engine) {
        throw new Error(`${id}: ${JSON.stringify(outcome)} is no engine text after ${JSON.stringify(op.engine)}`)
    }
}

function guardRun(id: string, harness: string[]) {
    if (boundary.invokes.length !== 0) harness.push(`the run invoked ${boundary.invokes.join(', ')}`)
    if (boundary.alerts.length !== 0) harness.push(`the run alerted ${boundary.alerts.join(', ')}`)
    boundary.invokes.length = 0
    boundary.alerts.length = 0
    if (harness.length !== 0) throw new Error(`${id}: ${harness.join('; ')}`)
}

function stubWebViewFetch(harness: string[]) {
    vi.stubGlobal('fetch', async () => {
        harness.push('a request went to the WebView fetch')
        throw new Error('Harness: WebView fetch')
    })
}

// internal:googlesearch

type GoogleCase = OracleCase & { db?: Record<string, Json>; answers?: string[]; replies?: HttpReply[]; ops: Op[] }
// Prompts and requests in the order the op made them.
type GoogleEvent = { prompt: string; answer: string } | { request: { method: string; url: string; headers: [string, string][] } }
// `stored` holds the two root settings after the op.
type GoogleResult = { ops: { events: GoogleEvent[]; outcome: Outcome; stored: [Json, Json] }[] }

const googleSources = ['src/ts/process/mcp/googlesearchclient.ts', 'src/ts/process/mcp/internalmcp.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/network/tauriHttpStream.ts']

async function observeGoogle(entry: GoogleCase): Promise<GoogleResult> {
    setDatabaseLite(normalizeDatabaseDefaults({ ...entry.db, characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [] } as unknown as Database))
    const answers = [...(entry.answers ?? [])]
    const replies = structuredClone(entry.replies ?? [])
    const harness: string[] = []
    let events: GoogleEvent[] = []
    boundary.prompt = async (message) => {
        const answer = answers.shift()
        if (answer === undefined) {
            harness.push(`an unscripted prompt: ${message}`)
            throw new Error('Harness: no scripted answer')
        }
        events.push({ prompt: message, answer })
        return answer
    }
    vi.mocked(http.fetch).mockImplementation(async (input: unknown, init?: unknown) => {
        const options = (init ?? {}) as { method?: string; headers?: Record<string, string>; body?: unknown; dataText?: unknown }
        if (options.body !== undefined || options.dataText !== undefined) harness.push('a search sent a body')
        events.push({ request: { method: String(options.method), url: String(input), headers: Object.entries(options.headers ?? {}) } })
        const next = replies.shift()
        if (next === undefined) {
            harness.push('a request found no scripted reply')
            throw new Error('Harness: no scripted reply')
        }
        return respond(next)
    })
    stubWebViewFetch(harness)
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})

    const client = new GoogleSearchClient()
    const result: GoogleResult = { ops: [] }
    try {
        for (const op of entry.ops) {
            events = []
            const outcome = await run(client, op)
            guardRun(entry.id, harness)
            checkEngine(entry.id, op, outcome)
            const database = getDatabase()
            result.ops.push({ events, outcome, stored: [database.risunestGoogleSearchApiKey ?? null, database.risunestGoogleSearchEngineId ?? null] })
        }
    } finally {
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
        boundary.prompt = null
    }
    if (answers.length !== 0) throw new Error(`${entry.id}: ${answers.length} scripted answers were not asked for`)
    if (replies.length !== 0) throw new Error(`${entry.id}: ${replies.length} scripted replies were not requested`)
    return result
}

describe('the internal:googlesearch client', () => {
    it('matches the committed cases', async () => {
        const set = readOracleCases<GoogleCase>(lane, 'googlesearch')
        const results: GoogleResult[] = []
        for (const entry of set.cases) results.push(await observeGoogle(entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: googleSources })
    })
})

// internal:graphmem

type LocalReply = { vectors?: number; throws?: string; rejects?: string }
type GraphCase = OracleCase & {
    settings?: Record<string, Json>
    variable?: Json
    defaultVariables?: string
    templateDefaultVariables?: string
    replies?: (HttpReply & LocalReply)[]
    converts?: boolean
    ops: Op[]
}
// One `getEmbeds` call: its purpose and input as JSON writes them, the request or local model call it made, and how it
// ended: the number of vectors, the message of an `Error`, or `String` of anything else it threw.
type Embed = {
    purpose: string
    input: Json
    wire?: { method: string; url: string; headers: [string, string][]; body: Json }
    local?: { texts: Json; model: string; device: string }
    outcome?: { vectors: number } | { error: string } | { nonError: string }
}
// `read` is what `getChatVar` gives before the op, `written` the script state value the op stored (null: none).
type GraphResult = { ops: { read: string; embeds: Embed[]; written: Json; outcome: Outcome }[] }

const graphSources = [
    'src/ts/process/mcp/graphmem.ts', 'src/ts/process/mcp/internalmcp.ts', 'src/ts/process/memory/hypamemory.ts',
    'src/ts/parser/chatVar.svelte.ts', 'src/ts/process/selectedChatVariables.ts', 'src/ts/globalApi.svelte.ts',
]
const KEY = '$graphmem_graph'
const asJson = (value: unknown): Json => value === undefined ? null : JSON.parse(JSON.stringify(value)) as Json
// A query embeds one string and a document batch an array of strings.
const texts = (embed: Embed) => embed.purpose === 'query'
    ? typeof embed.input === 'string'
    : Array.isArray(embed.input) && embed.input.every(item => typeof item === 'string')

async function observeGraph(entry: GraphCase): Promise<GraphResult> {
    setDatabaseLite(normalizeDatabaseDefaults({
        ...entry.settings,
        templateDefaultVariables: entry.templateDefaultVariables ?? '',
        characters: [{
            chaId: 'synthetic-character', name: 'Synthetic', chatPage: 0, defaultVariables: entry.defaultVariables ?? '',
            chats: [{ message: [], note: '', name: 'Chat 1', localLore: [], ...('variable' in entry ? { scriptstate: { [KEY]: entry.variable } } : {}) }],
        }],
        botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database))
    selectedCharID.set(0)
    const replies = structuredClone(entry.replies ?? [])
    const harness: string[] = []
    let embeds: Embed[] = []
    let active: Embed | undefined
    const take = () => {
        const next = replies.shift()
        if (next === undefined) {
            harness.push('an embedding found no scripted reply')
            throw new Error('Harness: no scripted reply')
        }
        return next
    }
    const getEmbeds = HypaProcesser.prototype.getEmbeds
    vi.spyOn(HypaProcesser.prototype, 'getEmbeds').mockImplementation(async function (this: HypaProcesser, input, purpose = 'query') {
        const embed: Embed = { purpose, input: asJson(input) }
        embeds.push(embed)
        active = embed
        try {
            const vectors = await getEmbeds.call(this, input, purpose)
            embed.outcome = { vectors: vectors.length }
            return vectors
        } catch (error) {
            embed.outcome = error instanceof Error ? { error: error.message } : { nonError: String(error) }
            throw error
        } finally {
            active = undefined
        }
    })
    vi.mocked(http.fetch).mockImplementation(async (input: unknown, init?: unknown) => {
        const options = (init ?? {}) as { method?: string; headers?: Record<string, string>; dataText?: string }
        if (active === undefined || active.wire !== undefined || active.local !== undefined) harness.push('a request outside one embedding call')
        const embed = active ?? ({} as Embed)
        embed.wire = { method: String(options.method), url: String(input), headers: Object.entries(options.headers ?? {}), body: JSON.parse(options.dataText ?? 'null') as Json }
        return respond(take())
    })
    boundary.local = (async (texts, model, device) => {
        if (active === undefined || active.wire !== undefined || active.local !== undefined) harness.push('a local model call outside one embedding call')
        const embed = active ?? ({} as Embed)
        embed.local = { texts: asJson(texts), model: String(model), device }
        const next = take()
        if (next.throws !== undefined) throw new Error(next.throws)
        if (next.rejects !== undefined) throw next.rejects
        if (next.vectors === undefined) harness.push('a local model reply without vectors')
        return Array.from({ length: next.vectors ?? 0 }, (_, index) => Float32Array.of(0.25, -0.5, index / 8))
    }) satisfies typeof import('../../src/ts/process/transformers')['runEmbedding']
    stubWebViewFetch(harness)
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})

    const stored = () => getDatabase().characters[0].chats[0].scriptstate?.[KEY]
    const client = new GraphMemClient()
    const result: GraphResult = { ops: [] }
    try {
        for (const op of entry.ops) {
            embeds = []
            const read = getChatVar('graphmem_graph')
            const before = stored()
            const outcome = await run(client, op)
            guardRun(entry.id, harness)
            checkEngine(entry.id, op, outcome)
            if (!entry.converts && !embeds.every(texts)) throw new Error(`${entry.id}: an embedding input is not text; mark the case \`converts\``)
            const after = stored()
            result.ops.push({ read, embeds, written: after === before ? null : asJson(after), outcome })
        }
    } finally {
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
        boundary.local = null
    }
    if (replies.length !== 0) throw new Error(`${entry.id}: ${replies.length} scripted replies were not requested`)
    return result
}

describe('the internal:graphmem client', () => {
    it('matches the committed cases', async () => {
        const set = readOracleCases<GraphCase>(lane, 'graphmem')
        const results: GraphResult[] = []
        for (const entry of set.cases) results.push(await observeGraph(entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: graphSources })
    })
})
