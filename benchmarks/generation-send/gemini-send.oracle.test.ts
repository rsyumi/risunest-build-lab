import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { get } from 'svelte/store'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})
vi.mock('../../src/ts/process/luaRuntime', async original => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))
vi.mock('@mlc-ai/web-tokenizers', async original => {
    await original()
    return { ...(globalThis as { tokenizers?: object }).tokenizers }
})

import { getModelInfo, LLMFormat, LLMProvider, LLMTokenizer } from '../../src/ts/model/modellist'
import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { precomputedResponseVariants } from '../../src/ts/responseVariants'
import { getDatabase, type Message } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    writeFreshCapture,
} from './openaiOracleSupport'
import { recordBodyIntercepters } from './bodyIntercepterOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const endpoint = 'https://generativelanguage.googleapis.com/v1beta/models/'
const directKey = 'synthetic-gemini-key-4c82'
const priorAlternate = 'Synthetic unselected Gemini alternative.'
const priorReply = 'First answer.'
const thought = 'Synthetic Gemini thought.'
const partialText = 'Synthetic partial 한글 🦊.'
const streamedTail = ' Synthetic final segment.'
const bufferedText = 'Synthetic first part.\n\nSynthetic second part.'
const withThought = (text: string) => `<Thoughts>\n\n${thought}\n\n</Thoughts>\n\n${text}`

type Profile = {
    id: string
    model: string
    label: string
    mode: 'buffered' | 'completed-stream' | 'stopped-stream'
    thinkingBudget?: number
    countApi?: boolean
    overload?: boolean
    error?: boolean
}

const profiles: Profile[] = [
    { id: 'flash-latest-buffered', model: 'gemini-flash-latest', label: 'Gemini Flash Latest', mode: 'buffered' },
    { id: 'flash-lite-latest-stream', model: 'gemini-flash-lite-latest', label: 'Gemini Flash Lite Latest', mode: 'completed-stream' },
    { id: 'flash-latest-stop', model: 'gemini-flash-latest', label: 'Gemini Flash Latest', mode: 'stopped-stream' },
    { id: 'flash-lite-2.5-buffered', model: 'gemini-2.5-flash-lite', label: 'Gemini Flash Lite 2.5', mode: 'buffered', thinkingBudget: 512 },
    { id: 'flash-2.5-overload-stream', model: 'gemini-2.5-flash', label: 'Gemini Flash 2.5', mode: 'completed-stream', thinkingBudget: 768, overload: true },
    { id: 'flash-lite-latest-error', model: 'gemini-flash-lite-latest', label: 'Gemini Flash Lite Latest', mode: 'buffered', error: true },
    { id: 'flash-latest-count-api', model: 'gemini-flash-latest', label: 'Gemini Flash Latest', mode: 'buffered', countApi: true },
    { id: 'flash-lite-latest-count-api-stream', model: 'gemini-flash-lite-latest', label: 'Gemini Flash Lite Latest', mode: 'completed-stream', countApi: true },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Part = { text: string; thought?: boolean }
type Reply = { status: number; contentType: string; body: string; utf8ChunkEndOffsets?: number[]; held?: boolean }

function response(parts: Part[], finishReason?: string) {
    return {
        candidates: [{ content: { role: 'model', parts }, ...(finishReason ? { finishReason } : {}) }],
        modelVersion: 'synthetic-gemini-upstream-label',
    }
}

function replyFor(entry: Profile, attempt: number): Reply {
    if (entry.overload && attempt === 1) {
        return {
            status: 429, contentType: 'application/json',
            body: JSON.stringify({ error: { code: 429, message: 'Synthetic quota.', status: 'RESOURCE_EXHAUSTED' } }),
        }
    }
    if (entry.error) {
        return {
            status: 403, contentType: 'application/json',
            body: JSON.stringify({ error: { code: 403, message: 'Synthetic permission denied.', status: 'PERMISSION_DENIED' } }),
        }
    }
    const reflection = { text: thought, thought: true }
    if (entry.mode === 'buffered') {
        return {
            status: 200, contentType: 'application/json',
            body: JSON.stringify({
                ...response([reflection, { text: 'Synthetic first part.' }, { text: 'Synthetic second part.' }], 'STOP'),
                usageMetadata: { promptTokenCount: 888, candidatesTokenCount: 777, totalTokenCount: 1665 },
            }),
        }
    }

    const encodeEvent = (value: unknown) => `data: ${JSON.stringify(value)}\r\n\r\n`
    const first = encodeEvent(response([reflection, { text: partialText }]))
    const firstBytes = new TextEncoder().encode(first)
    const splitEmoji = firstBytes.indexOf(0xf0) + 2
    const held = entry.mode === 'stopped-stream'
    return {
        status: 200, contentType: 'text/event-stream',
        body: first + (held ? '' : encodeEvent({
            ...response([{ text: streamedTail }], 'STOP'),
            usageMetadata: { promptTokenCount: 888, candidatesTokenCount: 777, totalTokenCount: 1665 },
        })),
        utf8ChunkEndOffsets: [splitEmoji, firstBytes.length],
        held,
    }
}

function fixtureResponse(reply: Reply, signal?: AbortSignal) {
    const init = { status: reply.status, headers: { 'content-type': reply.contentType } }
    if (!reply.utf8ChunkEndOffsets) return new Response(reply.body, init)
    const bytes = new TextEncoder().encode(reply.body)
    return new Response(new ReadableStream<Uint8Array>({
        start(stream) {
            let offset = 0
            for (const end of [...reply.utf8ChunkEndOffsets!, bytes.length]) {
                if (end > offset) stream.enqueue(bytes.subarray(offset, end))
                offset = end
            }
            if (reply.held) signal?.addEventListener('abort', () => stream.error(signal.reason), { once: true })
            else stream.close()
        },
    }), init)
}

function bodyText(body: RequestInit['body']) {
    if (typeof body === 'string') return body
    if (ArrayBuffer.isView(body)) return new TextDecoder().decode(body)
    throw new Error('Expected a serialized Gemini request')
}

it('captures stock direct Gemini from real Send, including persistence, Stop and provider failures', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    const gemma = new Uint8Array(readFileSync('public/token/gemma/gemma4.json'))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM's document URL cannot load the library's Node-path WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(gemma.buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const cases = []
    let gemmaAssetLoads = 0
    for (const entry of profiles) {
        const streaming = entry.mode !== 'buffered'
        const stopped = entry.mode === 'stopped-stream'
        const label = `stock-gemini-${entry.id}`
        const messages = (base.messages as Message[]).map(message => message.data === priorReply
            ? precomputedResponseVariants(message, [message.data, priorAlternate]) : message)
        const runtime = await installCase(databaseFor(base, {
            root: {
                google: { accessToken: directKey, projectId: '' }, googleClaudeTokenizing: entry.countApi ?? false,
                usePlainFetch: true, useStreaming: streaming, requestRetrys: 1, antiServerOverloads: entry.overload ?? false,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off', streamGeminiThoughts: false,
            },
            preset: {
                aiModel: entry.model, forceReplaceUrl: 'https://synthetic-gemini-proxy.invalid/v1/chat/completions',
                mainPrompt: `Synthetic Gemini ${entry.id} {{metadata::modelname}} / {{metadata::modelinternalid}}.`,
                temperature: 37, top_p: 0.72, top_k: 31, frequencyPenalty: 13, PresensePenalty: -20,
                reasonEffort: 0, thinkingTokens: entry.thinkingBudget ?? null,
            },
            messages,
        }), label, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const effective = getDatabase()
        expect(effective.google.accessToken, entry.id).toBe(directKey)
        expect(effective.googleClaudeTokenizing, entry.id).toBe(entry.countApi ?? false)
        expect(getModelInfo(effective.aiModel, effective), entry.id).toMatchObject({
            id: entry.model, internalID: entry.model, name: entry.label, format: LLMFormat.GoogleCloud,
            provider: LLMProvider.GoogleCloud, tokenizer: LLMTokenizer.GoogleCloud,
        })
        const database = await storedRecords()
        const before = (await storedConversation()).message
        const generationUrl = `${endpoint}${entry.model}:${streaming ? 'streamGenerateContent' : 'generateContent'}?key=${directKey}${streaming ? '&alt=sse' : ''}`
        const countUrl = `${endpoint}${entry.model}:countTokens?key=${directKey}`
        const requests: { url: string; method: string; contentType: string; authorization: string; body: string; reply: Reply }[] = []
        const counts: { url: string; method: string; body: string; totalTokens: number }[] = []
        const unexpected: string[] = []
        let transportSignal: AbortSignal | undefined
        // Replies and the tokenizer model are injected at fetch. No request can leave this harness.
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url === '/token/gemma/gemma4.json') {
                gemmaAssetLoads++
                return new Response(gemma)
            }
            if (url === countUrl && entry.countApi) {
                const body = bodyText(init?.body)
                const text: string = JSON.parse(body).contents[0].parts[0].text
                const totalTokens = Math.max(1, Math.ceil(text.length / 5))
                counts.push({ url, method: init?.method ?? '', body, totalTokens })
                return Response.json({ totalTokens })
            }
            if (url !== generationUrl) {
                unexpected.push(new URL(url, globalThis.location.href).pathname)
                throw new Error('Unexpected stock Gemini fixture destination')
            }
            const headers = new Headers(init?.headers)
            const reply = replyFor(entry, requests.length + 1)
            requests.push({
                url, method: init?.method ?? '', contentType: headers.get('content-type') ?? '',
                authorization: headers.get('authorization') ?? '', body: bodyText(init?.body), reply,
            })
            transportSignal = init?.signal ?? undefined
            return fixtureResponse(reply, transportSignal)
        })
        const abort = new AbortController()
        const reservation = stopped ? reserveGeneration(() => abort.abort()) : null
        if (stopped && !reservation) throw new Error('Could not reserve the stopped Gemini test')
        const alerts = observeAlerts()
        resetScriptCache()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false, signal: abort.signal }, reservation ?? undefined)
        let stoppedBeforeCleanup: boolean | undefined
        let returned: boolean
        let ended: number
        try {
            if (stopped) {
                await vi.waitFor(() => expect(runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data).toBe(withThought(partialText)), { timeout: 10_000 })
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable in the Gemini harness')
                stop()
            }
            returned = await pending
            stoppedBeforeCleanup = transportSignal?.aborted
            await runtime.flushPendingDataLocally(`${label}-result`)
            ended = Date.now()
            await alerts.drain()
        } finally {
            abort.abort()
            await pending.catch(() => {})
            reservation?.release()
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        expect(unexpected, entry.id).toEqual([])
        expect(returned, entry.id).toBe(!stopped && !entry.error)
        if (stopped) expect(stoppedBeforeCleanup, entry.id).toBe(true)
        expect(requests, entry.id).toHaveLength(entry.overload || entry.error ? 2 : 1)
        for (const request of requests) {
            expect(request, entry.id).toMatchObject({
                url: generationUrl, method: 'POST', authorization: '', contentType: 'application/json',
            })
            for (const hidden of [directKey, String(base.preset.proxyKey), priorAlternate]) expect(request.body, entry.id).not.toContain(hidden)
            const body = JSON.parse(request.body)
            expect(body.generation_config, entry.id).toMatchObject({
                maxOutputTokens: 64,
                thinkingConfig: {
                    ...(entry.thinkingBudget === undefined ? { thinkingLevel: 'low' } : { thinkingBudget: entry.thinkingBudget }),
                    includeThoughts: true,
                },
            })
            expect(body.systemInstruction.parts[0].text, entry.id).toContain(`Synthetic Gemini ${entry.id} ${entry.label} / ${entry.model}.`)
            expect(body.contents, entry.id).toContainEqual({ role: 'model', parts: [{ text: priorReply }] })
        }
        if (entry.countApi) {
            expect(counts.length, entry.id).toBeGreaterThan(0)
            expect(counts.every(count => count.method === 'POST'), entry.id).toBe(true)
        }
        const saved = (await storedConversation()).message
        expect(saved.slice(0, before.length), entry.id).toEqual(before)
        expect(saved, entry.id).toHaveLength(before.length + (entry.error ? 0 : 1))
        const output = entry.error ? null : outputObservation(saved.at(-1), started, ended)
        if (entry.error) {
            expect(alerts.shown, entry.id).toEqual([
                expect.objectContaining({ type: 'error', msg: expect.stringContaining('Synthetic permission denied.') }),
            ])
        } else {
            expect(alerts.shown, entry.id).toEqual([])
            const text = stopped ? partialText : streaming ? partialText + streamedTail : bufferedText
            expect(output, entry.id).toMatchObject({
                role: 'char', text: withThought(text), generationInfo: { model: entry.model },
                timeWithinSend: true, chatIdIsGenerationId: true,
            })
        }
        if (stopped) {
            const reopened = createPersistentDataStore()
            await reopened.open()
            expect((await reopened.readConversation('character', 'conversation'))?.value.message, entry.id).toEqual(saved)
        }
        cases.push({
            id: entry.id,
            result: {
                database, requests, output, alerts: alerts.shown, returned, stopped, priorAlternativesPreserved: true,
                tokenizer: { kind: entry.countApi ? 'google-count-api' : 'gemma', counts },
            },
        })
    }
    expect(gemmaAssetLoads).toBe(1)
    writeFreshCapture('RISUNEST_STOCK_GEMINI_SEND_ORACLE', { schema: 1, cases })
}, 120000)

it('records the body interceptor and response metadata rounds of stock Gemini from real Send', async () => {
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(readFileSync('public/token/gemma/gemma4.json')).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const model = 'gemini-flash-latest'
    const usageMetadata = { promptTokenCount: 11, candidatesTokenCount: 5, totalTokenCount: 16 }
    const modelStatus = { state: 'SYNTHETIC_ACTIVE' }
    const candidate = (text: string | null, finishReason?: string) => ({ candidates: [{
        content: { role: 'model', parts: text === null ? [] : [{ text }] }, ...(finishReason ? { finishReason } : {}) }] })
    const event = (value: unknown) => `data: ${JSON.stringify(value)}\r\n\r\n`
    expect(await recordBodyIntercepters({
        set: 'gemini', key: directKey, requestLabels: ['gemini_base', 'gemini_base_stream'],
        url: streaming => `${endpoint}${model}:${streaming ? 'streamGenerateContent' : 'generateContent'}?key=${directKey}${streaming ? '&alt=sse' : ''}`,
        overrides: streaming => ({
            root: {
                google: { accessToken: directKey, projectId: '' }, googleClaudeTokenizing: false, usePlainFetch: true, useStreaming: streaming,
                requestRetrys: 1, antiServerOverloads: false, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
                streamGeminiThoughts: false,
            },
            preset: {
                aiModel: model, forceReplaceUrl: 'https://synthetic-gemini-proxy.invalid/v1/chat/completions',
                mainPrompt: 'Synthetic intercepted main 한글 🦊.', temperature: 37, top_p: 0.72, top_k: 31, frequencyPenalty: 13,
                PresensePenalty: -20, reasonEffort: 0, thinkingTokens: null,
            },
        }),
        replies: {
            content: { status: 200, contentType: 'application/json', body: JSON.stringify({
                ...candidate('Synthetic intercepted reply 한글 🦊.', 'STOP'), usageMetadata, promptFeedback: { safetyRatings: [] } }) },
            empty: { status: 200, contentType: 'application/json', body: JSON.stringify({ ...candidate(null, 'STOP'), usageMetadata, modelStatus }) },
            quota: { status: 429, contentType: 'application/json',
                body: JSON.stringify({ error: { code: 429, message: 'Synthetic quota.', status: 'RESOURCE_EXHAUSTED' } }) },
            stream: { status: 200, contentType: 'text/event-stream', body: event({ ...candidate('Synthetic intercepted '), modelStatus })
                + event({ ...candidate('stream 한글 🦊.', 'STOP'), usageMetadata }) },
        },
        assets: { '/token/gemma/gemma4.json': 'public/token/gemma/gemma4.json' },
        activateRoots: () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        },
        generator: 'benchmarks/generation-send/gemini-send.oracle.test.ts',
        tsSources: ['src/ts/process/request/google.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)
