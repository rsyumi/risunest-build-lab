import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'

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

import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    tsSources, type RecordValue,
} from './openaiOracleSupport'

type RouteName = 'openai-chat' | 'openrouter' | 'nanogpt' | 'deepseek' | 'openai-responses' | 'gemini' | 'deepinfra' | 'mistral'
    | 'mistral-custom' | 'gemini-legacy' | 'gemini-custom'
type ReplayCase = { id: string; route: RouteName; root?: RecordValue; conversation?: RecordValue }
type Reply = { contentType: 'application/json'; body: string }
type Route = { url: string; root: RecordValue; preset: RecordValue; reply: Reply; asset?: string }

const set = readOracleCases<ReplayCase>('native-generation/tool-replay', 'send')
const stored = JSON.parse(readFileSync(set.casesPath, 'utf8')) as { conversation: RecordValue; messages: unknown[] }
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const replyText = 'Synthetic tool replay reply.'
const openAIKey = 'sk-synthetic-tool-replay-openai-5e1d'
const geminiKey = 'synthetic-tool-replay-gemini-key-3b7f'
const sampling = { temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20 }
const chatReply: Reply = { contentType: 'application/json', body: JSON.stringify({ model: 'synthetic/upstream-choice',
    choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', content: replyText } }] }) }
const mistralReply: Reply = { contentType: 'application/json', body: JSON.stringify({ id: 'synthetic-completion', object: 'chat.completion',
    model: 'synthetic-mistral-upstream-label', choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', content: replyText } }] }) }
const mistralKey = 'synthetic-tool-replay-mistral-key-8d3a'
const geminiProxyKey = 'synthetic-tool-replay-gemini-proxy-5a0c'
const geminiRoot = { google: { accessToken: geminiKey, projectId: '' }, googleClaudeTokenizing: false, antiServerOverloads: false, streamGeminiThoughts: false }
const geminiReply: Reply = { contentType: 'application/json', body: JSON.stringify({ modelVersion: 'synthetic-gemini-upstream-label',
    candidates: [{ content: { role: 'model', parts: [{ text: replyText }] }, finishReason: 'STOP' }] }) }

const routes: Record<RouteName, Route> = {
    'openai-chat': {
        url: 'https://api.openai.com/v1/chat/completions', root: { openAIKey },
        preset: { aiModel: 'gpt-5-mini', ...sampling, reasonEffort: 3, verbosity: 0 }, reply: chatReply,
    },
    openrouter: {
        url: 'https://openrouter.ai/api/v1/chat/completions',
        root: { openrouterKey: 'synthetic-tool-replay-openrouter-7c2a', openrouterFallback: false, openrouterMiddleOut: false },
        preset: { aiModel: 'openrouter', openrouterRequestModel: 'openai/gpt-4o-mini', openrouterProvider: { order: [], only: [], ignore: [] },
            ...sampling, top_k: 31 },
        reply: chatReply,
    },
    nanogpt: {
        url: 'https://nano-gpt.com/api/v1/chat/completions',
        root: { nanogptKey: 'synthetic-tool-replay-nanogpt-91d0', nanogptRequestModel: 'deepseek/deepseek-chat', nanogptRequestModelName: '',
            nanogptProvider: '', nanogptUseSubscriptionEndpoint: false },
        preset: { aiModel: 'nanogpt', ...sampling, top_k: 31 }, reply: chatReply,
    },
    deepseek: {
        url: 'https://api.deepseek.com/beta/chat/completions', root: { OaiCompAPIKeys: { deepseek: 'synthetic-tool-replay-deepseek-44e6' } },
        preset: { aiModel: 'deepseek-chat', deepseekThinkingType: 'off', deepseekReasoningEffort: 'high', ...sampling }, reply: chatReply,
        asset: '/token/deepseek/tokenizer.json',
    },
    'openai-responses': {
        url: 'https://api.openai.com/v1/responses', root: { openAIKey },
        preset: { aiModel: 'gpt-5-mini-response-api', ...sampling, reasonEffort: 3, verbosity: 0 },
        reply: { contentType: 'application/json', body: JSON.stringify({ id: 'resp_synthetic', model: 'synthetic-upstream-label', status: 'completed',
            output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: replyText, annotations: [] }], status: 'completed' }] }) },
    },
    gemini: {
        url: `https://generativelanguage.googleapis.com/v1beta/models/gemini-flash-latest:generateContent?key=${geminiKey}`,
        root: { google: { accessToken: geminiKey, projectId: '' }, googleClaudeTokenizing: false, antiServerOverloads: false, streamGeminiThoughts: false },
        preset: { aiModel: 'gemini-flash-latest', ...sampling, top_k: 31, reasonEffort: 0, thinkingTokens: null },
        reply: { contentType: 'application/json', body: JSON.stringify({ modelVersion: 'synthetic-gemini-upstream-label',
            candidates: [{ content: { role: 'model', parts: [{ text: replyText }] }, finishReason: 'STOP' }] }) },
        asset: '/token/gemma/gemma4.json',
    },
    deepinfra: {
        url: 'https://api.deepinfra.com/v1/openai/chat/completions',
        root: { OaiCompAPIKeys: { deepinfra: 'synthetic-tool-replay-deepinfra-2f6b' } },
        preset: { aiModel: 'deepinfra_deepseek-ai/DeepSeek-V3', ...sampling }, reply: chatReply,
        asset: '/token/deepseek/tokenizer.json',
    },
    mistral: {
        url: 'https://api.mistral.ai/v1/chat/completions', root: { mistralKey },
        preset: { aiModel: 'mistral-small-latest', ...sampling }, reply: mistralReply, asset: '/token/mistral/tokenizer.model',
    },
    'mistral-custom': {
        url: 'https://synthetic-mistral-proxy.invalid/v1/chat/completions', root: { mistralKey, customTokenizer: 'mistral' },
        preset: { aiModel: 'reverse_proxy', customAPIFormat: 4, forceReplaceUrl: 'https://synthetic-mistral-proxy.invalid/v1/chat/completions',
            proxyKey: 'synthetic-tool-replay-mistral-proxy-6e91', customProxyRequestModel: 'synthetic-proxy-model', ...sampling },
        reply: mistralReply, asset: '/token/mistral/tokenizer.model',
    },
    'gemini-legacy': {
        url: `https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:generateContent?key=${geminiKey}`,
        root: geminiRoot, preset: { aiModel: 'gemini-2.0-flash', ...sampling, top_k: 31 }, reply: geminiReply,
        asset: '/token/gemma/gemma4.json',
    },
    'gemini-custom': {
        url: `https://synthetic-gemini-proxy.invalid/gemini/models/synthetic-proxy-gemini:generateContent?key=${geminiProxyKey}`,
        root: geminiRoot,
        preset: { aiModel: 'reverse_proxy', customAPIFormat: 5, forceReplaceUrl: 'https://synthetic-gemini-proxy.invalid/gemini',
            proxyKey: geminiProxyKey, customProxyRequestModel: 'synthetic-proxy-gemini', ...sampling, top_k: 31 },
        reply: geminiReply,
    },
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

function bodyText(body: RequestInit['body']) {
    if (typeof body === 'string') return body
    if (ArrayBuffer.isView(body)) return new TextDecoder().decode(body)
    throw new Error('Expected a serialized request body')
}

it('captures stored tool call replay on every direct route from real Send', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const assets = new Map(Object.values(routes).flatMap(route => route.asset ? [route.asset] : [])
        .map(path => [path, new Uint8Array(readFileSync('public' + path))]))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM does not supply a Node path for loading the tokenizer library's WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(assets.get('/token/gemma/gemma4.json')!.buffer)
        warm.dispose()
        const sentencePiece = await Tokenizer.fromSentencePiece(assets.get('/token/mistral/tokenizer.model')!.slice().buffer)
        sentencePiece.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const results: RecordValue[] = []
    const bodies = new Map<string, string>()
    for (const entry of set.cases) {
        const route = routes[entry.route]
        const runtime = await installCase(databaseFor(base, {
            root: {
                usePlainFetch: true, useStreaming: false, requestRetrys: 0, removeIncompleteResponse: false,
                streamingDisplayOptimizationMode: 'off', simplifiedToolUse: false, ...route.root, ...entry.root,
            },
            preset: { forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions', ...route.preset },
            conversation: entry.conversation ?? stored.conversation,
            messages: stored.messages,
        }), `tool-replay-${entry.id}`, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const database = await storedRecords()
        const before = (await storedConversation()).message
        const requests: { url: string; method: string; headers: Record<string, string>; body: string }[] = []
        const unexpected: string[] = []
        // Replies and the tokenizer models are injected at fetch. No request can leave this harness.
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            const asset = assets.get(url)
            if (asset && url === route.asset) return new Response(asset)
            if (url !== route.url || !init) {
                unexpected.push(url)
                throw new Error('Unexpected tool replay fixture request')
            }
            const sent = new Headers(init.headers)
            const headers = Object.fromEntries(['content-type', 'authorization'].flatMap(name => {
                const value = sent.get(name)
                return value === null ? [] : [[name, value]]
            }))
            requests.push({ url, method: init.method ?? '', headers, body: bodyText(init.body) })
            return new Response(route.reply.body, { headers: { 'content-type': route.reply.contentType } })
        })
        const alerts = observeAlerts()
        resetScriptCache()
        const started = Date.now()
        let returned: boolean
        let ended: number
        try {
            returned = await sendChat({ historyLimit: false })
            await runtime.flushPendingDataLocally(`tool-replay-${entry.id}-result`)
            ended = Date.now()
            await alerts.drain()
        } finally {
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        expect(unexpected, entry.id).toEqual([])
        expect(alerts.shown, entry.id).toEqual([])
        expect(returned, entry.id).toBe(true)
        expect(requests, entry.id).toHaveLength(1)
        const [request] = requests
        expect(request.method, entry.id).toBe('POST')
        // Every marker leaves the request: a known one as a call and its result, the others with their text kept.
        expect(request.body, entry.id).not.toContain('<tool_call>')
        expect(request.body, entry.id).toContain('Unknown marker text.')
        expect(request.body, entry.id).toContain('Quirk text.')
        const body = JSON.parse(request.body)
        if (entry.route === 'openai-responses') {
            expect(body.input, entry.id).toContainEqual(expect.objectContaining({ type: 'function_call', call_id: 'call_text', name: 'synthetic_lookup' }))
            expect(body.input, entry.id).toContainEqual({ type: 'function_call_output', call_id: 'call_image', output: 'Image caption.' })
        } else if (entry.route.startsWith('gemini')) {
            // Direct Gemini replays only the tools offered with the request, and Send offers none.
            expect(request.body, entry.id).not.toContain('functionCall')
            expect(request.body, entry.id).not.toContain('Synthetic fact.')
        } else if (entry.route === 'mistral' || entry.route === 'mistral-custom') {
            // The Mistral fold keeps only the role and content of each replayed message.
            expect(body.messages, entry.id).toContainEqual({ role: 'tool', content: 'Synthetic fact.\nSecond line 한글.' })
            expect(request.body, entry.id).not.toContain('tool_calls')
        } else {
            expect(body.messages, entry.id).toContainEqual(expect.objectContaining({ role: 'assistant', content: 'Before.',
                tool_calls: [{ id: 'call_text', type: 'function', function: { name: 'synthetic_lookup', arguments: '{"query":"cats"}' } }] }))
            expect(body.messages, entry.id).toContainEqual(expect.objectContaining({ role: 'tool', tool_call_id: 'call_text',
                content: 'Synthetic fact.\nSecond line 한글.' }))
        }
        // simplifiedToolUse changes only tool rounds, not the replay of stored markers.
        const plain = bodies.get(entry.route)
        if (plain === undefined) bodies.set(entry.route, request.body)
        else expect(request.body, entry.id).toBe(plain)
        const saved = (await storedConversation()).message
        expect(saved.slice(0, before.length), entry.id).toEqual(before)
        expect(saved, entry.id).toHaveLength(before.length + 1)
        const output = outputObservation(saved.at(-1), started, ended)
        expect(output, entry.id).toMatchObject({ text: replyText, role: 'char', timeWithinSend: true, chatIdIsGenerationId: true })
        results.push({ database, request, reply: route.reply, output, stopped: false })
    }
    const compact = compactRoots(results as { database: { root?: RecordValue } }[])
    expect(settleOracle(set, compact, { generator: import.meta.url, tsSources: [
        ...tsSources, 'src/ts/process/request/openAI/responses.ts', 'src/ts/process/request/google.ts', 'src/ts/process/mcp/mcp.ts',
    ] })).toMatch(/written|matched/)
}, 240000)
