import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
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

import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import type { Message } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore, getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    writeFreshCapture,
} from './openaiOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
// The stock DeepSeek and DeepInfra endpoints and keys, and a Custom API that counts with a bundled custom tokenizer.
const providers = {
    deepseek: { endpoint: 'https://api.deepseek.com/beta/chat/completions', key: 'synthetic-direct-deepseek-key-87fe' },
    deepinfra: { endpoint: 'https://api.deepinfra.com/v1/openai/chat/completions', key: 'synthetic-direct-deepinfra-key-5c21' },
    reverse_proxy: { endpoint: 'https://synthetic-proxy.invalid/v1/chat/completions', key: 'synthetic-custom-tokenizer-proxy-key-41d9' },
}
const boundPreset = 'preset-deepseek-bound'
const priorThought = 'Synthetic carried reasoning.'
const priorPrefix = 'Synthetic assistant prefix.'
const partial = 'Synthetic partial 한글 🦊.'
const tail = ' Synthetic final segment.'
const thought = 'Synthetic DeepSeek reasoning.'
const withThought = (text: string) => '<Thoughts>\n' + thought + '\n</Thoughts>\n' + text
const assetPaths = {
    legacy: '/token/deepseek/tokenizer.json',
    v4: '/token/deepseek/v4/tokenizer.json',
    mistral: '/token/mistral/tokenizer.model',
}

type Profile = {
    id: string
    provider?: keyof typeof providers
    model: string
    tokenizer: keyof typeof assetPaths
    effort?: 'off' | 'high' | 'max'
    streaming?: boolean
    stopped?: boolean
    userLast?: boolean
    replyReasoning?: boolean
}

const profiles: Profile[] = [
    { id: 'chat-buffered-prefix', model: 'deepseek-chat', tokenizer: 'legacy' },
    { id: 'reasoner-buffered-prefix', model: 'deepseek-reasoner', tokenizer: 'legacy', replyReasoning: true },
    { id: 'v4-pro-off-buffered', model: 'deepseek-v4-pro', tokenizer: 'v4', effort: 'off' },
    { id: 'v4-flash-high-stream', model: 'deepseek-v4-flash', tokenizer: 'v4', effort: 'high', streaming: true, userLast: true, replyReasoning: true },
    { id: 'v4-pro-max-bound-stop', model: 'deepseek-v4-pro', tokenizer: 'v4', effort: 'max', streaming: true, stopped: true, replyReasoning: true },
    { id: 'deepinfra-v3-buffered', provider: 'deepinfra', model: 'deepinfra_deepseek-ai/DeepSeek-V3', tokenizer: 'legacy' },
    { id: 'deepinfra-r1-buffered-reasoning', provider: 'deepinfra', model: 'deepinfra_deepseek-ai/DeepSeek-R1', tokenizer: 'legacy',
        replyReasoning: true },
    { id: 'deepinfra-gemma-stream-reasoning', provider: 'deepinfra', model: 'deepinfra_google/gemma-2-9b-it', tokenizer: 'legacy',
        streaming: true, userLast: true, replyReasoning: true },
    { id: 'custom-api-mistral-tokenizer', provider: 'reverse_proxy', model: 'reverse_proxy', tokenizer: 'mistral' },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Reply = { contentType: 'application/json' | 'text/event-stream'; body: string; held?: boolean }
const event = (delta: object, finish_reason: string | null = null) =>
    'data: ' + JSON.stringify({ model: 'synthetic/upstream-choice', choices: [{ index: 0, delta, finish_reason }] }) + '\r\n\r\n'

function generationReply(profile: Profile): Reply {
    const reasoning = profile.replyReasoning ? { reasoning_content: thought } : {}
    if (profile.streaming) {
        const ending = event({ content: tail }, 'stop') + 'data: [DONE]\r\n\r\n'
        return {
            contentType: 'text/event-stream',
            body: event({ ...reasoning, content: partial }) + (profile.stopped ? '' : ending),
            held: profile.stopped,
        }
    }
    return {
        contentType: 'application/json',
        body: JSON.stringify({ model: 'synthetic/upstream-choice',
            choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', ...reasoning, content: partial + tail } }] }),
    }
}

function fixtureResponse(reply: Reply, signal?: AbortSignal | null) {
    const headers = { 'content-type': reply.contentType }
    if (!reply.held) return new Response(reply.body, { headers })
    return new Response(new ReadableStream<Uint8Array>({
        start(stream) {
            stream.enqueue(new TextEncoder().encode(reply.body))
            signal?.addEventListener('abort', () => stream.error(signal.reason), { once: true })
        },
    }), { headers })
}

it('captures stock DeepSeek, DeepInfra and custom-tokenizer Send with bundled tokenizers, carried reasoning and partial Stop', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const assets = new Map(Object.values(assetPaths).map(path => [path, new Uint8Array(readFileSync('public' + path))]))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM does not supply a Node path for loading the tokenizer library's WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(assets.get(assetPaths.legacy)!.buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const loadedAssets = new Set<string>()
    const cases = []
    for (const profile of profiles) {
        const { id, provider = 'deepseek', streaming = false, stopped = false, userLast = false } = profile
        const { endpoint, key } = providers[provider]
        const effectivePresetId = stopped ? boundPreset : 'preset-a'
        const history = structuredClone(base.messages) as Message[]
        history[0].data = 'First question. 한국어 처리와 일본어文章の分割を確かめます。 Quote this marker: <｜title｜>.'
        history[1].data = '<Thoughts>' + priorThought + '</Thoughts>' + priorPrefix
        if (!userLast) history.pop()
        const database = databaseFor(base, {
            root: {
                OaiCompAPIKeys: { deepseek: providers.deepseek.key, deepinfra: providers.deepinfra.key },
                openAIKey: 'synthetic-non-deepseek-key', customTokenizer: provider === 'reverse_proxy' ? 'mistral' : 'llama3',
                usePlainFetch: true, useStreaming: streaming, requestRetrys: 0,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            },
            preset: {
                aiModel: profile.model, forceReplaceUrl: providers.reverse_proxy.endpoint, proxyKey: providers.reverse_proxy.key,
                customProxyRequestModel: 'synthetic-proxy-model',
                deepseekThinkingType: profile.effort && profile.effort !== 'off' ? 'enabled' : 'off',
                deepseekReasoningEffort: profile.effort === 'max' ? 'max' : 'high',
                temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20,
            },
            conversation: stopped ? { promptPresetId: boundPreset } : {},
            messages: history,
        })
        if (stopped) {
            const preset = database.botPresets[0]
            database.botPresets = [
                { ...preset, aiModel: 'deepseek-chat', deepseekThinkingType: 'off', deepseekReasoningEffort: 'high' },
                { ...preset, id: boundPreset },
            ]
        }
        const runtime = await installCase(database, 'deepseek-' + id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const records = await storedRecords()
        const presets = [records.preset]
        if (stopped) {
            const bound = (await getPersistentDataStore().readPreset(boundPreset))!.value
            presets.push(JSON.parse(JSON.stringify(bound)))
        }
        const before = (await storedConversation()).message
        const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: Reply }[] = []
        const unexpected: string[] = []
        let transportSignal: AbortSignal | null | undefined
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url === assetPaths[profile.tokenizer]) {
                loadedAssets.add(url)
                return new Response(assets.get(url)!)
            }
            if (url !== endpoint || !init) {
                unexpected.push(url)
                throw new Error('Unexpected ' + provider + ' fixture request')
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized DeepSeek request')
            const headers = Object.fromEntries([...new Headers(init.headers)].map(([name, value]) => [name.toLowerCase(), value]))
            const reply = generationReply(profile)
            requests.push({ url, method: init.method ?? '', headers, body, reply })
            transportSignal = init.signal
            return fixtureResponse(reply, transportSignal)
        })
        const expectedText = stopped ? partial : partial + tail
        const observedText = profile.replyReasoning ? withThought(expectedText) : expectedText
        const abort = new AbortController()
        const reservation = stopped ? reserveGeneration(() => abort.abort()) : null
        if (stopped && !reservation) throw new Error('Could not reserve the stopped DeepSeek test')
        const alerts = observeAlerts()
        resetScriptCache()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false, signal: abort.signal }, reservation ?? undefined)
        let returned: boolean
        let stoppedBeforeCleanup: boolean | undefined
        let ended: number
        try {
            if (stopped) {
                await vi.waitFor(() => expect(runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data)
                    .toBe(observedText), { timeout: 10_000 })
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable in the DeepSeek harness')
                stop()
            }
            returned = await pending
            stoppedBeforeCleanup = transportSignal?.aborted
            await runtime.flushPendingDataLocally('deepseek-result-' + id)
            ended = Date.now()
            await alerts.drain()
        } finally {
            abort.abort()
            await pending.catch(() => {})
            reservation?.release()
            fetch.mockRestore()
            alerts.unsubscribe()
        }

        expect(unexpected, id).toEqual([])
        expect(alerts.shown, id).toEqual([])
        expect(returned, id).toBe(!stopped)
        if (stopped) expect(stoppedBeforeCleanup, id).toBe(true)
        expect(requests, id).toHaveLength(1)
        const request = requests[0]
        expect(request, id).toMatchObject({ url: endpoint, method: 'POST', headers: {
            authorization: 'Bearer ' + key, 'content-type': 'application/json',
        } })
        const body = JSON.parse(request.body)
        const wireModel = { deepseek: profile.model, deepinfra: profile.model.replace(/^deepinfra_/, ''), reverse_proxy: 'synthetic-proxy-model' }
        expect(body, id).toMatchObject({ model: wireModel[provider], stream: streaming, max_tokens: 64 })
        expect(body.thinking, id).toEqual(profile.effort === 'off' ? { type: 'disabled' }
            : profile.effort ? { type: 'enabled' } : undefined)
        expect(body.reasoning_effort, id).toBe(profile.effort === 'off' ? undefined : profile.effort)
        if (profile.effort && profile.effort !== 'off') {
            for (const field of ['temperature', 'top_p', 'presence_penalty', 'frequency_penalty']) expect(body, id).not.toHaveProperty(field)
        }
        if (userLast) {
            expect(body.messages.at(-1), id).toMatchObject({ role: 'user', content: 'Second question.' })
            expect(body.messages, id).toContainEqual({ role: 'assistant', content: priorPrefix })
        } else if (provider === 'deepseek') {
            expect(body.messages.at(-1), id).toEqual({
                role: 'assistant', content: priorPrefix, prefix: true,
                ...(profile.model === 'deepseek-chat' ? {} : { reasoning_content: priorThought }),
            })
        } else {
            // Without the DeepSeek prefix flag the carried reply is sent as a plain assistant message.
            expect(body.messages.at(-1), id).toEqual({ role: 'assistant', content: priorPrefix })
        }
        expect(request.body, id).not.toContain(key)

        const reopened = createPersistentDataStore()
        await reopened.open()
        const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
        expect(saved.slice(0, before.length), id).toEqual(before)
        expect(saved, id).toHaveLength(before.length + 1)
        const output = outputObservation(saved.at(-1), started, ended)
        expect(output, id).toMatchObject({
            role: 'char', text: observedText,
            generationInfo: { model: provider === 'reverse_proxy' ? 'custom-synthetic-proxy-model' : profile.model },
            timeWithinSend: true, chatIdIsGenerationId: true,
        })
        cases.push({ id, provider, database: { root: records.root, presets, character: records.character },
            effectivePresetId, requests, output, stopped })
    }
    expect([...loadedAssets].sort()).toEqual(Object.values(assetPaths).sort())
    // These profiles receive the same text, so their input counts distinguish the tokenizers.
    const tokens = (id: string) => cases.find(entry => entry.id === id)!.output.generationInfo!.inputTokens
    expect(tokens('chat-buffered-prefix')).toBe(tokens('reasoner-buffered-prefix'))
    expect(tokens('chat-buffered-prefix')).not.toBe(tokens('v4-pro-off-buffered'))
    expect(tokens('custom-api-mistral-tokenizer')).not.toBe(tokens('chat-buffered-prefix'))
    writeFreshCapture('RISUNEST_STOCK_DEEPSEEK_SEND_ORACLE', { schema: 1, cases })
}, 120_000)
