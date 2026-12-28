import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { activeRerollConversations } from '../../src/ts/durableReroll'
import { recoverRerollMessages, type RerollRecovery } from '../../src/ts/responseVariants'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import type { Chat, Message } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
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

/** One send over a conversation that holds the record of a reroll. */
type RecordCase = {
    id: string
    mode: 'ordinary' | 'continue'
    auto?: boolean // continue until the reply ends with punctuation
    messages: Message[]
    record: RerollRecovery
    replies: string[]
}

const set = readOracleCases<RecordCase>('native-generation', 'reroll-record')
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const url = 'https://synthetic-proxy.invalid/v1/chat/completions'

const reply = (text: string) => ({
    model: 'synthetic-upstream', choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }],
})

/** Each generated row ID becomes its order of appearance, so the capture is the same in every run. */
function namer(known: Set<string>) {
    const names = new Map<string, string>()
    return (id: string | undefined) => {
        if (id === undefined) return null
        if (known.has(id)) return id
        if (!names.has(id)) names.set(id, `{reply-${names.size + 1}}`)
        return names.get(id)!
    }
}

/** Recovery gives the candidates it builds generated IDs. */
function withStableIds(value: Message[]): Message[] {
    const names = new Map<string, string>()
    return JSON.parse(JSON.stringify(value).replace(/[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/g, id => {
        if (!names.has(id)) names.set(id, `{settled-${names.size + 1}}`)
        return names.get(id)!
    }))
}

/** Sends while the reroll of the record runs, or after it ended without settling the record. */
async function send(entry: RecordCase, running: boolean) {
    const { mode, auto = false, messages, record, replies } = entry
    const id = entry.id + (running ? '' : '-left')
    const runtime = await installCase(databaseFor(base, {
        root: { usePlainFetch: true, useStreaming: false, requestRetrys: 0, removeIncompleteResponse: false,
            autoContinueChat: auto, autoContinueMinTokens: 0 },
        preset: { aiModel: 'reverse_proxy', customProxyRequestModel: 'synthetic-default', forceReplaceUrl: url },
        conversation: { rerollRecovery: record as unknown as RecordValue },
        messages,
    }), 'reroll-record-' + id, () => {
        startup.ready = true
        for (const activate of startup.roots.splice(0)) activate()
    })
    const database = await storedRecords()
    const before = await storedConversation()
    // The store must hand the send exactly the record of the case.
    expect(before.rerollRecovery, id).toEqual(record)
    expect(before.message, id).toEqual(messages)
    const bodies: string[] = []
    const rounds: Chat[] = []
    let first: Chat | undefined
    const unexpected: string[] = []
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const target = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        const body = typeof init?.body === 'string' ? init.body
            : ArrayBuffer.isView(init?.body) ? new TextDecoder().decode(init.body) : null
        if (target !== url || body === null || bodies.length >= replies.length) {
            unexpected.push(target)
            throw new Error('Unexpected request for ' + id)
        }
        await runtime.flushPendingDataLocally('reroll-record-round-' + id)
        const conversation = await storedConversation()
        if (bodies.length) rounds.push(conversation)
        else first = conversation
        bodies.push(body)
        return Response.json(reply(replies[bodies.length - 1]))
    })
    const alerts = observeAlerts()
    resetScriptCache()
    let returned: boolean
    activeRerollConversations.set(running ? ['conversation'] : [])
    try {
        returned = await sendChat({ continue: mode === 'continue', historyLimit: false })
        await runtime.flushPendingDataLocally('reroll-record-result-' + id)
        await alerts.drain()
    } finally {
        activeRerollConversations.set([])
        fetch.mockRestore()
        alerts.unsubscribe()
    }
    expect(unexpected, id).toEqual([])
    expect(alerts.shown, id).toEqual([])
    expect(bodies, id).toHaveLength(replies.length)
    const reopened = createPersistentDataStore()
    await reopened.open()
    rounds.push((await reopened.readConversation('character', 'conversation'))!.value)
    return { database, returned, requests: bodies.map((body, index) => ({ body, reply: reply(replies[index]) })), first: first!, rounds }
}

async function capture(entry: RecordCase) {
    const { id, messages, record } = entry
    const { database, returned, requests, rounds } = await send(entry, true)
    const name = namer(new Set([...messages, ...record.original, ...Object.values(record.outputs)].map(message => message.chatId!)))
    const rows = (values: Message[]) => values.map(({ chatId, role, data }) => ({ id: name(chatId), role, data }))
    const observed = rounds.map(conversation => {
        const recovery = conversation.rerollRecovery!
        const { outputs, startIndex, firstOutput, ...rest } = recovery
        const { outputs: _outputs, startIndex: _start, firstOutput: _first, ...given } = record
        expect(rest, id).toEqual(given)
        return {
            rows: rows(conversation.message),
            tracked: JSON.stringify(recovery) !== JSON.stringify(record),
            startIndex, firstOutput: firstOutput ? { id: name(firstOutput.id), offset: firstOutput.offset } : null,
            // The store orders these keys by ID, and the generated IDs change with every run.
            outputs: Object.entries(outputs).map(([key, message]) => ({ id: name(key)!, data: message.data }))
                .sort((left, right) => left.id < right.id ? -1 : 1),
            // What opening the chat again shows, with this record and with the record the send found.
            recovered: rows(recoverRerollMessages(conversation)),
            recoveredUntracked: rows(recoverRerollMessages({ ...conversation, rerollRecovery: record })),
        }
    })
    const left = await send(entry, false)
    // The send ends the reroll first and goes on from the reply that the chat shows.
    const settled = withStableIds(left.first.message)
    return {
        database, returned, requests, rounds: observed,
        left: {
            settled, returned: left.returned, requests: left.requests,
            rounds: left.rounds.map(conversation => {
                expect(conversation.rerollRecovery, id).toBeUndefined()
                return conversation.message.map(({ role, data, responseVariants }) => ({
                    role, data, candidates: responseVariants?.candidates.map(candidate => candidate.messages.map(message => message.data)) ?? null,
                }))
            }),
        },
    }
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('captures sends over the record of an unfinished reroll', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const results = []
    for (const entry of set.cases) results.push(await capture(entry))
    settleOracle(set, compactRoots(results), {
        generator: import.meta.url, tsSources: [...tsSources, 'src/ts/responseVariants.ts', 'src/ts/durableReroll.ts',
            'src/ts/process/interruptedReroll.ts', 'src/ts/process/generationConversationOperation.ts'],
    })
}, 120_000)
