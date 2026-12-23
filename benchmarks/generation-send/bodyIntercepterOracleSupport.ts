import { expect, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { bodyIntercepterStore } from '../../src/ts/stores.svelte'
import { runBodyIntercepters } from '../../src/ts/process/nativePluginHost'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import { fetchTarget } from '../rust-core-oracles/providerFetch'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, secretPaths, storedConversation, storedRecords,
    type Base, type Overrides, type RecordValue,
} from './openaiOracleSupport'

type Intercepter = 'edit' | 'falsy' | 'throw' | 'second'
// `reply` names the reply of each request in order; the last one answers any further request.
export type IntercepterCase = { id: string; reply: string | string[]; streaming?: boolean; chain?: Intercepter[]; root?: RecordValue; preset?: RecordValue }
export type IntercepterReply = { status: number; contentType: string; body: string }
export type IntercepterFamily = {
    // The set under tests/fixtures/rust-core/native-generation/body-intercepters.
    set: string
    // The stored records the overrides apply to; the OpenAI-compatible Send base when absent.
    base?: Base
    // The synthetic credential of the request, which no interceptor may receive.
    key: string
    // The label of the request body, buffered then streamed.
    requestLabels: [string, string]
    url: (streaming: boolean) => string
    overrides: (streaming: boolean) => Overrides
    replies: Record<string, IntercepterReply>
    // Request paths the send fetches from the app bundle, such as tokenizer models, and the files that serve them.
    assets?: Record<string, string>
    activateRoots: () => void
    generator: string
    tsSources: string[]
}

const thrown = 'Synthetic interceptor failure.'
// Every interceptor returns a new value and leaves its argument unchanged.
function mark(body: unknown, field: string): unknown {
    if (typeof body === 'string') return body.endsWith('}') ? `${body.slice(0, -1)},"${field}":true}` : `${body} [${field}]`
    if (body !== null && typeof body === 'object' && !Array.isArray(body)) return { ...body, [field]: true }
    return body
}
const intercepters: Record<Intercepter, (body: unknown) => unknown> = {
    edit: body => mark(body, 'synthetic_first'),
    falsy: () => undefined,
    throw: () => { throw new Error(thrown) },
    second: body => mark(body, 'synthetic_second'),
}
const fullChain: Intercepter[] = ['edit', 'falsy', 'throw', 'second']

type Round = { label: string; form: 'object' | 'text'; body: string; answer: string }

/** What TS sends for a request label after the chain: the pump answer's value as globalFetch or fetchNative sends it. */
function sentBody(round: Round) {
    const answer = JSON.parse(round.answer) as { ok: true; value?: unknown }
    if (!('value' in answer)) return round.body
    if (round.form === 'text') {
        expect(typeof answer.value, round.label).toBe('string')
        return answer.value as string
    }
    return JSON.stringify(answer.value)
}

/**
 * Runs each case through real Send with synthetic interceptors in the plugin store, then answers each recorded
 * interceptor round with the native pump, which must give back the body TS sent.
 */
export async function recordBodyIntercepters(family: IntercepterFamily) {
    for (const level of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})
    const set = readOracleCases<IntercepterCase>('native-generation/body-intercepters', family.set)
    const base = family.base ?? readBase(readOracleCases('native-generation/openai-compatible', 'send'))
    const results: (RecordValue & { database: { root?: RecordValue } })[] = []
    for (const entry of set.cases) {
        const streaming = entry.streaming === true
        const overrides = family.overrides(streaming)
        const input = databaseFor(base, { ...overrides, root: { ...overrides.root, ...entry.root }, preset: { ...overrides.preset, ...entry.preset } })
        const runtime = await installCase(input, `body-intercepters-${family.set}-${entry.id}`, family.activateRoots)
        const database = await storedRecords()
        const before = (await storedConversation()).message
        const names = typeof entry.reply === 'string' ? [entry.reply] : entry.reply
        const url = family.url(streaming)
        const requests: { method: string; path: string; body: string }[] = []
        const replies: IntercepterReply[] = []
        const unexpected: string[] = []
        // Whether each request the app's `fetch` received reached the fixture.
        const reached: boolean[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (request, init) => {
            const href = typeof request === 'string' ? request : request instanceof URL ? request.href : request.url
            const asset = family.assets?.[href]
            if (asset) return new Response(new Uint8Array(readFileSync(asset)))
            const resolved = new URL(href, globalThis.location.href)
            if (resolved.href !== url) {
                // A URL the app's `fetch` refuses throws as it does there; any other destination is a fixture error.
                await fetchTarget(href).catch((error: unknown) => { reached.push(false); throw error })
                unexpected.push(resolved.pathname)
                throw new Error('Unexpected body interceptor fixture destination')
            }
            const body = init?.body
            if (typeof body !== 'string' && !ArrayBuffer.isView(body)) throw new Error('Expected a serialized request body')
            requests.push({ method: init?.method ?? '', path: resolved.pathname, body: typeof body === 'string' ? body : new TextDecoder().decode(body) })
            reached.push(true)
            const reply = family.replies[names[Math.min(replies.length, names.length - 1)]]
            replies.push(reply)
            return new Response(reply.body, { status: reply.status, headers: { 'content-type': reply.contentType } })
        })
        const rounds: Omit<Round, 'answer'>[] = []
        let recording = true
        const chain = entry.chain ?? fullChain
        const ids = chain.map((name, index) => {
            const id = `synthetic-body-intercepter-${index}`
            bodyIntercepterStore.push({ id, callback: async (body: unknown, label: string) => {
                if (recording && index === 0) {
                    rounds.push(typeof body === 'string' ? { label, form: 'text', body } : { label, form: 'object', body: JSON.stringify(body) })
                }
                return intercepters[name](body)
            } })
            return id
        })
        const alerts = observeAlerts()
        let returned: boolean | null
        let thrown = false
        try {
            resetScriptCache()
            // A streamed request the app's `fetch` refuses throws out of Send.
            returned = await sendChat({ historyLimit: false }).catch(() => { thrown = true; return null })
            await runtime.flushPendingDataLocally(`body-intercepters-${family.set}-${entry.id}-result`)
            await alerts.drain()
            recording = false
        } finally {
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        const answered: Round[] = []
        try {
            for (const round of rounds) {
                const value = round.form === 'text' ? round.body : JSON.parse(round.body)
                answered.push({ ...round, answer: await runBodyIntercepters(round.label, value) })
            }
        } finally {
            for (const id of ids) bodyIntercepterStore.splice(bodyIntercepterStore.findIndex(entry => entry.id === id), 1)
        }
        expect(unexpected, entry.id).toEqual([])
        // The credential travels in a header or the URL, never in a body an interceptor receives.
        for (const secret of [family.key, base.preset.proxyKey]) {
            if (typeof secret === 'string' && secret) expect(secretPaths(answered, secret), entry.id).toEqual([])
        }
        const label = family.requestLabels[streaming ? 1 : 0]
        const sent = answered.filter(round => family.requestLabels.includes(round.label))
        expect(sent.map(round => round.label), entry.id).toEqual(reached.map(() => label))
        expect(requests.map(request => request.body), entry.id).toEqual(sent.filter((_, index) => reached[index]).map(sentBody))
        const saved = (await storedConversation()).message
        expect(saved.slice(0, before.length), entry.id).toEqual(before)
        const output = saved.length > before.length ? saved.at(-1)!.data : null
        results.push({ database, rounds: answered, requests, replies, output, returned, ...(thrown ? { thrown } : {}), alerts: alerts.shown.map(({ type }) => type) })
    }
    return settleOracle(set, compactRoots(results), { generator: family.generator, tsSources: family.tsSources })
}
