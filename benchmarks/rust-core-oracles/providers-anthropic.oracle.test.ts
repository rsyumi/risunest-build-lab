import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { readOracleCases, settleOracle, writeVariable, type OracleCase } from './oracleFile'
import { fetchTarget } from './providerFetch'

// This oracle has no mounted UI. Application startup effects remain suspended.
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (_start: () => void) => () => {} }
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

// The batch id is a host boundary and is fixed. The poll delay is a timer: the wrapper in `observe` completes it at once and moves the faked clock.
const sleepTape = vi.hoisted(() => ({ calls: [] as number[], abortAt: 0, controller: null as AbortController | null }))
vi.mock('uuid', async (original) => ({ ...(await original<typeof import('uuid')>()), v4: () => '00000000-0000-4000-8000-000000000001' }))

import { normalizeDatabaseDefaults, setDatabaseLite, getDatabase, setPreset, type Database } from '../../src/ts/storage/database.svelte'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatData, requestChatDataMain, type requestDataResponse } from '../../src/ts/process/request/request'
import { getModelInfo, LLMFlags, LLMFormat, LLMModels, LLMProvider } from '../../src/ts/model/modellist'
import type { LLMModel } from '../../src/ts/model/types'
import { AnthropicModels } from '../../src/ts/model/providers/anthropic'
import { prebuiltPresets } from '../../src/ts/process/templates/templates'
import { getGenerationModelString } from '../../src/ts/process/models/modelString'
import { language } from '../../src/lang'

type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
type Reply = { advanceMs?: number; status?: number; contentType?: string; json?: Json; text?: string; throws?: string; chunks?: ({ utf8: string } | { hex: string })[] }
type Fixture = {
    schema: number
    baseDb: Record<string, Json>
    cases: Case[]
}
type Case = OracleCase & {
    model: string
    mainModel?: string
    db?: Record<string, Json>
    customModels?: Json[]
    messages: Json[]
    stream?: boolean
    // Reads the reply once more for every byte it can be cut after.
    cutEverywhere?: boolean
    maxTokens?: number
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
    // Fixes `Date` for requests that sign with the clock.
    clock?: string
    // The web build sends the request through a proxy: only the body and the preview describe the builder.
    transport?: 'risu-proxy'
    // Aborts the request signal while the poll loop sleeps for the n-th time.
    abortAtSleep?: number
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
    return new Response(JSON.stringify(reply?.json ?? { content: [{ type: 'text', text: 'ok' }] }), {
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
        abortSignal: sleepTape.controller?.signal,
        formated: structuredClone(entry.messages) as never,
        bias: {} as never,
        staticModel: entry.model,
        useStreaming: entry.stream ?? false,
        forceStreaming: entry.stream ?? false,
        maxTokens: entry.maxTokens,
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
type CapturedKey = { adapterKey: string; wireKey: string }
let plainFetchKeyCapture: CapturedKey[] | undefined
let retryCapture: { times: number[]; controller: AbortController } | undefined

beforeEach(() => {
    captured.length = 0
    toolTape.calls.length = 0
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.stubGlobal('fetch', async (input: unknown, init: RequestInit = {}) => {
        const target = await fetchTarget(input)
        if ((init.signal as AbortSignal | undefined)?.aborted) throw new DOMException('This operation was aborted', 'AbortError')
        const body = init.body
        const text = body === undefined || body === null ? null : typeof body === 'string' ? body : new TextDecoder('utf-8', { fatal: true }).decode(body as Uint8Array)
        captured.push({ url: target.url, method: String(init.method ?? 'GET'), headers: headerPairs(init.headers), body: text })
        if (plainFetchKeyCapture) {
            const rawKey = (init.headers as Record<string, unknown> | undefined)?.['x-api-key']
            const wireKey = new Headers(init.headers).get('x-api-key')
            plainFetchKeyCapture.push({ adapterKey: keyKind(rawKey), wireKey: wireKey === null ? 'missing' : keyKind(wireKey) })
        }
        if (retryCapture) {
            retryCapture.times.push(Date.now())
            if (retryCapture.times.length === 8) retryCapture.controller.abort()
        }
        const next = replyQueue.shift()
        if (vi.isFakeTimers()) {
            if (next?.advanceMs) vi.setSystemTime(Date.now() + next.advanceMs)
            // A tape that runs dry would poll for a simulated day; the guard makes it time out instead.
            if (captured.length > 400) vi.setSystemTime(Date.now() + 90_000_000)
        }
        if (next?.throws !== undefined) throw new TypeError(next.throws)
        return makeResponse(next, text !== null && (JSON.parse(text) as { stream?: boolean }).stream === true)
    })
})

afterEach(() => {
    globalThis.fetch = originalFetch
    vi.restoreAllMocks()
})

async function drain(response: requestDataResponse) {
    if (response.type !== 'streaming') {
        const failByServerError = (response as { failByServerError?: boolean }).failByServerError
        return failByServerError === undefined ? { type: response.type, result: response.result as unknown } : { type: response.type, result: response.result as unknown, failByServerError }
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
        return { type: 'streaming', snapshots, error: String(error) }
    }
    return { type: 'streaming', snapshots }
}

async function observe(fixture: Fixture, entry: Case, wire: boolean) {
    configure(fixture, entry)
    toolTape.replies = structuredClone(entry.toolReplies ?? []) as unknown[]
    toolTape.decodings = structuredClone(entry.decodings ?? {}) as Record<string, unknown>
    replyQueue = structuredClone(wire ? entry.replies ?? (entry.reply ? [entry.reply] : []) : [])
    captured.length = 0
    toolTape.calls.length = 0
    sleepTape.calls = []
    sleepTape.abortAt = entry.abortAtSleep ?? 0
    sleepTape.controller = entry.abortAtSleep ? new AbortController() : null
    let outcome: Awaited<ReturnType<typeof drain>> | { type: 'thrown'; error: string }
    if (entry.clock) { vi.useFakeTimers({ toFake: ['Date'] }); vi.setSystemTime(new Date(entry.clock)) }
    const realSetTimeout = globalThis.setTimeout
    // The poll of a batch and the wait before an overloaded stream is requested again.
    const skipped = entry.db?.claudeBatching ? 3000 : entry.stream && entry.db?.antiServerOverloads ? 1000 : 0
    if (skipped) {
        vi.stubGlobal('setTimeout', (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
            if (ms !== skipped) return realSetTimeout(callback, ms, ...args)
            sleepTape.calls.push(ms)
            if (vi.isFakeTimers()) vi.setSystemTime(Date.now() + ms)
            if (sleepTape.abortAt !== 0 && sleepTape.abortAt === sleepTape.calls.length) sleepTape.controller?.abort()
            queueMicrotask(() => callback(...args))
            return 0
        })
    }
    try {
        const response = await requestChatDataMain(requestArgument(entry, !wire) as never, entry.mode ?? 'model', sleepTape.controller?.signal)
        outcome = await drain(response)
    } catch (error) {
        outcome = { type: 'thrown', error: String(error) }
    } finally {
        if (skipped) vi.stubGlobal('setTimeout', realSetTimeout)
        if (entry.clock) vi.useRealTimers()
    }
    return { outcome, requests: captured.splice(0), toolCalls: structuredClone(toolTape.calls), sleeps: [...sleepTape.calls] }
}

// The texts the reply ends with, over every place where the network can cut it in two.
async function cutTexts(fixture: Fixture, entry: Case) {
    const body = Buffer.concat((entry.reply!.chunks ?? []).map(bytesOf))
    const texts = new Set<string>()
    for (let cut = 1; cut < body.length; cut++) {
        const chunks = [body.subarray(0, cut), body.subarray(cut)].map(part => ({ hex: part.toString('hex') }))
        const { outcome } = await observe(fixture, { ...entry, reply: { ...entry.reply, chunks } }, true)
        if (!('snapshots' in outcome)) throw new Error(`${entry.id}: no stream`)
        texts.add(outcome.snapshots.at(-1)!['0'])
    }
    return [...texts]
}

const lane = 'providers/anthropic'
const readSet = <C extends OracleCase>(set: string) => {
    const loaded = readOracleCases<C>(lane, set)
    return { ...loaded, file: JSON.parse(readFileSync(loaded.casesPath, 'utf8')) as Fixture }
}

const requestSources = [
    'src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts', 'src/ts/process/request/additionalParams.ts',
    'src/ts/process/request/anthropic.ts', 'src/ts/util.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/model/types.ts',
]
const replySources = [...requestSources, 'src/ts/process/templates/jsonSchema.ts']

describe('Anthropic request bytes', () => {
    it('matches the committed expectations', async () => {
        const set = readSet<Case>('requests')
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
                outcome: sent.outcome.type === 'streaming' ? { type: 'streaming' } : sent.outcome.type === 'thrown' ? sent.outcome : { type: sent.outcome.type },
            })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: requestSources })
    })

    it('matches the committed response expectations', async () => {
        const set = readSet<Case>('responses')
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const sent = await observe(fixture, entry, true)
            results.push({ httpError: language.errors.httpError, model: resolvedModel(entry), requests: sent.requests, toolCalls: sent.toolCalls, outcome: sent.outcome })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: replySources })
    })

    it('matches the committed stream expectations', async () => {
        const set = readSet<Case>('streams')
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const sent = await observe(fixture, entry, true)
            results.push({
                model: resolvedModel(entry), requests: sent.requests, toolCalls: sent.toolCalls, outcome: sent.outcome,
                ...(entry.cutEverywhere && { cuts: await cutTexts(fixture, entry) }),
            })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: replySources })
    })

    it('matches the committed Bedrock expectations', async () => {
        const set = readSet<Case>('bedrock')
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const preview = await observe(fixture, entry, false)
            const model = resolvedModel(entry)
            const sent = await observe(fixture, entry, true)
            results.push({
                httpError: language.errors.httpError, model, preview: preview.outcome, requests: sent.requests, toolCalls: sent.toolCalls, outcome: sent.outcome,
            })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: replySources })
    })

    it('matches the committed batching expectations', async () => {
        const set = readSet<Case>('batching')
        const fixture = set.file as Fixture
        const results: unknown[] = []
        for (const entry of set.cases) {
            const preview = await observe(fixture, entry, false)
            const sent = await observe(fixture, entry, true)
            results.push({ model: resolvedModel(entry), preview: preview.outcome, requests: sent.requests, sleeps: sent.sleeps, outcome: sent.outcome })
        }
        settleOracle(set, results, { generator: import.meta.url, tsSources: replySources })
    })
})

const catalogSources = ['src/ts/model/modellist.ts', 'src/ts/model/providers/anthropic.ts', 'src/ts/model/types.ts']
const record = ({ id, name, shortName, internalID, provider, format, flags, tokenizer }: LLMModel) =>
    ({ id, name, shortName, internalID, provider, format, flags, tokenizer })

it('checks the generated static model catalog', () => {
    const set = readOracleCases<OracleCase>(lane, 'catalog')
    const normal = normalizeDatabaseDefaults({} as Database)
    const custom = { ...normal, enableCustomFlags: true, customFlags: [LLMFlags.hasPrefill, LLMFlags.hasImageInput] }
    const bedrock = LLMModels.filter(model => model.format === LLMFormat.AWSBedrockClaude)
    const generated = [...AnthropicModels, ...bedrock].map(entry => getModelInfo(entry.id, normal))
    const models = [...generated, getModelInfo('ollama-hosted', normal), getModelInfo('reverse_proxy', normal)]
    const format = (model: LLMModel) => {
        const variant = Object.entries(LLMFormat).find(([, value]) => value === model.format)?.[0]
        if (!variant) throw new Error('Unmapped catalog format: ' + model.format)
        return variant
    }
    const provider = (model: LLMModel) => {
        if (model.provider === LLMProvider.AWS) return 'Aws'
        if (model.provider === LLMProvider.Anthropic) return 'Anthropic'
        throw new Error('Unmapped catalog provider: ' + model.provider)
    }
    const string = (value: string | undefined) => value === undefined ? 'None' : 'Some(' + JSON.stringify(value) + ')'
    const array = (value: readonly string[]) => '&[' + value.join(', ') + ']'
    const code = [
        '// Generated by the Anthropic provider oracle.',
        'use super::{Entry, Provider};',
        'use risunest_ir::provider::{LlmFlag, LlmFormat};',
        '',
        'pub(super) const ENTRIES: &[Entry] = &[',
        ...generated.flatMap(model => [
            '    Entry {',
            '        id: ' + JSON.stringify(model.id) + ', name: ' + JSON.stringify(model.name) + ',',
            '        short_name: ' + string(model.shortName === model.name ? undefined : model.shortName) +
                ', internal_id: ' + string(model.internalID === model.id ? undefined : model.internalID) + ',',
            '        provider: Provider::' + provider(model) + ', format: LlmFormat::' + format(model) + ', tokenizer: ' + model.tokenizer + ',',
            '        flags: ' + array(model.flags.map(flag => {
                const name = flagNames[flag]
                if (!name) throw new Error('Unmapped catalog flag: ' + flag)
                return 'LlmFlag::' + name[0].toUpperCase() + name.slice(1)
            })) + ',',
            '        parameters: ' + array(model.parameters.map(name => JSON.stringify(name))) + ', key_identifier: ' + string(model.keyIdentifier) + ',',
            '    },',
        ]),
        '];',
        '',
    ].join('\n')
    const artifact = resolve(set.root, 'crates/core/providers/src/catalog/anthropic.rs')
    if (process.env[writeVariable] === '1') writeFileSync(artifact, code)
    else expect(readFileSync(artifact, 'utf8').replaceAll('\r\n', '\n')).toBe(code)
    const entries = models.map(model => ({
        record: record(model),
        flags: getModelInfo(model.id, custom).flags,
        parameters: model.parameters,
    }))
    settleOracle(set, [{ entries }], { generator: import.meta.filename, tsSources: [...catalogSources, 'src/ts/storage/database.svelte.ts'] })
})

type ProjectCase = OracleCase & {
    db?: Record<string, Json>
    omit?: string[]
    key?: 'proxy'
    captureKey?: boolean
    retry?: 'ordinary' | 'overload'
}
const projectionKeys = { claudeAPIKey: 'synthetic-an1-claude-key', proxyKey: 'synthetic-an1-proxy-key' }
function keyKind(value: unknown) {
    if (value === projectionKeys.claudeAPIKey) return 'claude'
    if (value === projectionKeys.proxyKey) return 'proxy'
    if (value === undefined) return 'missing'
    if (value === null) return 'null'
    if (value === 'undefined') return 'literal-undefined'
    if (value === 'null') return 'literal-null'
    if (value === '') return 'empty'
    if (value === 42 || value === '42') return 'primitive'
    if (typeof value === 'object') return 'container'
    throw new Error('Unexpected credential value in synthetic fixture')
}

it('records stored Claude projection and shared retry behavior', async () => {
    const set = readOracleCases<ProjectCase>(lane, 'project')
    const file = JSON.parse(readFileSync(set.casesPath, 'utf8')) as { fields: string[]; messages: Json[] }
    const pick = (database: Database) => {
        const root = database as unknown as Record<string, unknown>
        return Object.fromEntries(file.fields.flatMap(field => {
            if (root[field] === undefined) return []
            return [[field, field in projectionKeys ? keyKind(root[field]) : root[field]]]
        }))
    }
    const defaults = pick(normalizeDatabaseDefaults({} as Database))
    const results: unknown[] = []
    let base: Record<string, unknown> = {}
    for (const entry of set.cases) {
        const database = normalizeDatabaseDefaults({ ...projectionKeys } as unknown as Database)
        setPreset(database, structuredClone(prebuiltPresets.OAI2))
        const root = database as unknown as Record<string, unknown>
        Object.assign(root, entry.db ?? {})
        for (const field of entry.omit ?? []) delete root[field]
        if (entry.key) root.proxyKey = projectionKeys.proxyKey
        const normalized = normalizeDatabaseDefaults(database)
        if (entry.retry) normalized.usePlainFetch = true
        setDatabaseLite(normalized)
        selectedCharID.set(0)
        const argument = { formated: structuredClone(file.messages), bias: {}, tools: [], useStreaming: false }
        const stored = pick(getDatabase())
        if (entry.id === 'default-sonnet') base = stored
        const changes = {
            set: Object.fromEntries(Object.entries(stored).filter(([key, value]) => JSON.stringify(value) !== JSON.stringify(base[key]))),
            removed: Object.keys(base).filter(key => !(key in stored)),
        }
        if (entry.retry) {
            const controller = new AbortController()
            const times: number[] = []
            captured.length = 0
            retryCapture = { times, controller }
            const error = entry.retry === 'overload' ? 'overload' : 'unavailable'
            replyQueue = Array.from({ length: 8 }, () => ({ status: 503, json: { error } }))
            vi.useFakeTimers({ toFake: ['Date'] })
            vi.setSystemTime(0)
            const realTimer = globalThis.setTimeout
            vi.stubGlobal('setTimeout', (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
                if (ms !== 1000) return realTimer(callback, ms, ...args)
                vi.setSystemTime(Date.now() + ms)
                queueMicrotask(() => callback(...args))
                return 0
            })
            try {
                const result = await requestChatData(argument as never, 'model', controller.signal)
                expect(result.type).toBe('fail')
                expect(times.length).toBeGreaterThan(0)
                results.push({
                    changes, attempts: times.length, waits: times.slice(1).map((time, index) => time - times[index]),
                    terminalWait: Date.now() - times[times.length - 1], capped: controller.signal.aborted,
                })
            } finally {
                retryCapture = undefined
                vi.stubGlobal('setTimeout', realTimer)
                vi.useRealTimers()
            }
            continue
        }
        const result = await requestChatDataMain({ ...argument, previewBody: true } as never, 'model')
        if (result.type !== 'success') throw new Error('Preview failed: ' + result.type)
        if (typeof result.result !== 'string') throw new Error('Expected a JSON preview')
        const preview = JSON.parse(result.result)
        const key = keyKind(preview.headers['x-api-key'])
        delete preview.headers['x-api-key']
        let keyCapture: CapturedKey | undefined
        if (entry.captureKey) {
            // Enter the real globalFetch direct adapter and intercept only its final Fetch call.
            setDatabaseLite({ ...getDatabase(), usePlainFetch: true })
            const values: CapturedKey[] = []
            plainFetchKeyCapture = values
            replyQueue = [{ json: { content: [{ type: 'text', text: 'ok' }] } }]
            try {
                const response = await requestChatDataMain({ ...argument, formated: structuredClone(file.messages) } as never, 'model')
                expect(response.type).toBe('success')
                expect(values).toHaveLength(1)
                keyCapture = values[0]
            } finally {
                plainFetchKeyCapture = undefined
                captured.length = 0
            }
        }
        results.push({
            ...(entry.id === 'default-sonnet' ? { defaults, stored } : { changes }),
            label: getGenerationModelString(), preview, key,
            ...keyCapture,
        })
    }
    settleOracle(set, results, { generator: import.meta.filename, tsSources: [
        ...requestSources, ...catalogSources, 'src/ts/storage/database.svelte.ts', 'src/ts/process/templates/templates.ts', 'src/ts/process/models/modelString.ts',
    ] })
})

type CloudCase = Case & { format: number }
type CloudFixture = Fixture & { fields: { messages: string[]; chat: string[]; offered: string[] } }

it('matches the committed Ollama Cloud expectations', async () => {
    const set = readSet<CloudCase>('cloud')
    const fixture = set.file as CloudFixture
    const fields = [...new Set([...fixture.fields.messages, ...fixture.fields.chat, ...fixture.fields.offered])]
    const pick = (database: Database) => {
        const root = database as unknown as Record<string, unknown>
        return Object.fromEntries(fields.flatMap(field => root[field] === undefined ? [] : [[field, root[field]]]))
    }
    const results: unknown[] = []
    for (const [index, entry] of set.cases.entries()) {
        configure(fixture, entry)
        const stored = pick(getDatabase())
        // Mirrors the model `requestOllama` hands to `requestClaude` (format 2) or `requestOpenAI` (format 0).
        const model = {
            internalID: getDatabase().ollamaCloudModel,
            parameters: entry.format === LLMFormat.Anthropic ? ['temperature', 'top_k', 'top_p'] : getModelInfo(entry.model).parameters,
        }
        const preview = await observe(fixture, entry, false)
        const sent = await observe(fixture, entry, true)
        results.push({
            ...(index === 0 ? { defaults: pick(normalizeDatabaseDefaults({} as Database)) } : {}),
            // `sendChat` records `getGenerationModelString()` unless the reply names its model, which these replies do not.
            stored, model, label: getGenerationModelString(), preview: preview.outcome, requests: sent.requests,
            outcome: sent.outcome.type === 'thrown' ? sent.outcome : { type: sent.outcome.type },
        })
    }
    settleOracle(set, results, { generator: import.meta.url, tsSources: [
        ...requestSources, 'src/ts/process/request/openAI/requests.ts', 'src/ts/model/modellist.ts', 'src/ts/process/models/modelString.ts',
        'src/ts/storage/database.svelte.ts',
    ] })
})
