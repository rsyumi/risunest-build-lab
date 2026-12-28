import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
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
const endpoint = 'https://api.openai.com/v1/responses'
const directKey = 'sk-synthetic-stock-responses-821c'
const proxyKey = String(base.preset.proxyKey)
const priorAlternate = 'Synthetic unselected prior alternative.'
const priorReply = 'First answer.'
const reason = 'Synthetic reasoning summary.'
const completeText = 'Synthetic Responses output.'
const partialText = 'Synthetic partial 한글 🦊.'
const withReason = (text: string) => `<Thoughts>\n\n${reason}\n\n</Thoughts>\n${text}`

const profiles = [
    { id: 'gpt-4.1-mini-buffered', mode: 'buffered', model: 'gpt41-mini-response-api', wire: 'gpt-4.1-mini', label: 'GPT 4.1 Mini (Response API)' },
    { id: 'gpt-5.5-buffered', mode: 'buffered', model: 'gpt-5.5-response-api', wire: 'gpt-5.5', label: 'GPT 5.5 (Response API)', effort: 'xhigh' },
    { id: 'gpt-5-mini-stream', mode: 'completed-stream', model: 'gpt-5-mini-response-api', wire: 'gpt-5-mini', label: 'GPT 5 Mini (Response API)', effort: 'high' },
    { id: 'gpt-5.5-stop', mode: 'stopped-stream', model: 'gpt-5.5-response-api', wire: 'gpt-5.5', label: 'GPT 5.5 (Response API)', effort: 'xhigh' },
] as const

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

function response(text: string, thinking: boolean) {
    return {
        id: 'resp_synthetic', model: 'synthetic-upstream-label', status: 'completed',
        output: [
            ...(thinking ? [{ type: 'reasoning', summary: [{ type: 'summary_text', text: reason }] }] : []),
            { type: 'message', role: 'assistant', content: [{ type: 'output_text', text, annotations: [] }], status: 'completed' },
        ],
    }
}

function sse(type: string, fields: Record<string, unknown>) {
    return `event: ${type}\r\ndata: ${JSON.stringify({ type, ...fields })}\r\n\r\n`
}

function streamingReply(held: boolean, signal?: AbortSignal) {
    const encoder = new TextEncoder()
    const text = sse('response.output_text.delta', { delta: partialText })
    const bytes = encoder.encode(text)
    const split = bytes.indexOf(0xf0) + 2
    return new Response(new ReadableStream<Uint8Array>({
        start(stream) {
            stream.enqueue(encoder.encode(sse('response.reasoning_summary_text.delta', { delta: reason })))
            stream.enqueue(bytes.subarray(0, split))
            stream.enqueue(bytes.subarray(split))
            if (held) {
                signal?.addEventListener('abort', () => stream.error(signal.reason), { once: true })
            } else {
                stream.enqueue(encoder.encode(sse('response.completed', { response: response(completeText, true) })))
                stream.close()
            }
        },
    }), { headers: { 'content-type': 'text/event-stream' } })
}

it('captures stock OpenAI Responses through real Send and keeps the stopped partial after reopen', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    const results = []
    for (const entry of profiles) {
        const streaming = entry.mode !== 'buffered'
        const stopped = entry.mode === 'stopped-stream'
        const thinking = 'effort' in entry
        const messages = (base.messages as Message[]).map(message => message.data === priorReply
            ? precomputedResponseVariants(message, [message.data, priorAlternate]) : message)
        const runtime = await installCase(databaseFor(base, {
            root: {
                openAIKey: directKey, usePlainFetch: true, useStreaming: streaming, requestRetrys: 2,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            },
            preset: {
                aiModel: entry.model, openAIKey: 'sk-synthetic-inactive-responses-preset',
                forceReplaceUrl: 'https://synthetic-responses-proxy.invalid/v1/responses',
                mainPrompt: 'Synthetic Responses catalog {{metadata::modelname}} / {{metadata::modelinternalid}}.',
                temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20, reasonEffort: 3, verbosity: 0,
            },
            messages,
        }), `stock-openai-responses-${entry.id}`, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const effective = getDatabase()
        expect(effective.openAIKey, entry.id).toBe(directKey)
        expect(effective.proxyKey, entry.id).toBe(proxyKey)
        expect(getModelInfo(effective.aiModel, effective), entry.id).toMatchObject({
            id: entry.model, internalID: entry.wire, name: entry.label, format: LLMFormat.OpenAIResponseAPI,
            provider: LLMProvider.OpenAI, tokenizer: LLMTokenizer.tiktokenO200Base,
        })
        const database = await storedRecords()
        const before = (await storedConversation()).message
        const priorAlternatives = before.find(message => message.data === priorReply)?.responseVariants?.candidates
        expect(priorAlternatives?.map(candidate => candidate.messages[0].data), entry.id).toEqual([priorReply, priorAlternate])

        const requests: { url: string; method: string; authorization: string; contentType: string; body: string }[] = []
        const unexpected: string[] = []
        let transportSignal: AbortSignal | undefined
        // Intercept in memory. The harness has no loopback allowance and the shared browser/socket guards stay installed.
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url !== endpoint) {
                unexpected.push(url)
                throw new Error('Unexpected stock Responses fixture destination')
            }
            const headers = new Headers(init?.headers)
            const body = init?.body
            if (typeof body !== 'string' && !ArrayBuffer.isView(body)) throw new Error('Expected serialized Responses request')
            requests.push({
                url, method: init?.method ?? '', authorization: headers.get('authorization') ?? '',
                contentType: headers.get('content-type') ?? '', body: typeof body === 'string' ? body : new TextDecoder().decode(body),
            })
            transportSignal = init?.signal ?? undefined
            return streaming ? streamingReply(stopped, transportSignal) : Response.json(response(completeText, thinking))
        })
        const abort = new AbortController()
        const reservation = stopped ? reserveGeneration(() => abort.abort()) : null
        if (stopped && !reservation) throw new Error('Could not reserve the stopped Responses test')
        const alerts = observeAlerts()
        resetScriptCache()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false, signal: abort.signal }, reservation ?? undefined)
        let stoppedBeforeCleanup: boolean | undefined
        let returned: boolean
        let ended: number
        try {
            if (stopped) {
                await vi.waitFor(() => expect(runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data).toBe(withReason(partialText)), { timeout: 10_000 })
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable in the Responses harness')
                stop()
            }
            returned = await pending
            stoppedBeforeCleanup = transportSignal?.aborted
            await runtime.flushPendingDataLocally(`stock-openai-responses-${entry.id}-result`)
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
        expect(alerts.shown, entry.id).toEqual([])
        expect(returned, entry.id).toBe(!stopped)
        if (stopped) expect(stoppedBeforeCleanup, entry.id).toBe(true)
        expect(requests, entry.id).toHaveLength(1)
        const [request] = requests
        expect(request, entry.id).toMatchObject({
            url: endpoint, method: 'POST', authorization: `Bearer ${directKey}`, contentType: 'application/json',
        })
        for (const value of [directKey, proxyKey, priorAlternate]) expect(request.body, entry.id).not.toContain(value)
        const body = JSON.parse(request.body)
        expect(body, entry.id).toMatchObject({ model: entry.wire, store: false, stream: streaming, max_output_tokens: 64, temperature: 0.37, top_p: 0.72 })
        expect(body.input, entry.id).toContainEqual(expect.objectContaining({
            role: thinking ? 'developer' : 'system',
            content: [expect.objectContaining({
                type: 'input_text', text: expect.stringContaining(`Synthetic Responses catalog ${entry.label} / ${entry.wire}.`),
            })],
        }))
        expect(body.input, entry.id).toContainEqual({
            type: 'message', role: 'assistant', status: 'completed',
            content: [{ type: 'output_text', text: priorReply, annotations: [] }],
        })
        if (thinking) expect(body, entry.id).toMatchObject({ reasoning: { effort: entry.effort, summary: 'auto' }, text: { verbosity: 'low' } })
        else {
            expect(body, entry.id).not.toHaveProperty('reasoning')
            expect(body, entry.id).not.toHaveProperty('text')
        }
        for (const field of ['messages', 'frequency_penalty', 'presence_penalty', 'n', 'tools']) expect(body, entry.id).not.toHaveProperty(field)
        const saved = (await storedConversation()).message
        expect(saved.slice(0, before.length), entry.id).toEqual(before)
        expect(saved, entry.id).toHaveLength(before.length + 1)
        const output = outputObservation(saved.at(-1), started, ended)
        expect(output, entry.id).toMatchObject({
            role: 'char', text: thinking ? withReason(stopped ? partialText : completeText) : completeText,
            generationInfo: { model: entry.model }, timeWithinSend: true, chatIdIsGenerationId: true,
        })
        if (stopped) {
            const reopened = createPersistentDataStore()
            await reopened.open()
            expect((await reopened.readConversation('character', 'conversation'))?.value.message, entry.id).toEqual(saved)
        }
        results.push({ id: entry.id, result: { database, request, output, stopped, priorAlternativesPreserved: true } })
    }
    writeFreshCapture('RISUNEST_STOCK_OPENAI_RESPONSES_SEND_ORACLE', { schema: 1, cases: results })
}, 120000)

it('records the body interceptor rounds of stock OpenAI Responses from real Send', async () => {
    expect(await recordBodyIntercepters({
        set: 'openai-responses', key: directKey, requestLabels: ['openai_response_api', 'openai_response_api_streaming'], url: () => endpoint,
        overrides: streaming => ({
            root: { openAIKey: directKey, usePlainFetch: true, useStreaming: streaming, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off' },
            preset: {
                aiModel: 'gpt41-mini-response-api', forceReplaceUrl: 'https://synthetic-responses-proxy.invalid/v1/responses',
                mainPrompt: 'Synthetic intercepted main 한글 🦊.', temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20,
            },
        }),
        replies: {
            response: { status: 200, contentType: 'application/json', body: JSON.stringify(response(completeText, false)) },
            stream: { status: 200, contentType: 'text/event-stream', body: sse('response.output_text.delta', { delta: partialText })
                + sse('response.completed', { response: response(partialText, false) }) },
        },
        activateRoots: () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        },
        generator: 'benchmarks/generation-send/openai-responses-send.oracle.test.ts',
        tsSources: ['src/ts/process/request/openAI/responses.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)
