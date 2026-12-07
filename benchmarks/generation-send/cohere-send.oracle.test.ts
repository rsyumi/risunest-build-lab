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
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    writeFreshCapture,
} from './openaiOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const stockEndpoint = 'https://api.cohere.com/v1/chat'
const proxyEndpoint = 'https://synthetic-cohere-proxy.invalid/v1/chat'
const key = 'synthetic-direct-cohere-key-7d40'
const proxyKey = 'synthetic-cohere-proxy-key-2e95'
const tokenizerAsset = '/token/cohere/tokenizer.json'
const reply = 'Synthetic Cohere reply 한글 🦊.'
const failure = 'Synthetic invalid Cohere request.'
const noUserMessage = 'Cohere requires a user message to generate a response'

type Profile = {
    id: string
    model: string
    streaming?: boolean
    proxy?: boolean
    failing?: boolean
    // The chat holds no user message, so `requestCohere` fails before it sends anything.
    withoutUser?: boolean
}

const profiles: Profile[] = [
    { id: 'command-r-buffered', model: 'cohere-command-r' },
    { id: 'plus-04-2024-streaming-on', model: 'cohere-command-r-plus-04-2024', streaming: true },
    { id: 'custom-api-cohere', model: 'reverse_proxy', proxy: true },
    { id: 'command-r-08-2024-http-error', model: 'cohere-command-r-08-2024', failing: true },
    { id: 'custom-api-without-user-message', model: 'reverse_proxy', proxy: true, withoutUser: true },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Reply = { status: number; contentType: 'application/json'; body: string }

function generationReply(profile: Profile): Reply {
    if (profile.failing) return { status: 400, contentType: 'application/json', body: JSON.stringify({ message: failure }) }
    return {
        status: 200, contentType: 'application/json',
        body: JSON.stringify({ response_id: 'synthetic-response', text: reply, generation_id: 'synthetic-generation', finish_reason: 'COMPLETE' }),
    }
}

it('captures Cohere and Custom API Cohere Send, buffered whatever the streaming setting', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const asset = new Uint8Array(readFileSync('public' + tokenizerAsset))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM does not supply a Node path for loading the tokenizer library's WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(asset.slice().buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    let assetLoads = 0
    const cases = []
    for (const profile of profiles) {
        const { id, streaming = false, proxy = false, failing = false, withoutUser = false } = profile
        const endpoint = proxy ? proxyEndpoint : stockEndpoint
        const retries = failing || withoutUser ? 1 : 0
        const database = databaseFor(base, {
            root: {
                cohereAPIKey: key, usePlainFetch: true, useStreaming: streaming, requestRetrys: retries,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
                ...(proxy ? { customTokenizer: 'cohere' } : {}),
            },
            preset: {
                aiModel: profile.model, temperature: 37, top_k: 12, top_p: 0.72, frequencyPenalty: 13, PresensePenalty: -20,
                ...(proxy ? { customAPIFormat: 8, forceReplaceUrl: proxyEndpoint, proxyKey, customProxyRequestModel: 'synthetic-proxy-model' }
                    : { forceReplaceUrl: 'https://synthetic-unused.invalid/v1/chat' }),
            },
            ...(withoutUser ? { messages: [] } : {}),
        })
        await installCase(database, 'cohere-' + id, () => {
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
                throw new Error('Unexpected Cohere fixture request')
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized Cohere request')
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
        expect(returned, id).toBe(!failing && !withoutUser)
        expect(requests, id).toHaveLength(withoutUser ? 0 : failing ? 2 : 1)
        for (const request of requests) {
            expect(request, id).toMatchObject({ url: endpoint, method: 'POST', headers: {
                authorization: 'Bearer ' + (proxy ? proxyKey : key), 'content-type': 'application/json',
            } })
            const body = JSON.parse(request.body)
            expect(body, id).toMatchObject({ message: 'Second question.', temperature: 0.37, k: 12, p: 0.72 })
            expect(body.safety_mode, id).toBe(profile.model === 'cohere-command-r-plus-04-2024' ? undefined : 'NONE')
            expect(body, id).not.toHaveProperty('model')
            expect(body, id).not.toHaveProperty('stream')
        }

        const reopened = createPersistentDataStore()
        await reopened.open()
        const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
        expect(saved.slice(0, before.length), id).toEqual(before)
        let output = null
        if (failing || withoutUser) {
            expect(saved, id).toHaveLength(before.length)
            const shown = withoutUser ? noUserMessage : JSON.stringify({ message: failure })
            expect(alerts.shown, id).toEqual([{ type: 'error', msg: shown, submsg: null }])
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
            requests, output, alerts: alerts.shown })
    }
    expect(assetLoads).toBeGreaterThan(0)
    writeFreshCapture('RISUNEST_STOCK_COHERE_SEND_ORACLE', { schema: 1, cases })
}, 120_000)
