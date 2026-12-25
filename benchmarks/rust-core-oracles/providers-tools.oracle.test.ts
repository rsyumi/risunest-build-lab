import { afterEach, beforeEach, describe, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { isDeepStrictEqual } from 'node:util'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// Randomness is a host boundary: `encodeToolCall` names a call that has no id with `v4()`, which counts from 1 per case.
const uuidTape = vi.hoisted(() => ({ next: 0 }))
vi.mock('uuid', async (original) => ({
    ...(await original<typeof import('uuid')>()),
    v4: () => `00000000-0000-4000-8000-${String(++uuidTape.next).padStart(12, '0')}`,
}))

import { normalizeDatabaseDefaults, setDatabaseLite, getDatabase, getCurrentChat, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatDataMain, type requestDataResponse } from '../../src/ts/process/request/request'
import { getModelInfo, LLMFlags } from '../../src/ts/model/modellist'
import { getTools } from '../../src/ts/process/mcp/mcp'
import { registerMCPModule } from '../../src/ts/process/mcp/pluginmcp'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Bytes = { utf8: string } | { hex: string }
// `error` fails the read that reaches it. `contentType: null` sends no Content-Type header. `abortAfterSend` fires the
// request's abort signal once this reply is taken.
type Reply = { status?: number; contentType?: string | null; json?: Json; text?: string; throws?: string; chunks?: (Bytes | { error: string })[]; abortAfterSend?: boolean }
type ToolReply = Json[] | { throws: string }
type Fixture = { schema: number; baseDb: Record<string, Json>; cases: Case[] }
type Case = OracleCase & {
    model: string
    db?: Record<string, Json>
    messages: Json[]
    stream?: boolean
    tools: { name: string; description: string; inputSchema: Json }[]
    rememberToolUsage?: boolean
    // The tool-call records the selected chat holds before the request, by call id.
    history?: Record<string, Json>
    replies: Reply[]
    toolReplies?: ToolReply[]
}
type Event = { send: { url: string; method: string; headers: [string, string][]; body: string | null } } | { tool: { name: string; args: unknown } } | { show: string } | { alert: string }

const pluginId = 'plugin:synthetic-tools'
const moduleId = 'synthetic-tools-module'
const flagNames = Object.fromEntries(Object.entries(LLMFlags).map(([name, value]) => [value, name]))

function bytesOf(part: Bytes) {
    return 'utf8' in part ? new TextEncoder().encode(part.utf8) : Uint8Array.from(part.hex.match(/../g)!.map(byte => parseInt(byte, 16)))
}

function makeResponse(reply: Reply) {
    const status = reply.status ?? 200
    if (reply.contentType === null) {
        // A byte body gets no Content-Type of its own.
        const chunks = (reply.chunks ?? [{ utf8: reply.text ?? JSON.stringify(reply.json) }]) as Bytes[]
        return new Response(Uint8Array.from(chunks.flatMap(chunk => [...bytesOf(chunk)])), { status })
    }
    if (reply.chunks?.some(chunk => 'error' in chunk)) {
        const queue = [...reply.chunks]
        const body = new ReadableStream<Uint8Array>({
            pull(controller) {
                const next = queue.shift()
                if (next === undefined) controller.close()
                else if ('error' in next) controller.error(new TypeError(next.error))
                else controller.enqueue(bytesOf(next))
            },
        })
        return new Response(body, { status, headers: { 'Content-Type': reply.contentType ?? 'text/event-stream' } })
    }
    if (reply.chunks) {
        const chunks = (reply.chunks as Bytes[]).map(bytesOf)
        const body = new ReadableStream<Uint8Array>({
            start(controller) {
                for (const chunk of chunks) controller.enqueue(chunk)
                controller.close()
            },
        })
        return new Response(body, { status, headers: { 'Content-Type': reply.contentType ?? 'text/event-stream' } })
    }
    if (reply.text !== undefined) return new Response(reply.text, { status, headers: { 'Content-Type': reply.contentType ?? 'application/json' } })
    return new Response(JSON.stringify(reply.json), { status, headers: { 'Content-Type': reply.contentType ?? 'application/json' } })
}

function headerPairs(headers: unknown): [string, string][] {
    if (headers instanceof Headers) return [...headers.entries()]
    if (Array.isArray(headers)) return headers.map(([key, value]) => [String(key), String(value)])
    return Object.entries((headers ?? {}) as Record<string, string>).map(([key, value]) => [key, String(value)])
}

// The selected chat holds the remembered tool calls; the enabled module names the synthetic plugin's MCP.
function configure(fixture: Fixture, entry: Case) {
    const database = normalizeDatabaseDefaults({
        ...fixture.baseDb,
        aiModel: entry.model,
        customModels: [],
        ...entry.db,
        useStreaming: entry.stream ?? false,
        characters: [{
            chaId: 'synthetic-character', name: 'Synthetic', chatPage: 0,
            chats: [{ message: [], note: '', name: 'Chat 1', localLore: [], ...(entry.history ? { toolCalls: structuredClone(entry.history) } : {}) }],
        }],
        botPresets: [], plugins: [],
        modules: [{ name: 'Synthetic tools', description: 'Synthetic tools for the oracle.', id: moduleId, lorebook: [], mcp: { url: pluginId } }],
        enabledModules: [moduleId],
    } as unknown as Database)
    setDatabaseLite(database)
    selectedCharID.set(0)
}

function resolvedModel(entry: Case) {
    const db = getDatabase()
    const info = getModelInfo(entry.model)
    return {
        id: info.id,
        internalID: info.internalID ?? null,
        format: info.format,
        flags: info.flags.map(flag => flagNames[flag]),
        parameters: info.parameters,
        endpoint: info.endpoint ?? null,
        keyIdentifier: info.keyIdentifier ?? null,
        provider: info.provider,
        mainImageInput: getModelInfo(db.aiModel).flags.includes(LLMFlags.hasImageInput),
    }
}

const originalFetch = globalThis.fetch
const clone = globalThis.structuredClone
const Controller = (globalThis as unknown as { ReadableStreamDefaultController: { prototype: { enqueue(chunk: unknown): void } } }).ReadableStreamDefaultController
const originalEnqueue = Controller.prototype.enqueue
let trace: Event[] | null = null
let replyQueue: Reply[] = []
let sends = 0
let aborter: AbortController | null = null

beforeEach(() => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    // `alertError` logs its message before it shows it.
    vi.spyOn(console, 'error').mockImplementation((...args: unknown[]) => {
        if (trace && typeof args[0] === 'string') trace.push({ alert: args[0] })
    })
    // A snapshot is recorded when the stream enqueues it, so the trace keeps its place among the sends and tool calls.
    Controller.prototype.enqueue = function (chunk: unknown) {
        if (trace && chunk !== null && typeof chunk === 'object' && !ArrayBuffer.isView(chunk)) trace.push({ show: String((chunk as Record<string, unknown>)['0']) })
        return originalEnqueue.call(this, chunk)
    }
    vi.stubGlobal('fetch', async (input: unknown, init: RequestInit = {}) => {
        const body = init.body
        const text = body === undefined || body === null ? null : typeof body === 'string' ? body : new TextDecoder('utf-8', { fatal: true }).decode(body as Uint8Array)
        trace?.push({ send: { url: String(input), method: String(init.method ?? 'GET'), headers: headerPairs(init.headers), body: text } })
        if (++sends > 40) throw new Error('Too many requests in one case')
        // `fetch` rejects with the signal's reason once it has fired.
        if (init.signal?.aborted) throw init.signal.reason
        const next = replyQueue.shift()
        if (next === undefined) throw new TypeError('No scripted reply')
        if (next.abortAfterSend) aborter?.abort()
        if (next.throws !== undefined) throw new TypeError(next.throws)
        return makeResponse(next)
    })
})

afterEach(() => {
    Controller.prototype.enqueue = originalEnqueue
    globalThis.fetch = originalFetch
    vi.restoreAllMocks()
})

// Why the provider ended the answer, when the reply says so.
function reasons(response: requestDataResponse) {
    const { finishReason, finishReasons } = response as { finishReason?: unknown; finishReasons?: unknown[] }
    return { ...(finishReason !== undefined && { finishReason }), ...(finishReasons !== undefined && { finishReasons }) }
}

async function drain(response: requestDataResponse) {
    if (response.type !== 'streaming') {
        const failByServerError = (response as { failByServerError?: boolean }).failByServerError
        return { outcome: { type: response.type, result: response.result as unknown, ...(failByServerError !== undefined && { failByServerError }), ...reasons(response) }, snapshots: [] }
    }
    const reader = response.result.getReader()
    const snapshots: Record<string, string>[] = []
    try {
        while (true) {
            const next = await reader.read()
            if (next.done) break
            snapshots.push(next.value)
        }
    } catch (error) {
        return { outcome: { type: 'streaming', error: String(error) }, snapshots }
    }
    // A reader of the stream keeps the last reason it was given.
    const finishReason = snapshots.findLast(snapshot => snapshot['__finish_reason'])?.['__finish_reason']
    return { outcome: { type: 'streaming', ...(finishReason !== undefined && { finishReason }) }, snapshots }
}

async function observe(fixture: Fixture, entry: Case) {
    configure(fixture, entry)
    const events: Event[] = []
    const toolTape = clone(entry.toolReplies ?? [])
    await registerMCPModule(
        { identifier: pluginId, name: 'Synthetic tools', version: '1.0.0', description: 'Synthetic tools for the oracle.' },
        async () => clone(entry.tools) as never,
        async (name: string, args: unknown) => {
            events.push({ tool: { name, args: args === undefined ? { undefined: true } : clone(args) } })
            const reply = toolTape.shift()
            if (reply === undefined) throw new Error('No scripted tool reply')
            if (!Array.isArray(reply)) throw new Error(reply.throws)
            return clone(reply) as never
        },
    )
    const tools = await getTools()
    const listed = entry.tools.map(tool => ({ ...tool, mcpURL: pluginId }))
    if (!isDeepStrictEqual(JSON.parse(JSON.stringify(tools)), listed)) throw new Error(`${entry.id}: the registry lists ${JSON.stringify(tools)}`)

    uuidTape.next = 0
    replyQueue = clone(entry.replies)
    sends = 0
    aborter = entry.replies.some(reply => reply.abortAfterSend) ? new AbortController() : null
    trace = events
    let outcome: unknown
    const argument = {
        formated: clone(entry.messages) as never,
        bias: {},
        biasString: [],
        staticModel: entry.model,
        useStreaming: entry.stream ?? false,
        forceStreaming: entry.stream ?? false,
        tools,
        rememberToolUsage: entry.rememberToolUsage,
        previewBody: false,
    }
    try {
        const response = aborter ? await requestChatDataMain(argument as never, 'model', aborter.signal) : await requestChatDataMain(argument as never, 'model')
        const drained = await drain(response)
        const shows = events.flatMap(event => ('show' in event ? [event.show] : []))
        if (drained.snapshots.some(snapshot => Object.keys(snapshot).filter(key => key !== '__finish_reason').join() !== '0') || !isDeepStrictEqual(shows, drained.snapshots.map(snapshot => snapshot['0']))) {
            throw new Error(`${entry.id}: the recorded snapshots differ from the drained ones`)
        }
        outcome = drained.outcome
    } catch (error) {
        outcome = { type: 'thrown', error: String(error) }
    } finally {
        trace = null
        aborter = null
    }
    const toolCalls = getCurrentChat()?.toolCalls
    return { model: resolvedModel(entry), trace: events, outcome, stored: toolCalls === undefined ? null : JSON.parse(JSON.stringify(toolCalls)) }
}

const lane = 'providers/tools'
const shared = [
    'src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts', 'src/ts/process/mcp/mcp.ts', 'src/ts/process/mcp/pluginmcp.ts',
    'src/ts/alert.ts', 'src/ts/globalApi.svelte.ts',
]
const families: [string, string[]][] = [
    ['openai', ['src/ts/process/request/openAI/requests.ts', 'src/ts/process/request/openAI/shared.ts']],
    ['anthropic', ['src/ts/process/request/anthropic.ts']],
    ['responses', ['src/ts/process/request/openAI/responses.ts']],
    ['google', ['src/ts/process/request/google.ts']],
]

describe.each(families)('%s tool loops', (family, sources) => {
    it('matches the committed loops', async () => {
        const set = readOracleCases<Case>(lane, family)
        const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) results.push(await observe(fixture, entry))
        settleOracle(set, results, { generator: import.meta.url, tsSources: [...shared, ...sources] })
    })
})
