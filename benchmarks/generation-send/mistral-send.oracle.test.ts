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

import { language } from '../../src/lang'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    writeFreshCapture,
} from './openaiOracleSupport'
import { recordBodyIntercepters } from './bodyIntercepterOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const stockEndpoint = 'https://api.mistral.ai/v1/chat/completions'
const proxyEndpoint = 'https://synthetic-mistral-proxy.invalid/v1/chat/completions'
const key = 'synthetic-direct-mistral-key-5b21'
const proxyKey = 'synthetic-mistral-proxy-key-41c2'
const tokenizerAsset = '/token/mistral/tokenizer.model'
const reply = 'Synthetic Mistral reply 한글 🦊.'
const failure = 'Synthetic invalid Mistral request.'

type Profile = {
    id: string
    model: string
    streaming?: boolean
    proxy?: boolean
    failing?: boolean
}

const profiles: Profile[] = [
    { id: 'small-buffered', model: 'mistral-small-latest' },
    { id: 'large-streaming-on', model: 'mistral-large-latest', streaming: true },
    { id: 'custom-api-mistral', model: 'reverse_proxy', proxy: true },
    { id: 'nemo-http-error', model: 'open-mistral-nemo', failing: true },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Reply = { status: number; contentType: 'application/json'; body: string }

function generationReply(profile: Profile): Reply {
    if (profile.failing) {
        return { status: 400, contentType: 'application/json', body: JSON.stringify({ object: 'error', error: { message: failure, type: 'invalid_request' } }) }
    }
    return {
        status: 200, contentType: 'application/json',
        body: JSON.stringify({ id: 'synthetic-completion', object: 'chat.completion', model: profile.model,
            choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', content: reply } }] }),
    }
}

it('captures Mistral and Custom API Mistral Send, buffered whatever the streaming setting', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const asset = new Uint8Array(readFileSync('public' + tokenizerAsset))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM does not supply a Node path for loading the tokenizer library's WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromSentencePiece(asset.slice().buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    let assetLoads = 0
    const cases = []
    for (const profile of profiles) {
        const { id, streaming = false, proxy = false, failing = false } = profile
        const endpoint = proxy ? proxyEndpoint : stockEndpoint
        const database = databaseFor(base, {
            root: {
                mistralKey: key, usePlainFetch: true, useStreaming: streaming, requestRetrys: failing ? 1 : 0,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
                ...(proxy ? { customTokenizer: 'mistral' } : {}),
            },
            preset: {
                aiModel: profile.model, temperature: 37, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20,
                ...(proxy ? { customAPIFormat: 4, forceReplaceUrl: proxyEndpoint, proxyKey, customProxyRequestModel: 'synthetic-proxy-model' }
                    : { forceReplaceUrl: 'https://synthetic-unused.invalid/v1/chat/completions' }),
            },
        })
        await installCase(database, 'mistral-' + id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const records = await storedRecords()
        const before = (await storedConversation()).message
        const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: Reply }[] = []
        const unexpected: string[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url === tokenizerAsset) {
                assetLoads++
                return new Response(asset.slice())
            }
            if (url !== endpoint || !init) {
                unexpected.push(url)
                throw new Error('Unexpected Mistral fixture request')
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized Mistral request')
            const headers = Object.fromEntries([...new Headers(init.headers)].map(([name, value]) => [name.toLowerCase(), value]))
            const answer = generationReply(profile)
            requests.push({ url, method: init.method ?? '', headers, body, reply: answer })
            return new Response(answer.body, { status: answer.status, headers: { 'content-type': answer.contentType } })
        })
        const alerts = observeAlerts()
        resetScriptCache()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false })
        let returned: boolean
        let ended: number
        try {
            returned = await pending
            ended = Date.now()
            await alerts.drain()
        } finally {
            await pending.catch(() => {})
            fetch.mockRestore()
            alerts.unsubscribe()
        }

        expect(unexpected, id).toEqual([])
        expect(returned, id).toBe(!failing)
        expect(requests, id).toHaveLength(failing ? 2 : 1)
        for (const request of requests) {
            expect(request, id).toMatchObject({ url: endpoint, method: 'POST', headers: {
                authorization: 'Bearer ' + (proxy ? proxyKey : key), 'content-type': 'application/json',
            } })
            const body = JSON.parse(request.body)
            expect(body, id).toMatchObject({ model: profile.model, safe_prompt: false, max_tokens: 64 })
            expect(body, id).not.toHaveProperty('stream')
        }

        const reopened = createPersistentDataStore()
        await reopened.open()
        const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
        expect(saved.slice(0, before.length), id).toEqual(before)
        let output = null
        if (failing) {
            expect(saved, id).toHaveLength(before.length)
            expect(alerts.shown, id).toEqual([{ type: 'error', msg: language.errors.httpError + failure, submsg: null }])
        } else {
            expect(alerts.shown, id).toEqual([])
            expect(saved, id).toHaveLength(before.length + 1)
            output = outputObservation(saved.at(-1), started, ended!)
            expect(output, id).toMatchObject({
                role: 'char', text: reply, generationInfo: { model: proxy ? 'custom-synthetic-proxy-model' : profile.model },
                timeWithinSend: true, chatIdIsGenerationId: true,
            })
        }
        cases.push({ id, database: { root: records.root, preset: records.preset, character: records.character },
            requests, output, alerts: alerts.shown, httpErrorPrefix: language.errors.httpError })
    }
    expect(assetLoads).toBeGreaterThan(0)
    writeFreshCapture('RISUNEST_STOCK_MISTRAL_SEND_ORACLE', { schema: 1, cases })
}, 120_000)

it('records the body interceptor rounds of the Mistral request from real Send', async () => {
    const asset = new Uint8Array(readFileSync('public' + tokenizerAsset))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM does not supply a Node path for loading the tokenizer library's WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromSentencePiece(asset.slice().buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    expect(await recordBodyIntercepters({
        set: 'mistral', key, requestLabels: ['mistral', 'mistral'], url: () => stockEndpoint,
        overrides: streaming => ({
            root: { mistralKey: key, usePlainFetch: true, useStreaming: streaming, requestRetrys: 0, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off' },
            preset: {
                aiModel: 'mistral-small-latest', forceReplaceUrl: 'https://synthetic-unused.invalid/v1/chat/completions',
                mainPrompt: 'Synthetic intercepted main 한글 🦊.', temperature: 37, top_p: 0.72,
            },
        }),
        replies: { chat: generationReply({ id: 'buffered', model: 'mistral-small-latest' }) },
        assets: { [tokenizerAsset]: 'public' + tokenizerAsset },
        activateRoots: () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        },
        generator: 'benchmarks/generation-send/mistral-send.oracle.test.ts',
        tsSources: ['src/ts/process/request/openAI/requests.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120_000)
