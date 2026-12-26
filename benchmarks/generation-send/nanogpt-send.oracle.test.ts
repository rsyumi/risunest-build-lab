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
const origin = 'https://nano-gpt.com'
const regular = origin + '/api/v1/chat/completions'
const subscription = origin + '/api/subscription/v1/chat/completions'
const key = 'synthetic-nanogpt-key-521a'
const boundPreset = 'preset-nanogpt-bound'
const model = 'deepseek/deepseek-chat'
const manualModel = 'synthetic/tenant/manual-chat'
const displayName = 'Synthetic DeepSeek Catalog Name'
const shortQuestion = 'Second question.'
const longQuestion = 'Second question. 한국어 처리와 일본어文章の分割を確かめます。'
const partial = 'Synthetic partial 한글 🦊.'
const tail = ' Synthetic final segment.'
const thought = 'Synthetic NanoGPT reasoning.'
const withThought = (text: string) => '<Thoughts>\n' + thought + '\n</Thoughts>\n' + text

const profiles = [
    { id: 'catalog-buffered', model, displayName, endpoint: regular, provider: 'synthetic-route', streaming: false, stopped: false, question: shortQuestion },
    { id: 'catalog-stream', model, displayName, endpoint: regular, provider: '', streaming: true, stopped: false, question: longQuestion },
    { id: 'subscription-manual-stop', model: manualModel, displayName: '', endpoint: subscription, provider: '', streaming: true, stopped: true, question: longQuestion },
] as const

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Reply = { contentType: 'application/json' | 'text/event-stream'; body: string; held?: boolean }
const event = (delta: object, finish_reason: string | null = null) =>
    'data: ' + JSON.stringify({ model: 'synthetic/upstream-choice', choices: [{ index: 0, delta, finish_reason }] }) + '\r\n\r\n'

function generationReply(streaming: boolean, stopped: boolean): Reply {
    if (streaming) {
        const ending = event({ content: tail }, 'stop') + 'data: [DONE]\r\n\r\n'
        return {
            contentType: 'text/event-stream',
            body: event({ reasoning_content: thought, content: partial }) + (stopped ? '' : ending),
            held: stopped,
        }
    }
    return {
        contentType: 'application/json',
        body: JSON.stringify({ model: 'synthetic/upstream-choice',
            choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', reasoning_content: thought, content: partial + tail } }] }),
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

it('captures NanoGPT Send on both routes, including root settings and a reopened Stop', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const cases = []
    for (const profile of profiles) {
        const { id, stopped, streaming } = profile
        const usesSubscription = profile.endpoint === subscription
        const effectivePresetId = usesSubscription ? boundPreset : 'preset-a'
        const database = databaseFor(base, {
            root: {
                nanogptKey: key, nanogptRequestModel: profile.model, nanogptRequestModelName: profile.displayName,
                nanogptProvider: profile.provider, nanogptUseSubscriptionEndpoint: usesSubscription,
                // NanoGPT's model has no explicit tokenizer, even when another proxy tokenizer is selected.
                customTokenizer: 'llama', usePlainFetch: true, useStreaming: streaming, requestRetrys: 0,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            },
            preset: {
                aiModel: 'nanogpt', forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions',
                mainPrompt: 'Synthetic NanoGPT {{metadata::modelname}} / {{metadata::modelinternalid}}.',
                temperature: 37, top_p: 0.72, top_k: 31, frequencyPenalty: 13, PresensePenalty: -20,
            },
            conversation: usesSubscription ? { promptPresetId: boundPreset } : {},
            messages: (base.messages as Message[]).map(row => row.data === shortQuestion
                ? { ...row, data: profile.question } : row),
        })
        if (usesSubscription) {
            const preset = database.botPresets[0]
            const bound = {
                ...preset, id: boundPreset,
                nanogptKey: 'synthetic-preset-decoy-key', nanogptRequestModel: 'synthetic/preset-decoy',
                nanogptRequestModelName: 'Synthetic Preset Decoy', nanogptProvider: 'synthetic-preset-decoy-route',
                nanogptUseSubscriptionEndpoint: false,
            }
            database.botPresets = [{ ...preset, aiModel: 'reverse_proxy' }, bound]
        }
        const runtime = await installCase(database, 'nanogpt-' + id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const records = await storedRecords()
        const presets = [records.preset]
        if (usesSubscription) {
            const bound = (await getPersistentDataStore().readPreset(boundPreset))!.value
            expect(bound, id).toMatchObject({ nanogptRequestModel: 'synthetic/preset-decoy', nanogptUseSubscriptionEndpoint: false })
            presets.push(JSON.parse(JSON.stringify(bound)))
        }
        const before = (await storedConversation()).message
        const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: Reply }[] = []
        const unexpected: string[] = []
        let transportSignal: AbortSignal | null | undefined
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url !== profile.endpoint || !init) {
                unexpected.push(url)
                throw new Error('Unexpected NanoGPT fixture request')
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized NanoGPT request')
            const headers = Object.fromEntries([...new Headers(init.headers)].map(([name, value]) => [name.toLowerCase(), value]))
            const reply = generationReply(streaming, stopped)
            requests.push({ url, method: init.method ?? '', headers, body, reply })
            transportSignal = init.signal
            return fixtureResponse(reply, transportSignal)
        })
        const abort = new AbortController()
        const reservation = stopped ? reserveGeneration(() => abort.abort()) : null
        if (stopped && !reservation) throw new Error('Could not reserve the stopped NanoGPT test')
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
                    .toBe(withThought(partial)), { timeout: 10_000 })
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable in the NanoGPT harness')
                stop()
            }
            returned = await pending
            stoppedBeforeCleanup = transportSignal?.aborted
            await runtime.flushPendingDataLocally('nanogpt-result-' + id)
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
        expect(request, id).toMatchObject({ url: profile.endpoint, method: 'POST', headers: {
            authorization: 'Bearer ' + key, 'content-type': 'application/json',
        } })
        expect(request.headers['x-provider'], id).toBe(profile.provider || undefined)
        const body = JSON.parse(request.body)
        expect(body, id).toMatchObject({ model: profile.model, stream: streaming, max_completion_tokens: 64 })
        expect(body, id).not.toHaveProperty('max_tokens')
        expect(body.messages, id).toEqual(expect.arrayContaining([
            expect.objectContaining({ role: 'system', content: expect.stringContaining('Synthetic NanoGPT NanoGPT / nanogpt.') }),
            expect.objectContaining({ role: 'user', content: profile.question }),
        ]))
        expect(request.body, id).not.toContain(key)

        const reopened = createPersistentDataStore()
        await reopened.open()
        const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
        expect(saved.slice(0, before.length), id).toEqual(before)
        expect(saved, id).toHaveLength(before.length + 1)
        const output = outputObservation(saved.at(-1), started, ended)
        expect(output, id).toMatchObject({
            role: 'char', text: withThought(stopped ? partial : partial + tail),
            generationInfo: { model: 'NanoGPT ' + (profile.displayName || profile.model) + (usesSubscription ? ' [SUB]' : '') },
            timeWithinSend: true, chatIdIsGenerationId: true,
        })
        cases.push({ id, database: { root: records.root, presets, character: records.character },
            effectivePresetId, requests, output, stopped, question: profile.question })
    }
    writeFreshCapture('RISUNEST_STOCK_NANOGPT_SEND_ORACLE', { schema: 1, cases })
}, 120_000)
