import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import type { Message } from '../../src/ts/storage/database.svelte'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, storedConversation, storedRecords, tsSources, type RecordValue,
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

/** A send that reads its whole conversation, of which only the newest rows fit the context. */
type HistoryCase = {
    id: string
    rows: number
    mode?: 'ordinary' | 'continue'
    auto?: boolean // continue until the reply ends with punctuation
    edits?: Record<string, { [K in keyof Message]?: Message[K] | null }> // null removes the field
    character?: RecordValue
    preset?: RecordValue
    replies?: string[]
}

const set = readOracleCases<HistoryCase>('native-generation', 'long-history')
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const url = 'https://synthetic-proxy.invalid/v1/chat/completions'
const words = ['the river turned past old stones', 'nobody answered her question', 'he counted seven lanterns', 'a letter arrived before breakfast']

function messagesOf({ rows, edits = {} }: HistoryCase): Message[] {
    return Array.from({ length: rows }, (_, index) => {
        const role = index % 2 === 0 ? 'user' : 'char'
        const message = {
            role, data: `Row ${index}: ${words[index % 4]} and ${words[(index * 3 + 1) % 4]}.`, chatId: `row-${index}`,
            ...(role === 'char' ? { saying: 'character' } : {}), ...edits[index],
        }
        return Object.fromEntries(Object.entries(message).filter(([, value]) => value !== null)) as unknown as Message
    })
}

const reply = (text: string) => ({
    model: 'synthetic-upstream', choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }],
})

async function capture(entry: HistoryCase) {
    const { id, mode = 'ordinary', auto = false, replies = ['The answer.'] } = entry
    const messages = messagesOf(entry)
    const runtime = await installCase(databaseFor(base, {
        root: { usePlainFetch: true, useStreaming: false, requestRetrys: 0, removeIncompleteResponse: false,
            autoContinueChat: auto, autoContinueMinTokens: 0 },
        preset: { aiModel: 'reverse_proxy', customProxyRequestModel: 'synthetic-default', forceReplaceUrl: url, maxContext: 250,
            ...entry.preset },
        character: entry.character, messages,
    }), 'long-history-' + id, () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const database = await storedRecords()
    const bodies: string[] = []
    const unexpected: string[] = []
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const target = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        const body = typeof init?.body === 'string' ? init.body
            : ArrayBuffer.isView(init?.body) ? new TextDecoder().decode(init.body) : null
        if (target !== url || body === null || bodies.length >= replies.length) {
            unexpected.push(target)
            throw new Error('Unexpected request for ' + id)
        }
        bodies.push(body)
        return Response.json(reply(replies[bodies.length - 1]))
    })
    const alerts = observeAlerts()
    resetScriptCache()
    let returned: boolean
    try {
        returned = await sendChat({ continue: mode === 'continue', historyLimit: false })
        await runtime.flushPendingDataLocally('long-history-result-' + id)
        await alerts.drain()
    } finally {
        fetch.mockRestore()
        alerts.unsubscribe()
    }
    expect(unexpected, id).toEqual([])
    expect(alerts.shown, id).toEqual([])
    expect(returned, id).toBe(true)
    expect(bodies, id).toHaveLength(replies.length)
    const stored = (await storedConversation()).message
    return {
        database, requests: bodies.map((body, index) => ({ body, reply: reply(replies[index]) })),
        count: stored.length, last: { role: stored.at(-1)!.role, data: stored.at(-1)!.data },
    }
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('captures sends whose conversation is longer than the context', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const results = []
    for (const entry of set.cases) results.push(await capture(entry))
    settleOracle(set, compactRoots(results), { generator: import.meta.url, tsSources })
}, 120_000)
