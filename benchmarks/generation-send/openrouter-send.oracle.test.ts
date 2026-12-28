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
import { precomputedResponseVariants } from '../../src/ts/responseVariants'
import type { Message } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore, getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    writeFreshCapture,
} from './openaiOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const origin = 'https://openrouter.ai'
const endpoint = origin + '/api/v1/chat/completions'
const catalog = origin + '/api/v1/models'
const key = 'synthetic-openrouter-key-385b'
const boundPreset = 'preset-openrouter-bound'
const selectedModel = 'openai/gpt-4o-mini'
const freeModel = 'synthetic/long-context'
const catalogReply = { data: [
    { id: 'synthetic/short:free', name: 'Synthetic: Short', context_length: 8192, pricing: { prompt: '0', completion: '0' } },
    { id: 'synthetic/paid:free', name: 'Synthetic: Paid', context_length: 65536, pricing: { prompt: '0.000001', completion: '0' } },
    { id: freeModel, name: 'Synthetic: Long', context_length: 32768, pricing: { prompt: '0', completion: '0' } },
    { id: 'synthetic/tie:free', name: 'Synthetic: Tie', context_length: 32768, pricing: { prompt: '0', completion: '0' } },
    { id: 'synthetic/completion', name: 'Synthetic: Completion', context_length: 65536, pricing: { prompt: '0', completion: '0.000001' } },
] }
const partial = 'Synthetic partial 한글 🦊.'
const tail = ' Synthetic final segment.'
const thought = 'Synthetic OpenRouter reasoning.'
const withThought = (text: string) => '<Thoughts>\n' + thought + '\n</Thoughts>\n' + text
const priorAlternate = 'Synthetic unselected alternative.'
const glm5Path = '/token/glm5/tokenizer.json'

type Profile = {
    id: string
    model: string
    customTokenizer?: 'glm5'
    streaming?: boolean
    stopped?: boolean
    fallback?: boolean
    middleOut?: boolean
    routing?: { order: string[]; only: string[]; ignore: string[] }
    bound?: boolean
    template?: 'chatml' | 'jinja'
}

const profiles: Profile[] = [
    { id: 'selected-buffered', model: selectedModel, fallback: true, middleOut: true,
        routing: { order: ['openai', 'azure'], only: [], ignore: ['synthetic-ignored'] } },
    { id: 'auto-stream', model: 'openrouter/auto', streaming: true },
    { id: 'bound-stop', model: 'anthropic/claude-sonnet-4', streaming: true, stopped: true, bound: true,
        routing: { order: [], only: ['anthropic'], ignore: [] } },
    { id: 'instruct-buffered', model: selectedModel, bound: true, template: 'chatml' },
    { id: 'instruct-jinja-stream', model: selectedModel, streaming: true, template: 'jinja' },
    { id: 'free-buffered', model: 'risu/free' },
    { id: 'glm5-tokenizer-buffered', model: selectedModel, customTokenizer: 'glm5' },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Reply = { contentType: 'application/json' | 'text/event-stream'; body: string; held?: boolean }
const event = (delta: object, finish_reason: string | null = null) =>
    'data: ' + JSON.stringify({ model: 'synthetic/upstream-choice', choices: [{ index: 0, delta, finish_reason }] }) + '\r\n\r\n'

function generationReply(profile: Profile): Reply {
    if (profile.streaming) {
        const ending = event({ content: tail }, 'stop') + 'data: [DONE]\r\n\r\n'
        return {
            contentType: 'text/event-stream',
            body: event({ reasoning: thought, content: partial }) + (profile.stopped ? '' : ending),
            held: profile.stopped,
        }
    }
    return {
        contentType: 'application/json',
        body: JSON.stringify({ model: 'synthetic/upstream-choice',
            choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', reasoning: thought, content: partial + tail } }] }),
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

it('captures OpenRouter Send requests, routing, reasoning and reopened results from TypeScript', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const glm5 = new Uint8Array(readFileSync('public' + glm5Path))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Happy DOM does not supply a Node path for loading the tokenizer library's WASM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(glm5.buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const tokenizerLoads: string[] = []
    const cases = []
    for (const profile of profiles) {
        const { id } = profile
        const effectivePresetId = profile.bound ? boundPreset : 'preset-a'
        const database = databaseFor(base, {
            root: {
                ...(profile.customTokenizer ? { customTokenizer: profile.customTokenizer } : {}),
                openrouterKey: key, openrouterRequestModel: 'synthetic/untouched-root',
                openrouterFallback: profile.fallback ?? false, openrouterMiddleOut: profile.middleOut ?? false,
                usePlainFetch: true, useStreaming: profile.streaming ?? false, requestRetrys: 0,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            },
            preset: {
                aiModel: 'openrouter', openrouterRequestModel: profile.model,
                openrouterProvider: profile.routing ?? { order: [], only: [], ignore: [] },
                forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions',
                mainPrompt: 'Synthetic OpenRouter {{metadata::modelname}} / {{metadata::modelinternalid}}.',
                temperature: 37, top_p: 0.72, top_k: 31, frequencyPenalty: 13, PresensePenalty: -20,
                useInstructPrompt: !!profile.template,
                ...(profile.template ? { instructChatTemplate: profile.template } : {}),
                ...(profile.template === 'jinja' ? {
                    JinjaTemplate: '{% for m in messages %}[{{ m.role }}]{{ m.content }}{% endfor %}{% if add_generation_prompt %}[assistant]{% endif %}',
                } : {}),
            },
            conversation: profile.bound ? { promptPresetId: boundPreset } : {},
            messages: (base.messages as Message[]).map(row => row.data === 'First answer.'
                ? precomputedResponseVariants(row, [row.data, priorAlternate]) : row),
        })
        if (profile.bound) {
            const selected = database.botPresets[0]
            database.botPresets = [
                { ...selected, openrouterRequestModel: 'synthetic/active-decoy', useInstructPrompt: false,
                    openrouterProvider: { order: ['synthetic-decoy'], only: [], ignore: [] } },
                { ...selected, id: boundPreset },
            ]
        }
        const runtime = await installCase(database, 'openrouter-' + id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const records = await storedRecords()
        const presets = [records.preset]
        if (profile.bound) {
            const bound = await getPersistentDataStore().readPreset(boundPreset)
            presets.push(JSON.parse(JSON.stringify(bound!.value)))
        }
        const before = (await storedConversation()).message
        const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: Reply }[] = []
        const catalogRequests: { url: string; method: string; headers: Record<string, string>; reply: typeof catalogReply }[] = []
        const unexpected: string[] = []
        let transportSignal: AbortSignal | null | undefined
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url === glm5Path) {
                tokenizerLoads.push(id)
                return new Response(glm5)
            }
            if (url === catalog && profile.model === 'risu/free') {
                const request = new Request(input, init)
                const headers = Object.fromEntries([...request.headers].map(([name, value]) => [name.toLowerCase(), value]))
                catalogRequests.push({ url, method: request.method, headers, reply: catalogReply })
                return Response.json(catalogReply)
            }
            if (url !== endpoint || !init) {
                unexpected.push(url)
                throw new Error('Unexpected OpenRouter fixture request')
            }
            const reply = generationReply(profile)
            const headers = Object.fromEntries([...new Headers(init.headers)].map(([name, value]) => [name.toLowerCase(), value]))
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized OpenRouter request')
            requests.push({ url, method: init.method ?? '', headers, body, reply })
            transportSignal = init.signal
            return fixtureResponse(reply, transportSignal)
        })
        const abort = new AbortController()
        const reservation = profile.stopped ? reserveGeneration(() => abort.abort()) : null
        if (profile.stopped && !reservation) throw new Error('Could not reserve the stopped OpenRouter test')
        const alerts = observeAlerts()
        resetScriptCache()
        const started = Date.now()
        const pending = sendChat({ historyLimit: false, signal: abort.signal }, reservation ?? undefined)
        let returned: boolean
        let stoppedBeforeCleanup: boolean | undefined
        let ended: number
        try {
            if (profile.stopped) {
                await vi.waitFor(() => expect(runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data)
                    .toBe(withThought(partial)), { timeout: 10_000 })
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable in the OpenRouter harness')
                stop()
            }
            returned = await pending
            stoppedBeforeCleanup = transportSignal?.aborted
            await runtime.flushPendingDataLocally('openrouter-result-' + id)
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
        expect(returned, id).toBe(!profile.stopped)
        if (profile.stopped) expect(stoppedBeforeCleanup, id).toBe(true)
        expect(catalogRequests, id).toEqual(profile.model === 'risu/free' ? [{
            url: catalog, method: 'GET', headers: { authorization: 'Bearer ' + key, 'content-type': 'application/json' },
            reply: catalogReply,
        }] : [])
        expect(requests, id).toHaveLength(1)
        expect(requests[0], id).toMatchObject({ url: endpoint, method: 'POST', headers: {
            authorization: 'Bearer ' + key, 'content-type': 'application/json', 'x-title': 'RisuAI',
            'http-referer': 'https://risuai.xyz',
        } })
        const body = JSON.parse(requests[0].body)
        expect(body, id).toMatchObject({
            model: profile.model === 'risu/free' ? freeModel : profile.model,
            stream: profile.streaming ?? false, transforms: profile.middleOut ? ['middle-out'] : [],
        })
        expect(body.route, id).toBe(profile.fallback ? 'fallback' : undefined)
        const provider = Object.fromEntries(Object.entries(profile.routing ?? {}).filter(([, values]) => values.length))
        expect(body.provider, id).toEqual(Object.keys(provider).length ? provider : undefined)
        if (profile.template) {
            expect(presets.at(-1), id).toMatchObject({ useInstructPrompt: true, instructChatTemplate: profile.template })
            // The empty NewChat system turn survives in the prompt but is omitted from the messages array.
            expect(body.prompt, id).toContain(profile.template === 'jinja'
                ? '[system][assistant]Synthetic greeting.'
                : '<|im_start|>system\n<|im_end|>\n<|im_start|>assistant\nSynthetic greeting.')
            expect(body.prompt, id).toMatch(/Synthetic OpenRouter .*Synthetic greeting\..*First question\..*First answer\..*Second question\./s)
            expect(body.prompt, id).toMatch(profile.template === 'jinja' ? /\[assistant\]$/ : /<\|im_start\|>assistant\n$/)
            expect(body.prompt, id).not.toContain('[Start a new chat]')
            expect(body, id).not.toHaveProperty('messages')
        } else {
            expect(body.messages, id).toEqual(expect.arrayContaining([expect.objectContaining({ role: 'assistant', content: 'First answer.' })]))
        }
        for (const hidden of [key, String(base.preset.proxyKey), priorAlternate]) expect(requests[0].body, id).not.toContain(hidden)

        const reopened = createPersistentDataStore()
        await reopened.open()
        const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
        expect(saved.slice(0, before.length), id).toEqual(before)
        expect(saved, id).toHaveLength(before.length + 1)
        const output = outputObservation(saved.at(-1), started, ended)
        expect(output, id).toMatchObject({
            role: 'char', text: withThought(profile.stopped ? partial : partial + tail),
            generationInfo: { model: 'openrouter-' + profile.model },
            timeWithinSend: true, chatIdIsGenerationId: true,
        })
        cases.push({ id, database: { root: records.root, presets, character: records.character },
            effectivePresetId, catalog: catalogRequests[0], requests, output, stopped: profile.stopped ?? false })
    }
    // Only the profile that names the GLM5 tokenizer counts with its model.
    expect(tokenizerLoads).toEqual(['glm5-tokenizer-buffered'])
    writeFreshCapture('RISUNEST_STOCK_OPENROUTER_SEND_ORACLE', { schema: 1, cases })
}, 120_000)
