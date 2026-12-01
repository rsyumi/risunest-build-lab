import { afterEach, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async (original) => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})

vi.mock('../../src/ts/process/luaRuntime', async (original) => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { getDatabase } from '../../src/ts/storage/database.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, expectEffective, installCase, observeAlerts, observeFetch, outputObservation, readBase,
    secretPaths, startFixture, storedConversation, storedRecords, tsSources, wireRequest, withOrigins, withoutOrigins,
    writeFreshCapture, type Overrides, type RecordValue, type Reply,
} from './openaiOracleSupport'

type SendCase = Overrides & { id: string; note?: string; replies?: Reply[]; differs?: ('url' | 'path' | 'body' | 'headers' | 'generationModel')[]; expectPath?: string }
const set = readOracleCases<SendCase>('native-generation/openai-compatible', 'send')
const base = readBase(set)
const proxyKey = String(base.preset.proxyKey)

const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

it('captures the reverse_proxy request that real sendChat sends to a loopback OpenAI-compatible server', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    expect(proxyKey.length, 'The synthetic key is long enough that a native scrub covers it').toBeGreaterThanOrEqual(8)
    const results: RecordValue[] = []
    const { fixture, dispose } = await startFixture()
    try {
        for (const entry of set.cases) {
            fixture.reset()
            fixture.script(entry.replies ?? [{ kind: 'completion', content: 'Synthetic reply.' }])
            const runtime = await installCase(databaseFor(withOrigins(base, fixture), withOrigins(entry, fixture)), `openai-send-${entry.id}`, activateRoots)
            expect(pluginV2.replacerbeforeRequest.size).toBe(0)
            expect(pluginV2.replacerafterRequest.size).toBe(0)
            expect(getDatabase().aiModel, entry.id).toBe('reverse_proxy')
            expect(getDatabase().useStreaming, entry.id).toBeFalsy()
            expectEffective(entry.id, entry, fixture)
            const database = await storedRecords()
            const before = (await storedConversation()).message
            const { calls, restore } = observeFetch()
            const alerts = observeAlerts()
            resetScriptCache()
            const sendStarted = Date.now()
            let sendEnded: number
            let returned: boolean
            try {
                returned = await sendChat({ historyLimit: false })
                await runtime.flushPendingDataLocally(`openai-send-${entry.id}-result`)
                sendEnded = Date.now()
                await alerts.drain()
            } finally {
                restore()
                alerts.unsubscribe()
            }
            expect(alerts.shown, entry.id).toEqual([])
            expect(returned, entry.id).toBe(true)
            expect(fixture.requestCount, entry.id).toBe(1)
            expect(calls, entry.id).toHaveLength(1)
            const [call] = calls
            const [received] = fixture.requests
            // The bytes TS hands its fetch are the bytes the server receives.
            expect(received.text, entry.id).toBe(call.body)
            expect(Buffer.from(call.body ?? '', 'utf8').equals(received.body), entry.id).toBe(true)
            if (entry.expectPath) expect(received.path, entry.id).toBe(entry.expectPath)
            const saved = await storedConversation()
            expect(saved.message, entry.id).toHaveLength(before.length + 1)
            expect(saved.message.slice(0, before.length), entry.id).toEqual(before)
            const output = outputObservation(saved.message.at(-1), sendStarted, sendEnded)
            expect(output.text, entry.id).toBe('Synthetic reply.')
            const result = withoutOrigins({
                database,
                request: { url: call.url, method: call.method, headers: call.headers, body: call.body },
                wire: wireRequest(received, call.headers),
                preflights: fixture.preflights.map(({ origin, path, requestedMethod, requestedHeaders }) => ({ origin, path, requestedMethod, requestedHeaders })),
                output,
            }, fixture)
            results.push(result)
        }
        const baseline = results[0] as { request: { url: string; headers: unknown; body: string }; wire: { path: string }; output: { generationInfo: { model: string } } }
        set.cases.forEach((entry, index) => {
            const result = results[index] as typeof baseline
            const part = { url: (value: typeof baseline) => value.request.url, path: (value: typeof baseline) => value.wire.path,
                body: (value: typeof baseline) => value.request.body, headers: (value: typeof baseline) => value.request.headers,
                generationModel: (value: typeof baseline) => value.output.generationInfo.model }
            for (const name of entry.differs ?? []) expect(part[name](result), `${entry.id} changes ${name}`).not.toEqual(part[name](baseline))
        })
    } finally {
        await dispose()
    }
    // The synthetic key appears only in the stored root and preset, the Authorization header TS sets and what the server received.
    for (const [index, result] of results.entries()) {
        const id = set.cases[index].id
        const removed = id === 'additional-params-header-removal'
        expect(secretPaths(result, proxyKey), id).toEqual(['$.database.root.proxyKey', '$.database.preset.proxyKey',
            ...(removed ? [] : ['$.request.headers[1][1]', '$.wire.headers[1][1]'])])
    }
    const compact = compactRoots(results as { database: { root?: RecordValue } }[])
    writeFreshCapture('RISUNEST_OPENAI_SEND_ORACLE', { schema: set.schema, cases: set.cases.map((entry, index) => ({ id: entry.id, result: compact[index] })) })
    expect(settleOracle(set, compact, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 240000)
