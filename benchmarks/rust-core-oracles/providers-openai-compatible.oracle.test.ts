import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { isDeepStrictEqual } from 'node:util'
import { readOracleCases, settleOracle, type OracleCase } from './oracleFile'
import { fetchTarget } from './providerFetch'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
})

// Tokenization belongs to another lane: the fixture carries a token table that stands in for the tokenizer.
const tokenizerTape = vi.hoisted(() => ({
    tokens: {} as Record<string, number[]>,
    strong: {} as Record<string, number[]>,
}))
vi.mock('../../src/ts/tokenizer', async (original) => {
    const actual = await original<typeof import('../../src/ts/tokenizer')>()
    return {
        ...actual,
        tokenizeNum: async (text: string) => tokenizerTape.tokens[text] ?? [],
        strongBan: async (text: string, bias: Record<number, number>) => {
            for (const id of tokenizerTape.strong[text] ?? []) bias[id] = -100
            return bias
        },
    }
})

// The MCP client is a host boundary: tool replies come from the fixture.
const toolTape = vi.hoisted(() => ({
    calls: [] as { name: string; args: unknown }[],
    replies: [] as unknown[],
    decodings: {} as Record<string, unknown>,
}))
vi.mock('../../src/ts/process/mcp/mcp', async (original) => {
    const actual = await original<typeof import('../../src/ts/process/mcp/mcp')>()
    return {
        ...actual,
        getTools: async () => [],
        callTool: async (name: string, args: unknown) => {
            toolTape.calls.push({ name, args })
            const reply = toolTape.replies.shift()
            if (reply === undefined) throw new Error('No scripted tool reply')
            if (reply !== null && typeof reply === 'object' && 'throws' in reply) throw new Error(String((reply as { throws: unknown }).throws))
            return reply as { type: string; text: string }[]
        },
        encodeToolCall: async (call: { call: { id: string; name: string } }) => `<tool_call>${call.call.id}${call.call.name}</tool_call>\n\n`,
        decodeToolCall: async (text: string) => toolTape.decodings[text.trim()],
    }
})

import { normalizeDatabaseDefaults, setDatabaseLite, getDatabase, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatDataMain, type requestDataResponse } from '../../src/ts/process/request/request'
import { getModelInfo, LLMFlags } from '../../src/ts/model/modellist'
import { getGenerationModelString } from '../../src/ts/process/models/modelString'
import { language } from '../../src/lang'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Reply = { status?: number; contentType?: string; json?: Json; text?: string; throws?: string; chunks?: ({ utf8: string } | { hex: string })[] }
type Fixture = {
    schema: number
    baseDb: Record<string, Json>
    cases: Case[]
}
type Case = OracleCase & {
    model: string
    mainModel?: string
    key?: string
    customURL?: string
    db?: Record<string, Json>
    customModels?: Json[]
    messages: Json[]
    bias?: Record<string, number>
    biasString?: [string, number][]
    tokens?: Record<string, number[]>
    strong?: Record<string, number[]>
    stream?: boolean
    maxTokens?: number
    chatSessionId?: string
    mode?: 'model' | 'submodel' | 'memory' | 'emotion' | 'otherAx' | 'translate'
    tools?: Json[]
    schema?: string
    extractJson?: string
    noMultiGen?: boolean
    continue?: boolean
    rememberToolUsage?: boolean
    // The Rust replay declines the case with this name; `terminal` marks one that is declined after a snapshot or a tool run.
    declines?: string
    terminal?: boolean
    // Responses and streams.
    reply?: Reply
    replies?: Reply[]
    toolReplies?: Json[]
    decodings?: Record<string, Json>
}

type Captured = { url: string; method: string; headers: [string, string][]; body: string | null }

const flagNames = Object.fromEntries(Object.entries(LLMFlags).map(([name, value]) => [value, name]))

function bytesOf(part: { utf8: string } | { hex: string }) {
    return 'utf8' in part ? new TextEncoder().encode(part.utf8) : Uint8Array.from(part.hex.match(/../g)!.map(byte => parseInt(byte, 16)))
}

function makeResponse(reply: Reply | undefined, stream: boolean) {
    const status = reply?.status ?? 200
    if (reply?.chunks) {
        const chunks = reply.chunks.map(bytesOf)
        const body = new ReadableStream<Uint8Array>({
            start(controller) {
                for (const chunk of chunks) controller.enqueue(chunk)
                controller.close()
            },
        })
        return new Response(body, { status, headers: { 'Content-Type': reply.contentType ?? 'text/event-stream' } })
    }
    if (stream && reply?.text === undefined && reply?.json === undefined) {
        return new Response('data: [DONE]\n\n', { status, headers: { 'Content-Type': 'text/event-stream' } })
    }
    if (reply?.text !== undefined) return new Response(reply.text, { status, headers: { 'Content-Type': reply.contentType ?? 'application/json' } })
    return new Response(JSON.stringify(reply?.json ?? { choices: [{ message: { role: 'assistant', content: 'ok' } }] }), {
        status, headers: { 'Content-Type': reply?.contentType ?? 'application/json' },
    })
}

function headerPairs(headers: unknown): [string, string][] {
    if (headers instanceof Headers) return [...headers.entries()]
    if (Array.isArray(headers)) return headers.map(([key, value]) => [String(key), String(value)])
    return Object.entries((headers ?? {}) as Record<string, string>).map(([key, value]) => [key, String(value)])
}

function configure(fixture: Fixture, entry: Case) {
    const database = normalizeDatabaseDefaults({
        ...fixture.baseDb,
        aiModel: entry.mainModel ?? entry.model,
        customModels: entry.customModels ?? [],
        ...entry.db,
        useStreaming: entry.stream ?? false,
        characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [],
    } as unknown as Database)
    setDatabaseLite(database)
    selectedCharID.set(0)
}

// Mirrors the `reverse_proxy` assignments in `requestChatDataMain`, so the fixture records the model the builder saw.
function resolvedModel(entry: Case) {
    const db = getDatabase()
    const info = getModelInfo(entry.model)
    const reverse = entry.model === 'reverse_proxy'
    return {
        id: info.id,
        internalID: reverse ? db.customProxyRequestModel : info.internalID ?? null,
        format: reverse ? db.customAPIFormat : info.format,
        flags: info.flags.map(flag => flagNames[flag]),
        parameters: info.parameters,
        endpoint: info.endpoint ?? null,
        keyIdentifier: info.keyIdentifier ?? null,
        provider: info.provider,
        mainImageInput: getModelInfo(db.aiModel).flags.includes(LLMFlags.hasImageInput),
    }
}

function requestArgument(entry: Case, preview: boolean) {
    return {
        formated: structuredClone(entry.messages) as never,
        bias: structuredClone(entry.bias ?? {}) as never,
        biasString: structuredClone(entry.biasString ?? []) as never,
        staticModel: entry.model,
        key: entry.key,
        customURL: entry.customURL,
        useStreaming: entry.stream ?? false,
        forceStreaming: entry.stream ?? false,
        maxTokens: entry.maxTokens,
        chatSessionId: entry.chatSessionId,
        tools: structuredClone(entry.tools ?? []) as never,
        schema: entry.schema,
        extractJson: entry.extractJson,
        noMultiGen: entry.noMultiGen,
        continue: entry.continue,
        rememberToolUsage: entry.rememberToolUsage,
        previewBody: preview,
    }
}

const originalFetch = globalThis.fetch
const captured: Captured[] = []
let replyQueue: Reply[] = []

beforeEach(() => {
    captured.length = 0
    toolTape.calls.length = 0
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.stubGlobal('fetch', async (input: unknown, init: RequestInit = {}) => {
        const target = await fetchTarget(input)
        const body = init.body
        const text = body === undefined || body === null ? null : typeof body === 'string' ? body : new TextDecoder('utf-8', { fatal: true }).decode(body as Uint8Array)
        captured.push({ url: target.url, method: String(init.method ?? 'GET'), headers: headerPairs(init.headers), body: text })
        if (target.data) return target.data
        const next = replyQueue.shift()
        if (next?.throws !== undefined) throw new TypeError(next.throws)
        return makeResponse(next, text !== null && (JSON.parse(text) as { stream?: boolean }).stream === true)
    })
})

afterEach(() => {
    globalThis.fetch = originalFetch
    vi.restoreAllMocks()
})

// Why the provider ended the answer, when the reply says so.
function reasons(response: requestDataResponse) {
    const { finishReason, finishReasons } = response as { finishReason?: unknown; finishReasons?: unknown[] }
    return { ...(finishReason !== undefined && { finishReason }), ...(finishReasons !== undefined && { finishReasons: finishReasons.map(reason => reason ?? null) }) }
}

async function drain(response: requestDataResponse) {
    if (response.type !== 'streaming') return { type: response.type, result: response.result as unknown, ...reasons(response) }
    const reader = response.result.getReader()
    const snapshots: Record<string, string>[] = []
    try {
        while (true) {
            const next = await reader.read()
            if (next.done) break
            snapshots.push(next.value)
        }
    } catch (error) {
        return { type: 'streaming', snapshots, error: String(error) }
    }
    return { type: 'streaming', snapshots }
}

async function observe(fixture: Fixture, entry: Case, wire: boolean) {
    configure(fixture, entry)
    tokenizerTape.tokens = entry.tokens ?? {}
    tokenizerTape.strong = entry.strong ?? {}
    toolTape.replies = structuredClone(entry.toolReplies ?? []) as unknown[]
    toolTape.decodings = structuredClone(entry.decodings ?? {}) as Record<string, unknown>
    replyQueue = structuredClone(wire ? entry.replies ?? (entry.reply ? [entry.reply] : []) : [])
    captured.length = 0
    toolTape.calls.length = 0
    let outcome: Awaited<ReturnType<typeof drain>> | { type: 'thrown'; error: string }
    try {
        outcome = await drain(await requestChatDataMain(requestArgument(entry, !wire) as never, entry.mode ?? 'model'))
    } catch (error) {
        outcome = { type: 'thrown', error: String(error) }
    }
    return { outcome, requests: captured.splice(0), toolCalls: structuredClone(toolTape.calls) }
}

const lane = 'providers/openai-compatible'
const readSet = <C extends OracleCase>(set: string, family = lane) => {
    const loaded = readOracleCases<C>(family, set)
    return { ...loaded, file: JSON.parse(readFileSync(loaded.casesPath, 'utf8')) as Fixture }
}

const requestSources = [
    'src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts', 'src/ts/process/request/additionalParams.ts',
    'src/ts/process/request/openAI/requests.ts', 'src/ts/process/request/openAI/shared.ts', 'src/ts/util.ts', 'src/ts/globalApi.svelte.ts',
]
const replySources = [...requestSources, 'src/ts/process/templates/jsonSchema.ts']

it('rejects a malformed stored schema before preview or dispatch', async () => {
    const { file } = readSet<Case>('requests')
    for (const jsonSchema of ['{"type":', 'interface Reply {\n  answer string\n}']) {
        const entry = {
            id: 'malformed-schema', model: 'gpt4o', messages: [{ role: 'user', content: 'Hello' }],
            db: { jsonSchemaEnabled: true, jsonSchema },
        }
        for (const wire of [false, true]) {
            const { outcome, requests } = await observe(file, entry, wire)
            expect(outcome).toMatchObject({ type: 'thrown', error: expect.stringContaining('SyntaxError') })
            expect(requests).toEqual([])
        }
    }
})

describe.each(['openai-compatible', 'nanogpt'])('%s request bytes', (family) => {
    it('matches the committed expectations', async () => {
        const set = readSet<Case>('requests', `providers/${family}`)
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const preview = await observe(fixture, entry, false)
            const model = resolvedModel(entry)
            const sent = await observe(fixture, entry, true)
            results.push({
                model,
                preview: preview.outcome,
                requests: sent.requests,
                outcome: sent.outcome.type === 'streaming' ? { type: 'streaming' } : { type: sent.outcome.type },
            })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: requestSources })
    })

    it('matches the committed response expectations', async () => {
        const set = readSet<Case>('responses', `providers/${family}`)
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const sent = await observe(fixture, entry, true)
            results.push({ httpError: language.errors.httpError, model: resolvedModel(entry), requests: sent.requests, toolCalls: sent.toolCalls, outcome: sent.outcome })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: replySources })
    })

    it('matches the committed stream expectations', async () => {
        const set = readSet<Case>('streams', `providers/${family}`)
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const sent = await observe(fixture, entry, true)
            results.push({ model: resolvedModel(entry), requests: sent.requests, toolCalls: sent.toolCalls, outcome: sent.outcome })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: replySources })
    })
})

// The settings projection set: `reverse_proxy` sends from a stored root after the load's `normalizeDatabaseDefaults`.
type ProjectionChange = { set?: Record<string, Json>; omit?: string[] }
type ProjectionCase = OracleCase & ProjectionChange & {
    emptyDatabase?: boolean
    twin?: ProjectionChange
    difference?: string
    mode?: Case['mode']
    deleteAfterLoad?: string[]
    declines?: string
}
type ProjectionFixture = { schema: number; fields: string[]; baseRoot: Record<string, Json>; messages: Json[]; cases: ProjectionCase[] }

// Containers a load expects beside the provider settings; no case varies them.
const emptyCollections = { characters: [], botPresets: [], plugins: [], modules: [], enabledModules: [] }

function storedRoot(base: Record<string, Json>, change: ProjectionChange) {
    const root: Record<string, unknown> = { ...structuredClone(base), ...structuredClone(change.set ?? {}) }
    for (const name of change.omit ?? []) delete root[name]
    return root
}

// The provider fields as a save after the load would store them; a field the load left undefined is absent.
function storedFields(database: unknown, fields: string[]) {
    const record = database as Record<string, unknown>
    return Object.fromEntries(fields.filter(name => record[name] !== undefined).map(name => [name, JSON.parse(JSON.stringify(record[name]))]))
}

function attempt(read: () => unknown) {
    try {
        return read()
    } catch (error) {
        return { thrown: String(error) }
    }
}

// Mirrors the `reverse_proxy` assignments in `requestChatDataMain` for the main model, as `resolvedModel` does.
function storedModel() {
    const db = getDatabase()
    const info = getModelInfo(db.aiModel)
    const reverse = db.aiModel === 'reverse_proxy'
    return {
        id: info.id,
        internalID: reverse ? db.customProxyRequestModel : info.internalID ?? null,
        format: reverse ? db.customAPIFormat : info.format,
        flags: info.flags.map(flag => flagNames[flag] ?? flag),
        parameters: info.parameters,
        endpoint: info.endpoint ?? null,
        keyIdentifier: info.keyIdentifier ?? null,
        provider: info.provider,
        mainImageInput: getModelInfo(db.aiModel).flags.includes(LLMFlags.hasImageInput),
    }
}

async function observeStored(fixture: ProjectionFixture, entry: ProjectionCase, change: ProjectionChange, wire: boolean) {
    const database = normalizeDatabaseDefaults({ ...storedRoot(fixture.baseRoot, change), ...emptyCollections } as unknown as Database)
    for (const name of entry.deleteAfterLoad ?? []) delete (database as unknown as Record<string, unknown>)[name]
    setDatabaseLite(database)
    selectedCharID.set(0)
    tokenizerTape.tokens = {}
    tokenizerTape.strong = {}
    toolTape.replies = []
    toolTape.decodings = {}
    replyQueue = []
    captured.length = 0
    const argument = { formated: structuredClone(fixture.messages), bias: {}, biasString: [], useStreaming: true, tools: [], previewBody: !wire }
    let outcome: unknown
    try {
        const drained = await drain(await requestChatDataMain(argument as never, entry.mode ?? 'model'))
        outcome = wire ? { type: drained.type } : drained
    } catch (error) {
        outcome = { thrown: String(error) }
    }
    return { database, outcome, requests: captured.splice(0) }
}

async function projection(fixture: ProjectionFixture, entry: ProjectionCase, change: ProjectionChange) {
    const preview = await observeStored(fixture, entry, change, false)
    const model = attempt(storedModel)
    const label = attempt(() => getGenerationModelString())
    const sent = await observeStored(fixture, entry, change, true)
    return { stored: storedFields(sent.database, fixture.fields), model, label, preview: preview.outcome, requests: sent.requests, outcome: sent.outcome }
}

type ProjectionResult = Awaited<ReturnType<typeof projection>>

// Keep the full baseline once and store each row's changes, including fields the load leaves absent.
function projectionChanges({ stored, ...observation }: ProjectionResult, baseline: ProjectionResult) {
    const set = Object.fromEntries(Object.entries(stored).filter(([key, value]) => !isDeepStrictEqual(value, baseline.stored[key])))
    const removed = Object.keys(baseline.stored).filter(key => !Object.hasOwn(stored, key))
    return {
        ...Object.fromEntries(Object.entries(observation).filter(([key, value]) =>
            !isDeepStrictEqual(value, baseline[key as keyof ProjectionResult]))),
        storedChanges: { set, removed },
    }
}

const projectionSources = [
    ...requestSources, 'src/ts/model/modellist.ts', 'src/ts/storage/database.svelte.ts', 'src/ts/process/models/modelString.ts',
    'src/ts/process/files/inlays.ts',
]

describe('openai-compatible settings projection', () => {
    it('matches the committed expectations', async () => {
        const set = readOracleCases<ProjectionCase>(lane, 'projection')
        const fixture = JSON.parse(readFileSync(set.casesPath, 'utf8')) as ProjectionFixture
        const results: unknown[] = []
        let baseline: ProjectionResult | undefined
        for (const entry of set.cases) {
            if (entry.emptyDatabase) {
                results.push({ stored: storedFields(normalizeDatabaseDefaults({ ...emptyCollections } as unknown as Database), fixture.fields) })
                continue
            }
            const result = await projection(fixture, entry, entry)
            if (entry.id === 'base') {
                baseline = result
                results.push(result)
                continue
            }
            if (!baseline) throw new Error('Projection cases require a preceding baseline')
            results.push({
                ...projectionChanges(result, baseline),
                ...(entry.twin ? { twin: projectionChanges(await projection(fixture, entry, entry.twin), baseline) } : {}),
            })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: projectionSources })
    })
})
