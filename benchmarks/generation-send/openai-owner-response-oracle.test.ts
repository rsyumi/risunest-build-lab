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
import { reserveGeneration, isGenerationReserved } from '../../src/ts/process/generationState'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { language } from '../../src/lang'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, expectEffective, installCase, observeAlerts, observeFetch, outputObservation, readBase,
    secretPaths, startFixture, storedConversation, storedRecords, tsSources, withOrigins, withoutOrigins,
    writeFreshCapture, type Overrides, type RecordValue, type Reply,
} from './openaiOracleSupport'

// `failureText` marks a row whose alert text after the prefix comes from the JS engine (a JSON parse or URL error).
type OwnerCase = Overrides & { id: string; note?: string; replies?: Reply[]; defaultReply?: Reply; failureText?: 'engine-error-text'; action?: 'cancel-held' }
const set = readOracleCases<OwnerCase>('native-generation/openai-compatible', 'owner-response')
const base = readBase(set)
const proxyKey = String(base.preset.proxyKey)
// Rust compares failures through this key of the language table, so the capture names it beside its text.
const prefixKey = 'httpError'
const prefixText = language.errors[prefixKey]

const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

afterEach(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

function failureText(entry: OwnerCase, message: string) {
    if (!message.startsWith(prefixText)) return { prefix: null, text: message, comparison: entry.failureText ?? 'exact' }
    return { prefix: prefixKey, prefixText, rest: message.slice(prefixText.length), comparison: entry.failureText ?? 'exact' }
}

it('records what the user ends with for each reverse_proxy reply kind through real sendChat', async () => {
    vi.spyOn(console, 'log').mockImplementation(() => {})
    vi.spyOn(console, 'debug').mockImplementation(() => {})
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    vi.spyOn(console, 'error').mockImplementation(() => {})
    expect(prefixText.length).toBeGreaterThan(0)
    const results: RecordValue[] = []
    const { fixture, dispose } = await startFixture()
    try {
        for (const entry of set.cases) {
            fixture.reset()
            fixture.setReply(entry.defaultReply ?? { kind: 'error', status: 418, message: 'Unscripted fixture request.' })
            fixture.script(entry.replies ?? [])
            const runtime = await installCase(databaseFor(withOrigins(base, fixture), withOrigins(entry, fixture)), `openai-owner-${entry.id}`, activateRoots)
            expect(pluginV2.replacerbeforeRequest.size).toBe(0)
            expect(pluginV2.replacerafterRequest.size).toBe(0)
            const effective = getDatabase()
            expect(effective.aiModel, entry.id).toBe('reverse_proxy')
            expect(effective.useStreaming, entry.id).toBeFalsy()
            expect(effective.inlayErrorResponse, entry.id).toBeFalsy()
            expect(effective.fallbackModels?.model ?? [], entry.id).toEqual([])
            expectEffective(entry.id, entry, fixture)
            const database = await storedRecords()
            const before = (await storedConversation()).message
            const { calls, restore } = observeFetch()
            const alerts = observeAlerts()
            const controller = new AbortController()
            if (entry.action === 'cancel-held') fixture.hold()
            resetScriptCache()
            const reservation = reserveGeneration()
            expect(reservation, entry.id).not.toBeNull()
            const sendStarted = Date.now()
            let sendEnded: number
            let returned: boolean | undefined
            let thrown: string | null = null
            try {
                const pending = sendChat({ historyLimit: false, signal: controller.signal }, reservation!).catch((error: unknown) => {
                    thrown = error instanceof Error ? `${error.name}: ${error.message}` : String(error)
                    return undefined
                })
                if (entry.action === 'cancel-held') {
                    await fixture.waitForRequests(1)
                    expect(fixture.heldCount, entry.id).toBe(1)
                    controller.abort()
                    await vi.waitFor(() => expect(fixture.abortedCount, entry.id).toBe(1), { timeout: 10_000 })
                    fixture.release()
                }
                returned = await pending
                await runtime.flushPendingDataLocally(`openai-owner-${entry.id}-result`)
                sendEnded = Date.now()
                await alerts.drain()
            } finally {
                reservation!.release()
                restore()
                alerts.unsubscribe()
            }
            expect(isGenerationReserved()).toBe(false)
            expect(calls.map(call => call.url), entry.id).toEqual(fixture.requests.map(request => `${fixture.origin}${request.path}`))
            const arrivals = fixture.requests.map(request => request.text)
            const saved = await storedConversation()
            const succeeded = returned === true
            if (succeeded) {
                expect(saved.message, entry.id).toHaveLength(before.length + 1)
                expect(saved.message.slice(0, before.length), entry.id).toEqual(before)
            } else expect(saved.message, entry.id).toEqual(before)
            results.push(withoutOrigins({
                database,
                returned: returned ?? null,
                thrown,
                alerts: alerts.shown.map(alert => ({ type: alert.type, ...failureText(entry, alert.msg), submsg: alert.submsg })),
                // `unusedReplies` counts scripted replies no request took.
                requests: { count: fixture.requestCount, aborted: fixture.abortedCount, unusedReplies: fixture.scriptLength,
                    attempts: fixture.requests.map(request => ({ origin: request.origin, method: request.method, path: request.path })),
                    everyAttemptSameBody: arrivals.every(text => text === arrivals[0]) },
                stored: succeeded ? { output: outputObservation(saved.message.at(-1), sendStarted, sendEnded) }
                    : { unchanged: true, messageCount: saved.message.length },
            }, fixture))
        }
    } finally {
        await dispose()
    }
    for (const [index, result] of results.entries()) {
        const entry = set.cases[index]
        const echoes = entry.id === 'http-401-echoes-key'
        // TS shows a provider message as it arrived, including a key the provider echoes.
        expect(secretPaths(result, proxyKey), entry.id).toEqual(['$.database.root.proxyKey', '$.database.preset.proxyKey',
            ...(echoes ? ['$.alerts[0].rest'] : [])])
    }
    const compact = compactRoots(results as { database: { root?: RecordValue } }[])
    writeFreshCapture('RISUNEST_OPENAI_OWNER_RESPONSE_ORACLE', { schema: set.schema, cases: set.cases.map((entry, index) => ({ id: entry.id, result: compact[index] })) })
    expect(settleOracle(set, compact, { generator: import.meta.url, tsSources })).toMatch(/written|matched/)
}, 240000)
