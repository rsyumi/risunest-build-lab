import { createHash } from 'node:crypto'
import { readFileSync, writeFileSync } from 'node:fs'
import { expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'

import baseline from '../../tests/fixtures/native-generation/ollama-text.json'
import fixture from '../../tests/fixtures/native-generation/ollama-auto-continue.json'
import { characterFormatUpdate } from '../../src/ts/characters'
import { isGenerationReserved } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { deriveEffectivePresetMirrors, getDatabase, normalizeDatabaseDefaults, setDatabase, type Database, type Message } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { getPersistentDataRuntime } from '../../src/ts/storage/persistentDataRuntime.svelte'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { projectCompleteScalableWorkingSet } from '../../src/ts/storage/workingSetCatalog'
import { selectedCharID } from '../../src/ts/stores.svelte'
import { tokenize } from '../../src/ts/tokenizer'
import { isLastCharPunctuation } from '../../src/ts/util'

const lifecycle = vi.hoisted(() => ({ start: [] as (() => void)[], dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        let dispose: (() => void) | undefined
        lifecycle.start.push(() => {
            dispose = actual.effect_root(fn)
            lifecycle.dispose.push(dispose)
        })
        return () => dispose?.()
    } } satisfies typeof actual
})

const target = { characterId: 'character', conversationId: 'conversation' }
const messages: Message[] = [...fixture.messages as Message[], { role: 'user', data: fixture.input, chatId: 'message-c' }]
const replies = fixture.replies.map((_, index) => fixture.replies.slice(0, index + 1).join(''))

async function run(stop: boolean) {
    const database = normalizeDatabaseDefaults(structuredClone({
        ...baseline.root, ...fixture.settings, botPresets: [baseline.preset],
        characters: [{ ...baseline.character, chats: [{ ...baseline.conversation, message: messages }] }],
    }) as unknown as Database)
    characterFormatUpdate(database.characters[0])
    deriveEffectivePresetMirrors(database)
    deriveEffectivePersonaMirrors(database)
    const store = getPersistentDataStore()
    const { revision } = await store.replaceFromDatabase(database)
    setDatabase(projectCompleteScalableWorkingSet(database, target.characterId, revision, new Set([target.characterId])))
    selectedCharID.set(0)
    for (const start of lifecycle.start.splice(0)) start()
    const runtime = getPersistentDataRuntime()
    await runtime.initializeActiveWorkingSet(getDatabase())
    await runtime.flushPendingDataLocally('synthetic-auto-continue-before')

    const readRows = async () => (await store.readConversation(target.characterId, target.conversationId))!.value.message
    const before = await readRows()
    const requests: { method: string, path: string, body: unknown, rows: Message[] }[] = []
    const notifications: { title: string, body: string | undefined }[] = []
    const faults: string[] = []
    const controller = new AbortController()
    let stopped = false
    const maximum = stop ? 2 : replies.length

    vi.stubGlobal('Notification', class {
        static permission = 'granted'
        constructor(title: string, options?: NotificationOptions) { notifications.push({ title, body: options?.body }) }
    })
    vi.stubGlobal('fetch', (async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        const round = requests.length
        if (url !== 'http://synthetic-ollama.invalid:80/api/chat' || init?.method !== 'POST'
            || typeof init.body !== 'string' || round >= maximum) {
            faults.push('unexpected HTTP request')
            throw new Error('Blocked unexpected synthetic Auto Continue oracle request')
        }
        const request = { method: init.method, path: new URL(url).pathname, body: JSON.parse(init.body), rows: await readRows() }
        requests.push(request)
        if (stop && round === 1) {
            stopped = true
            controller.abort()
            throw controller.signal.reason
        }
        return new Response(JSON.stringify({ model: 'synthetic-model', done: true,
            message: { role: 'assistant', content: fixture.replies[round] },
        }), { headers: { 'Content-Type': 'application/json' } })
    }) satisfies typeof fetch)

    const sent = await sendChat({ signal: controller.signal })
    const rows = await readRows()
    expect(faults).toEqual([])
    expect(isGenerationReserved()).toBe(false)
    expect(requests).toHaveLength(maximum)
    expect(requests[0].rows).toEqual(before)
    expect(stopped).toBe(stop)
    for (const [index, { body, rows }] of requests.entries()) {
        expect(rows.slice(0, before.length)).toEqual(before)
        if (index === 0) continue
        expect(body).toMatchObject({ stream: false, messages: expect.arrayContaining([
            { role: 'assistant', content: replies[index - 1] },
        ]) })
        expect(rows).toHaveLength(before.length + 1)
        expect(rows.at(-1)?.data).toBe(replies[index - 1])
    }
    expect(rows.slice(0, -1)).toEqual(before)
    expect(rows.at(-1)?.data).toBe(stop ? replies[0] : replies.at(-1))
    expect(notifications).toEqual(stop ? [] : [{ title: 'RisuNest', body: replies.at(-1) }])
    if (stop) expect(rows).toEqual(requests[1].rows)
    else expect(sent).toBe(true)
    return { requests, rows, notifications, faults }
}

it('records real buffered Auto Continue through both predicates and stopping the held follow-up', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    try {
        await getPersistentDataStore().open()
        const complete = await run(false)
        const stopped = await run(true)
        expect(stopped.requests.map(request => request.body)).toEqual(complete.requests.slice(0, 2).map(request => request.body))
        const tokens = await Promise.all(replies.map(reply => tokenize(reply)))
        const punctuation = replies.map(isLastCharPunctuation)
        const minimum = fixture.settings.autoContinueMinTokens
        expect(tokens).toEqual(fixture.combinedReplyTokens)
        expect(punctuation).toEqual([true, false, true])
        expect(tokens[0]).toBeLessThan(minimum)
        expect(tokens[0] + tokens[1]).toBeGreaterThanOrEqual(minimum)
        expect(tokens[2]).toBeLessThan(minimum)
        const output = process.env.RISUNEST_OLLAMA_AUTO_CONTINUE_ORACLE
        if (output) {
            const paths = ['benchmarks/generation-send/ollama-auto-continue.oracle.test.ts',
                'tests/fixtures/native-generation/ollama-auto-continue.json', 'tests/fixtures/native-generation/ollama-text.json',
                'src/ts/process/index.svelte.ts', 'src/ts/process/generationResponseApplication.ts', 'src/ts/tokenizer.ts']
            const sourceHashes = Object.fromEntries(paths.map(path => [path,
                createHash('sha256').update(readFileSync(path)).digest('hex')]))
            writeFileSync(output, JSON.stringify({ schema: 1, complete, stopped, tokens, punctuation, sourceHashes }, null, 2) + '\n')
        }
    } finally {
        for (const dispose of lifecycle.dispose.splice(0)) dispose()
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
    }
}, 120000)
