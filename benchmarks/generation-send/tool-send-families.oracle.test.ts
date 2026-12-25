import { expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { activateRoots, installTokenizerAsset } from './anthropicOracleSupport'
import type { ActiveConversationSession } from '../../src/ts/storage/activeConversationSession'
import { language } from '../../src/lang'
import { sendChat } from '../../src/ts/process/index.svelte'
import { runBodyIntercepters } from '../../src/ts/process/nativePluginHost'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { bodyIntercepterStore } from '../../src/ts/stores.svelte'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, storedConversation, storedRecords, tsSources, type RecordValue,
} from './openaiOracleSupport'

const key = 'synthetic-tool-families-key'
const call = { id: 'call_1', name: 'rollDice' }
// A one-sided die also gives the native command a deterministic result with its normal RNG.
const args = { notation: '1d1' }
const intro = 'Let me roll.'
const answer = 'You rolled 1.'
const routes = {
    gemini: {
        model: 'gemini-flash-latest', url: 'https://generativelanguage.googleapis.com/v1beta/models/gemini-flash-latest:generateContent?key=' + key,
        root: { google: { accessToken: key, projectId: '' }, googleClaudeTokenizing: false, streamGeminiThoughts: false },
        preset: { reasonEffort: 0, thinkingTokens: null }, label: 'gemini_base',
        call: { candidates: [{ content: { role: 'model', parts: [{ text: intro }, { functionCall: { ...call, args } }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 11, candidatesTokenCount: 5, totalTokenCount: 16 }, promptFeedback: { safetyRatings: [] } },
        answer: { candidates: [{ content: { role: 'model', parts: [{ text: answer }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 28, candidatesTokenCount: 3, totalTokenCount: 31 }, modelStatus: { state: 'SYNTHETIC_ACTIVE' } },
    },
    anthropic: {
        model: 'claude-sonnet-4-6', url: 'https://api.anthropic.com/v1/messages',
        root: { claudeAPIKey: key }, preset: {}, label: 'anthropic_http',
        call: { role: 'assistant', content: [{ type: 'text', text: intro }, { type: 'tool_use', ...call, input: args }], stop_reason: 'tool_use' },
        answer: { role: 'assistant', content: [{ type: 'text', text: answer }], stop_reason: 'end_turn' },
    },
    responses: {
        model: 'gpt-5-mini-response-api', url: 'https://api.openai.com/v1/responses',
        root: { openAIKey: key }, preset: { reasonEffort: 3, verbosity: 0 }, label: 'openai_response_api',
        call: { status: 'completed', output: [
            { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: intro, annotations: [] }], status: 'completed' },
            { type: 'function_call', id: 'fc_1', call_id: call.id, name: call.name, arguments: JSON.stringify(args), status: 'completed' },
        ] },
        answer: { status: 'completed', output: [
            { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: answer, annotations: [] }], status: 'completed' },
        ] },
    },
}
const errors = {
    quota: { status: 429, body: { error: { code: 429, message: 'Synthetic quota.', status: 'RESOURCE_EXHAUSTED' } } },
    busy: { status: 503, body: { error: { message: 'Synthetic busy.' } } },
    failure: { status: 400, body: { error: { message: 'Synthetic provider failure.' } } },
}
type Case = { id: string; family: keyof typeof routes; responses: ('call' | 'answer' | 'empty' | keyof typeof errors)[]; retries?: number; search?: boolean }
type Input = { label: string; body: string | RecordValue }
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))

function streamed(family: Case['family'], name: 'call' | 'answer' | 'empty') {
    if (name === 'empty') return ''
    const event = (data: unknown) => 'data: ' + JSON.stringify(data) + '\n\n'
    if (family === 'gemini') return event(routes.gemini[name])
    if (family !== 'responses') throw new Error('Unexpected streaming family')
    const response = routes.responses[name]
    const text = event({ type: 'response.output_text.delta', delta: name === 'call' ? intro : answer })
    const item = routes.responses.call.output[1]
    const tool = name === 'call'
        ? event({ type: 'response.function_call_arguments.delta', item_id: item.id, output_index: 1, delta: item.arguments })
            + event({ type: 'response.output_item.done', output_index: 1, item })
        : ''
    return text + tool + event({ type: 'response.completed', response })
}

function observeStream(runtime: Awaited<ReturnType<typeof installCase>>, visibleStates: string[]) {
    let session: ActiveConversationSession | null = null
    let detach: (() => void) | undefined
    const bind = () => {
        const next = runtime.getActiveConversationSession()
        if (next === session) return
        detach?.()
        session = next
        detach = session?.subscribe(event => {
            if (!event) return
            for (const mutation of event.mutations) {
                for (const message of mutation.messages) {
                    if (message.role === 'char' && message.chatId && message.generationInfo?.generationId === message.chatId
                        && message.data !== visibleStates.at(-1)) visibleStates.push(message.data)
                }
            }
        })
    }
    const unsubscribe = runtime.subscribeActiveConversationViewportSource(bind)
    bind()
    return () => {
        unsubscribe()
        detach?.()
    }
}

async function capture(entry: Case, stream: boolean) {
    const { id, family } = entry
    const route = routes[family]
    const gemini = family === 'gemini'
    const urlForSend = stream && gemini ? route.url.replace(':generateContent?', ':streamGenerateContent?') + '&alt=sse' : route.url
    const success = entry.responses.at(-1) === 'answer'
    const runtime = await installCase(databaseFor(base, {
        root: {
            ...route.root, usePlainFetch: true, useStreaming: stream, requestRetrys: entry.retries ?? 0, antiServerOverloads: !stream && gemini && success,
            rememberToolUsage: true, simplifiedToolUse: false, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            modules: [{ name: 'Synthetic tool', description: '', id: 'synthetic-tool', lorebook: [], mcp: { url: 'internal:dice' } }],
            enabledModules: ['synthetic-tool'],
        },
        preset: { aiModel: route.model, forceReplaceUrl: 'https://synthetic-proxy.invalid/unused', ...route.preset, modelTools: entry.search ? ['search'] : [] },
    }), 'tool-send-' + id, activateRoots)
    const database = await storedRecords()
    const before = (await storedConversation()).message
    const replies = entry.responses.map(name => {
        if (name !== 'call' && name !== 'answer' && name !== 'empty') return errors[name]
        if (stream) return { status: 200, body: streamed(family, name) }
        if (name === 'empty') throw new Error('Unexpected empty buffered reply')
        return { status: 200, body: route[name] }
    })
    const requests: RecordValue[] = []
    const unexpected: string[] = []
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (url === '/token/gemma/gemma4.json' || url === '/token/claude/claude.json') {
            return new Response(new Uint8Array(readFileSync('public' + url)))
        }
        const headers = new Headers(init?.headers)
        if (family === 'anthropic' && headers.get('x-api-key') !== key) unexpected.push('Anthropic credential')
        if (family === 'responses' && headers.get('authorization') !== 'Bearer ' + key) unexpected.push('Responses credential')
        const reply = replies[requests.length]
        const body = init?.body
        if (url !== urlForSend || init?.method !== 'POST' || !reply || !(typeof body === 'string' || ArrayBuffer.isView(body))) {
            unexpected.push(url)
            throw new Error('Unexpected tool fixture request')
        }
        requests.push(JSON.parse(typeof body === 'string' ? body : new TextDecoder().decode(body)))
        if (typeof reply.body === 'string') {
            // Zero chunks and a single empty chunk drive different Gemini decoder paths.
            const eventStream = reply.body || new ReadableStream<Uint8Array>({ start(controller) { controller.close() } })
            return new Response(eventStream, { headers: { 'content-type': 'text/event-stream' } })
        }
        return new Response(JSON.stringify(reply.body), { status: reply.status, headers: { 'content-type': 'application/json' } })
    })
    const inputs: Input[] = []
    const rounds: (Input & { answer: string })[] = []
    let recording = true
    const plugin = 'synthetic-family-interceptor'
    if (success) bodyIntercepterStore.push({ id: plugin, callback: async (body: Input['body'], label: string) => {
        if (recording) inputs.push({ label, body: JSON.parse(JSON.stringify(body)) })
        if (label === 'meta_gemini' || label === 'meta_gemini_stream') return
        const value = typeof body === 'string' ? JSON.parse(body) : body
        value.counter = Number(value.counter ?? 0) + 1
        const replacement = { ...value, replacement: true }
        return typeof body === 'string' ? JSON.stringify(replacement) : replacement
    } })
    const visibleStates: string[] = []
    const detach = stream ? observeStream(runtime, visibleStates) : undefined
    const alerts = observeAlerts()
    let returned: boolean
    try {
        resetScriptCache()
        returned = await sendChat({ historyLimit: false })
        await runtime.flushPendingDataLocally('tool-send-result-' + id)
        await alerts.drain()
        recording = false
        for (const input of inputs) {
            const answer = await runBodyIntercepters(input.label, structuredClone(input.body), undefined, family === 'anthropic')
            rounds.push({ ...input, answer })
        }
    } finally {
        detach?.()
        fetch.mockRestore()
        alerts.unsubscribe()
        const index = bodyIntercepterStore.findIndex(item => item.id === plugin)
        if (index >= 0) bodyIntercepterStore.splice(index, 1)
    }
    expect(unexpected, id).toEqual([])
    expect(requests, id).toHaveLength(replies.length)
    expect(returned, id).toBe(stream || success || gemini)
    if (success) {
        const labels = stream
            ? gemini ? ['gemini_base_stream', ...replies.slice(1).map(() => 'gemini_tool'), 'meta_gemini_stream']
                : ['openai_response_api_streaming', 'openai_response_api_tool']
            : gemini ? ['gemini_base', 'meta_gemini', 'gemini_base', 'gemini_base', 'meta_gemini'] : replies.map(() => route.label)
        expect(rounds.map(round => round.label), id).toEqual(labels)
        const sent = rounds.filter(round => stream ? round.label !== 'meta_gemini_stream' : round.label === route.label).map(round => {
            const { value } = JSON.parse(round.answer)
            return stream || gemini ? JSON.parse(value) : family === 'anthropic' ? value.replacement : value
        })
        expect(sent, id).toEqual(requests)
        expect(requests.map(request => request.counter), id).toEqual(family === 'anthropic' ? [1, 2] : replies.map(() => 1))
        if (entry.search) expect(requests[0].tools, id).toMatchObject([{ type: 'function', name: call.name }, { type: 'web_search_preview' }])
    }
    const saved = await storedConversation()
    const toolCalls = saved.toolCalls ?? {}
    const messages = alerts.shown.map(alert => alert.msg)
    expect(saved.message.slice(0, before.length), id).toEqual(before)
    expect(saved.message, id).toHaveLength(before.length + Number(stream || success || gemini))
    const text = saved.message.length > before.length ? saved.message.at(-1)!.data : null
    expect(toolCalls, id).toEqual({ [call.id]: {
        call: { ...call, arg: family === 'responses' ? JSON.stringify(args) : args },
        response: [{ type: 'text', text: 'Rolled 1d1: 1 (Details: 1d1: [1] = 1)' }],
    } })
    const marker = '<tool_call>call_1\uf100rollDice</tool_call>'
    if (stream) {
        expect(visibleStates, id).toContain(intro)
        expect(visibleStates.at(-1), id).toBe(text)
        // Gemini retains the prior call at EOF with no chunks. Preserve the TS trace for replay comparison.
        const repeated = gemini && entry.responses.includes('empty')
        expect(text!.split(marker).length - 1, id).toBe(repeated ? 2 : gemini && !success ? 0 : 1)
        if (gemini) {
            const output = expect.objectContaining({ parts: [expect.objectContaining({
                functionResponse: expect.objectContaining({ name: call.name }),
            })] })
            expect(requests[1].contents, id).toContainEqual(output)
            if (repeated) expect((requests[2].contents as unknown[]).slice(-3), id).toEqual([output, expect.anything(), output])
        } else {
            expect(requests[1].input, id).toContainEqual(expect.objectContaining({ type: 'function_call_output', call_id: call.id }))
        }
    } else if (text !== null) expect(text, id).toContain(marker)
    if (success) {
        expect(messages, id).toEqual([])
        expect(text, id).toContain(answer)
    } else if (entry.responses.at(-1) === 'empty') {
        expect(messages, id).toEqual([])
        expect(text!.trim(), id).toBe(intro + '\n\n' + marker)
    } else if (stream || gemini) {
        expect(messages, id).toEqual(['Failed to fetch model response after tool execution'])
        expect(text, id).toContain(intro)
    } else {
        expect(messages, id).toHaveLength(1)
        expect(messages[0], id).toContain(errors.failure.body.error.message)
    }
    return { ...(stream ? { visibleStates } : {}), database, requests, replies, rounds, returned, toolCalls, text, alerts: messages, httpError: language.errors.httpError }
}

async function captureSet(stream: boolean) {
    const set = readOracleCases<Case>(stream ? 'native-generation/tool-send-stream' : 'native-generation/tool-send-families', 'send')
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    // Warm the real tokenizer WASM. Each case serves its local model through the isolated fetch above.
    const restoreAsset = await installTokenizerAsset(set.root)
    restoreAsset()
    const results: { database: { root?: RecordValue } }[] = []
    for (const entry of set.cases) results.push(await capture(entry, stream))
    expect(settleOracle(set, compactRoots(results), { generator: import.meta.url, tsSources: [
        ...tsSources, 'src/ts/process/request/google.ts', ...(stream ? [] : ['src/ts/process/request/anthropic.ts']), 'src/ts/process/request/openAI/responses.ts',
        'src/ts/process/mcp/mcp.ts', 'src/ts/process/mcp/dice.ts', 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts', 'src/ts/storage/activeConversationSession.ts',
    ] })).toMatch(/^(written|matched)$/)
}

it('captures buffered Gemini, Anthropic and Responses tool follow-ups and persisted records from real Send', () => captureSet(false), 120000)
it('captures streamed Gemini and Responses tool follow-ups and persisted records from real Send', () => captureSet(true), 120000)
