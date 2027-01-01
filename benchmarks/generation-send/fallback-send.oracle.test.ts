import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { language } from '../../src/lang'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import type { triggerscript } from '../../src/ts/process/triggers'
import { getDatabase } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords, tsSources,
} from './openaiOracleSupport'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } } satisfies typeof actual
})

type FallbackCase = {
    id: string
    models: string[]
    retries: number
    blank: boolean
    /** A plugin replacer adds a mark to the last message of the prompt it gets. */
    markPrompt?: boolean
    /** A request trigger adds a mark to the first message of the prompt it gets. */
    markRequest?: boolean
    banned?: string[]
    inlayErrorResponse?: boolean
    root?: Record<string, unknown>
    preset?: Record<string, unknown>
    /** The request function of the last model throws before it sends anything. */
    throws?: boolean
    replies: (string | null)[] // null is a retryable HTTP 400
}

const set = readOracleCases<FallbackCase>('native-generation', 'fallback-send')
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const openai = 'https://api.openai.com/v1/chat/completions'
const cohere = 'https://api.cohere.com/v1/chat'
const markRequest: triggerscript = { type: 'request', comment: '', conditions: [], effect: [
    { type: 'v2GetRequestState', index: '0', indexType: 'value', outputVar: 'current', indent: 0 },
    { type: 'v2ConcatString', source1: 'current', source1Type: 'var', source2: ' [request]', source2Type: 'value', outputVar: 'edited', indent: 0 },
    { type: 'v2SetRequestState', index: '0', indexType: 'value', value: 'edited', valueType: 'var', indent: 0 },
] }
const openAIKey = 'synthetic-openai-key'
const cohereAPIKey = 'synthetic-cohere-key'

function providerReply(url: string, text: string | null) {
    const body = url === openai
        ? text === null ? { error: { message: 'Synthetic openai failure.' } }
            : { model: 'synthetic-upstream', choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }] }
        : text === null ? { message: 'Synthetic cohere failure.' } : { text, finish_reason: 'COMPLETE' }
    return { status: text === null ? 400 : 200, body: JSON.stringify(body) }
}

async function capture(entry: FallbackCase) {
    const { id, models, retries, blank, replies } = entry
    const runtime = await installCase(databaseFor(base, {
        root: {
            openAIKey, cohereAPIKey, usePlainFetch: true, useStreaming: false, requestRetrys: retries,
            removeIncompleteResponse: false, inlayErrorResponse: entry.inlayErrorResponse ?? false, ...entry.root,
            ...(entry.banned && { banCharacterset: entry.banned }),
        },
        ...(entry.markRequest && { character: { triggerscript: [markRequest] } }),
        preset: {
            aiModel: 'reverse_proxy', customProxyRequestModel: 'synthetic-default',
            forceReplaceUrl: 'https://synthetic-unused.invalid/v1/chat/completions',
            fallbackModels: { model: models, memory: [], translate: [], emotion: [], otherAx: [] },
            fallbackWhenBlankResponse: blank, ...entry.preset,
        },
    }), 'fallback-' + id, () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    expect(getDatabase(), id).toMatchObject({
        aiModel: 'reverse_proxy', fallbackModels: { model: models }, fallbackWhenBlankResponse: blank, requestRetrys: retries,
    })
    const database = await storedRecords()
    const before = (await storedConversation()).message
    const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: ReturnType<typeof providerReply> }[] = []
    const unexpected: string[] = []
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        const body = typeof init?.body === 'string' ? init.body
            : ArrayBuffer.isView(init?.body) ? new TextDecoder().decode(init.body) : null
        if ((url !== openai && url !== cohere) || !init || body === null || requests.length >= replies.length) {
            unexpected.push(url)
            throw new Error('Unexpected fallback fixture request')
        }
        const headers = Object.fromEntries([...new Headers(init.headers)].map(([key, value]) => [key.toLowerCase(), value]))
        const reply = providerReply(url, replies[requests.length])
        requests.push({ url, method: init.method ?? '', headers, body, reply })
        return new Response(reply.body, { status: reply.status, headers: { 'content-type': 'application/json' } })
    })

    const alerts = observeAlerts()
    const hooks: { mode: string; input: string; output: string }[] = []
    const mark: Parameters<typeof pluginV2.replacerbeforeRequest.add>[0] = (messages, mode) => messages.map((message, index) => {
        if (index !== messages.length - 1) return message
        const content = message.content + '!'
        hooks.push({ mode, input: message.content, output: content })
        return { ...message, content }
    })
    if (entry.markPrompt) pluginV2.replacerbeforeRequest.add(mark)
    resetScriptCache()
    const started = Date.now()
    let returned = false
    let thrown: string | undefined
    let ended: number
    try {
        const generation = reserveGeneration()
        try {
            returned = await sendChat({ historyLimit: false }, generation!).catch((error: Error) => {
                if (!entry.throws) throw error
                thrown = error.message
                return false
            })
        } finally {
            generation?.release()
        }
        await runtime.flushPendingDataLocally('fallback-' + id + '-result')
        ended = Date.now()
        await alerts.drain()
    } finally {
        pluginV2.replacerbeforeRequest.delete(mark)
        fetch.mockRestore()
        alerts.unsubscribe()
    }

    expect(unexpected, id).toEqual([])
    expect(requests, id).toHaveLength(replies.length)
    for (const { url, method, headers, body } of requests) {
        expect(method, id).toBe('POST')
        expect(headers.authorization, id).toBe('Bearer ' + (url === openai ? openAIKey : cohereAPIKey))
        if (url === openai) expect(JSON.parse(body).model, id).toBe('gpt-4o')
    }
    // A model gets one request more than the retries, and every request starts from the prompt of the first.
    if (id === 'retry-reset') expect(requests.map(r => r.url), id).toEqual([openai, openai, cohere, cohere])
    if (id === 'banned-fallback') expect(requests.map(r => r.url), id).toEqual([openai, openai, openai, cohere, cohere])
    if (id === 'banned-exhausted') expect(requests.map(r => r.url), id).toEqual([openai, openai, openai, cohere, cohere, cohere])
    for (const url of [openai, cohere]) {
        expect(new Set(requests.filter(r => r.url === url).map(r => r.body)).size, id).toBeLessThanOrEqual(1)
    }
    for (const { url, body } of requests) {
        const wire = JSON.parse(body)
        if (entry.markPrompt) expect(url === openai ? wire.messages.at(-1).content : wire.message, id).toBe('Second question.!')
        expect(body.split(' [request]'), id).toHaveLength(entry.markRequest ? 2 : 1)
    }
    const reopened = createPersistentDataStore()
    await reopened.open()
    const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
    expect(saved.slice(0, before.length), id).toEqual(before)
    if (entry.throws) {
        expect(alerts.shown, id).toEqual([])
        expect(thrown, id).toBeTruthy()
        expect(saved, id).toHaveLength(before.length)
        return { database, requests, hooks, returned, thrown, output: null, alerts: alerts.shown }
    }
    expect(saved, id).toHaveLength(before.length + 1)
    const output = outputObservation(saved.at(-1), started, ended)
    expect(alerts.shown, id).toEqual([])
    const failed = ['exhausted', 'banned-once', 'banned-switch', 'banned-exhausted'].includes(id)
    expect(returned, id).toBe(!failed)
    // A final blank or exhausted response leaves the original generation label in place.
    const model = failed || id === 'blank-final' ? 'custom-synthetic-default'
        : ['retry-reset', 'blank-on', 'banned-fallback'].includes(id) ? 'cohere-command-r' : 'gpt4o'
    expect(output, id).toMatchObject({ role: 'char', saying: 'character', generationInfo: { model } })
    if (id === 'exhausted') expect(output.text, id).toContain('Synthetic cohere failure.')
    else if (failed) expect(output.text, id).toBe('```risuerror\n' + language.bannedCharacterset('Hangul') + '\n```')
    else expect(output.text, id).toBe(replies.at(-1)?.trim())
    return { database, requests, hooks, returned, output, alerts: alerts.shown }
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('captures primary Send fallback requests and the adopted reply after a store reload', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const results = []
    for (const entry of set.cases) results.push(await capture(entry))
    settleOracle(set, compactRoots(results), {
        generator: import.meta.url, tsSources: [...tsSources, 'src/ts/process/generationErrorResponse.ts'],
    })
})
