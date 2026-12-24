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
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    startFixture, writeFreshCapture,
} from './openaiOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const endpoint = 'https://api.tringpt.com//api'
const key = 'synthetic-novellist-key-4125'
const tokenizerAsset = '/token/trin/spiece.model'
const character = 'Synthetic character'
const profiles = [
    { id: 'two-speakers', body: { data: ['First.」Synthetic user 「Second.」'] }, text: '「First.」' },
    { id: 'damsel-streaming-on', body: { data: ['夜空 🦊」'] }, text: '「夜空 🦊」' },
    { id: 'empty-text', body: { data: [''] }, text: '「」' },
    // Only a matching suffix can trim the opening speaker and quote that unstringlizeAIN prepends.
    { id: 'zero-results', body: { data: [''] }, persona: character + ' 「' },
    { id: 'error-token', body: { error: 'Invalid token' } },
    { id: 'same-name', body: { data: ['Shared name.」'] }, persona: character, text: '「Shared name.」' },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

function activateRoots() {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

async function warmTokenizer(tokenizerAsset: string) {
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
    return asset
}

it('captures buffered NovelList Send and its stored replies across both stock models', async () => {
    const asset = await warmTokenizer(tokenizerAsset)
    const { fixture, dispose } = await startFixture()
    const forward = globalThis.fetch
    const cases = []
    try {
        for (const { id, body, persona, text } of profiles) {
            const damsel = id === 'damsel-streaming-on'
            const failing = id === 'error-token'
            const model = damsel ? 'novellist_damsel' : 'novellist'
            const biased = damsel || failing
            const database = databaseFor(base, {
                character: { bias: biased ? [['again', 2], ['{{user}}', 0.25]] : [] },
                root: {
                    novellistAPI: key, usePlainFetch: true, useStreaming: damsel, requestRetrys: failing ? 1 : 0,
                    removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
                },
                preset: {
                    bias: biased ? [['{{char}}\\n夜', -1.5], ['again', 0]] : [],
                    aiModel: model, temperature: 37, forceReplaceUrl: 'https://synthetic-unused.invalid',
                    ainconfig: {
                        top_p: 0.72, top_k: 12, rep_pen: 1.1, rep_pen_slope: 1.4, rep_pen_range: 256,
                        top_a: 0.04, typical_p: 0.85, badwords: 'excluded', stoptokens: '<<|>>END',
                    },
                },
            })
            if (persona) database.personas[0].name = persona
            const runtime = await installCase(database, 'novellist-' + id, activateRoots)
            const records = await storedRecords()
            const before = (await storedConversation()).message
            fixture.reset()
            const reply = { status: 200, contentType: 'application/json', body: JSON.stringify(body) }
            const attempts = failing ? 2 : 1
            fixture.script(Array.from({ length: attempts }, () => ({ kind: 'text', ...reply })))
            const unexpected: string[] = []
            const sent: Headers[] = []
            const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
                const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
                if (url === tokenizerAsset) return new Response(asset.slice())
                if (url !== endpoint || !init) {
                    unexpected.push(url)
                    throw new Error('Unexpected NovelList fixture request')
                }
                sent.push(new Headers(init.headers))
                return forward(fixture.origin + new URL(url).pathname, init)
            })
            const alerts = observeAlerts()
            resetScriptCache()
            const started = Date.now()
            let returned: boolean
            let ended: number
            try {
                returned = await sendChat({ historyLimit: false })
                ended = Date.now()
                await runtime.flushPendingDataLocally('novellist-result-' + id)
                await alerts.drain()
            } finally {
                fetch.mockRestore()
                alerts.unsubscribe()
            }
            expect(unexpected, id).toEqual([])
            expect(returned, id).toBe(!failing)
            expect(alerts.shown, id).toEqual(failing ? [{ type: 'error', msg: 'Invalid api key', submsg: null }] : [])
            expect(fixture.requests, id).toHaveLength(attempts)
            const requests = fixture.requests.map((request, index) => {
                expect(request, id).toMatchObject({ path: '//api', method: 'POST', headers: {
                    authorization: 'Bearer ' + key, 'content-type': 'application/json',
                } })
                const payload = JSON.parse(request.text)
                expect(payload, id).toMatchObject({
                    model: damsel ? 'damsel' : 'supertrin', length: 64, temperature: 0.37,
                    top_p: 0.72, top_k: 12, stoptokens: '「<<|>>END',
                })
                expect(payload.logit_bias, id).toBe(biased ? 'Synthetic character\n夜<<|>>again<<|>>again<<|>>Synthetic user' : undefined)
                expect(payload.logit_bias_values, id).toBe(biased ? '-1.5|0|2|0.25' : undefined)
                expect(payload, id).not.toHaveProperty('stream')
                const headers = Object.fromEntries([...sent[index].keys()].map(name => [name, request.headers[name]]))
                return { url: endpoint, method: request.method, headers, body: request.text, reply }
            })

            const reopened = createPersistentDataStore()
            await reopened.open()
            const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
            expect(saved.slice(0, before.length), id).toEqual(before)
            expect(saved, id).toHaveLength(before.length + (text === undefined ? 0 : 1))
            const row = saved[before.length]
            const output = row ? outputObservation(row, started, ended) : null
            if (text !== undefined) {
                expect(output, id).toMatchObject({
                    role: id === 'same-name' ? 'user' : 'char', text, generationInfo: { model },
                    timeWithinSend: true, chatIdIsGenerationId: true,
                })
            }
            const group = row?.responseVariants
            const variants = group?.candidates.map(candidate => {
                expect(candidate.messages, id).toHaveLength(1)
                const [message] = candidate.messages
                return { role: message.role, text: message.data }
            }) ?? []
            expect(variants, id).toEqual(id === 'two-speakers'
                ? [{ role: 'char', text: '「First.」' }, { role: 'char', text: '「Second.」' }] : [])
            if (group) {
                expect(group.groupId, id).toBe(row.chatId)
                expect(group.selectedId, id).toBe(group.candidates[0].id)
            }
            cases.push({ id, database: records, requests, returned, output, variants, alerts: alerts.shown })
        }
        writeFreshCapture('RISUNEST_STOCK_NOVELLIST_SEND_ORACLE', { schema: 1, cases })
    } finally {
        await dispose()
    }
}, 120_000)

it('captures NovelAI Send bias sequences with the packaged tokenizer', async () => {
    type Bias = [string, number][]
    const set = readOracleCases<{ id: string; preset: Bias; character: Bias }>('native-generation/novelai', 'bias')
    const path = '/token/nai/nerdstash_v2.model'
    const asset = await warmTokenizer(path)
    const results = []
    for (const { id, preset, character } of set.cases) {
        const kayra = id === 'novelai_kayra'
        const endpoint = kayra ? 'https://text.novelai.net/ai/generate' : 'https://api.novelai.net/ai/generate'
        const database = databaseFor(base, {
            root: { novelai: { token: 'synthetic-novelai-token-4b7e' }, usePlainFetch: true, requestRetrys: 0 },
            preset: { aiModel: id, bias: preset, forceReplaceUrl: 'https://synthetic-unused.invalid' },
            character: { bias: character },
        })
        const runtime = await installCase(database, 'bias-' + id, activateRoots)
        const bodies: string[] = []
        const unexpected: string[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url === path) return new Response(asset.slice())
            if (url !== endpoint || typeof init?.body !== 'string') {
                unexpected.push(url)
                throw new Error('Unexpected NovelAI fixture request')
            }
            bodies.push(init.body)
            return Response.json({ output: 'Synthetic NovelAI reply.' })
        })
        const alerts = observeAlerts()
        resetScriptCache()
        try {
            const returned = await sendChat({ historyLimit: false })
            await runtime.flushPendingDataLocally('bias-result-' + id)
            await alerts.drain()
            expect(unexpected, id).toEqual([])
            expect(alerts.shown, id).toEqual([])
            expect(returned, id).toBe(true)
        } finally {
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        expect(bodies, id).toHaveLength(1)
        const body = JSON.parse(bodies[0])
        expect(body.model, id).toBe(kayra ? 'kayra-v1' : 'clio-v1')
        const entries = body.parameters.logit_bias_exp
        expect(entries, id).toEqual([...preset, ...character].map(([, bias]) => ({
            sequence: expect.arrayContaining([expect.any(Number)]), bias, ensure_sequence_finish: false, generate_once: true,
        })))
        results.push(entries)
    }
    settleOracle(set, results, { generator: import.meta.url, tsSources: [
        'src/ts/process/index.svelte.ts', 'src/ts/process/request/request.ts', 'src/ts/tokenizer.ts', 'src/ts/model/modellist.ts',
    ] })
}, 120_000)
