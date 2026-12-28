import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
import { afterAll, expect, it, vi } from 'vitest'
import { CharEmotion } from '../../src/ts/stores.svelte'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { testNetwork } from '../../tests/support/testNetwork'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, storedConversation, storedRecords, tsSources, type Overrides,
} from './openaiOracleSupport'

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

type Entry = Overrides & {
    id: string
    names: string[]
    recentEmotions: string[]
    reply: string
    answer?: string
    vectors?: number[][][]
    tape: number[]
}
const set = readOracleCases<Entry>('emotion', 'send')
const base = readBase(set)
const completions = 'https://api.openai.com/v1/chat/completions'
const embeddings = 'https://synthetic-embedding.invalid/v1/embeddings'

afterAll(() => {
    CharEmotion.set({})
    for (const dispose of startup.dispose.splice(0)) dispose()
})

async function capture(entry: Entry) {
    const { id, names, recentEmotions, reply, answer, vectors, tape } = entry
    const asset = (name: string) => 'assets/' + name + '.png'
    const database = databaseFor(base, {
        ...entry, character: { ...entry.character, emotionImages: names.map(name => [name, asset(name)]) },
    })
    const runtime = await installCase(database, id, () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const records = await storedRecords()
    const before = (await storedConversation()).message
    CharEmotion.set({ character: recentEmotions.map((name, index) => [name, asset(name), index]) })
    resetScriptCache()

    const requests: { url: string; body: unknown }[] = []
    const alerts = observeAlerts()
    const random = Math.random
    let draws = 0
    // Only the classification shuffle between the two model requests consumes this tape.
    const shuffle = vi.spyOn(Math, 'random').mockImplementation(() =>
        requests.length === 1 && answer !== undefined ? tape[draws++] ?? 0 : random())
    const transport = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url).href
        const step = requests.length
        if (url !== (step > 0 && vectors ? embeddings : completions)) {
            testNetwork.check(input)
            throw new Error('Unexpected emotion fixture endpoint')
        }
        const body = init?.body
        if (init?.method !== 'POST' || !(typeof body === 'string' || ArrayBuffer.isView(body))) throw new Error('Expected a JSON POST')
        requests.push({ url, body: JSON.parse(typeof body === 'string' ? body : new TextDecoder().decode(body)) })
        if (step > 0 && vectors) {
            return Response.json({ data: vectors[step - 1].map((embedding, index) => ({ index, embedding })) })
        }
        const content = step === 0 ? reply : answer
        return Response.json({ choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }] })
    })
    try {
        const sent = await sendChat({ historyLimit: false })
        await alerts.drain()
        expect(alerts.shown, id).toEqual([])
        expect(sent, id).toBe(true)
        expect(requests, id).toHaveLength(1 + (vectors?.length ?? Number(answer !== undefined)))
        expect(draws, id).toBe(tape.length)
        await runtime.flushPendingDataLocally(id)
        const rows = (await storedConversation()).message
        expect(rows.slice(0, -1), id).toEqual(before)
        expect(rows.at(-1)?.role, id).toBe('char')
        const emotions = (get(CharEmotion).character ?? []).map(([name]) => name)
        return { database: records, requests, stored: rows.at(-1)!.data, emotions, draws }
    } finally {
        transport.mockRestore()
        shuffle.mockRestore()
        alerts.unsubscribe()
    }
}

it('captures emotion requests, displayed history and stored output through sendChat', async () => {
    const results = []
    for (const entry of set.cases) results.push(await capture(entry))
    settleOracle(set, compactRoots(results), {
        generator: import.meta.url,
        tsSources: [...tsSources, 'src/ts/tokenizer.ts', 'src/ts/process/memory/hypamemory.ts', 'src/ts/process/inlayScreen.ts'],
    })
})
