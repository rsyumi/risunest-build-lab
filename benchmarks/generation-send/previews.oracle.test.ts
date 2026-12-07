import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { isDeepStrictEqual } from 'node:util'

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

import * as send from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import { compactRoots, databaseFor, installCase, observeAlerts, readBase, storedRecords, tsSources, type Overrides } from './openaiOracleSupport'

type Case = Overrides & { id: string; family: string }
const set = readOracleCases<Case>('native-generation/previews', 'preview')
const base = readBase(set)

const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Records = Awaited<ReturnType<typeof storedRecords>>
type Fields = Record<string, unknown>

// The stored fields a preview changed, as `record.field`.
function changedFields(before: Records, after: Records) {
    const split = (records: Records) => {
        const { chats, ...character } = records.character as Fields & { chats: Fields[] }
        return { root: records.root, preset: records.preset, character, conversation: chats[0] } as Record<string, Fields>
    }
    const [from, to] = [split(before), split(after)]
    return Object.keys(from).flatMap(record => [...new Set([...Object.keys(from[record]), ...Object.keys(to[record])])]
        .filter(field => !isDeepStrictEqual(from[record][field], to[record][field])).map(field => `${record}.${field}`))
}

it('captures the prompt and request body each wired family previews in TypeScript, with the store unchanged', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Start the real WASM on the WebView path. Its Node loader cannot use happy-dom's document URL.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(readFileSync('public/token/claude/claude.json')).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const forward = globalThis.fetch
    const unexpected: string[] = []
    let counts: { url: string; method: string; body: string; totalTokens: number }[] = []
    // Tokenizer models are served from the repository, and the Google count API answers each text with a total derived
    // from its length; a preview sends nothing else.
    globalThis.fetch = async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (url.startsWith('/token/')) return new Response(new Uint8Array(readFileSync(resolve('public' + url))))
        if (/^https:\/\/generativelanguage\.googleapis\.com\/v1beta\/models\/[^/?]+:countTokens\?key=/.test(url) && typeof init?.body === 'string') {
            const text: string = JSON.parse(init.body).contents[0].parts[0].text
            const totalTokens = Math.max(1, Math.ceil(text.length / 5))
            counts.push({ url, method: init.method ?? '', body: init.body, totalTokens })
            return Response.json({ totalTokens })
        }
        unexpected.push(url)
        throw new Error('Unexpected preview request')
    }
    const store = getPersistentDataStore()
    const results = []
    try {
        for (const entry of set.cases) {
            const runtime = await installCase(databaseFor(base, entry), `preview-${entry.id}`, activateRoots)
            const database = await storedRecords()
            const revision = (await store.readRoot()).revision
            const alerts = observeAlerts()
            counts = []
            let returned: { prompt: boolean; body: boolean }
            let prompt: unknown
            let body: unknown
            try {
                resetScriptCache()
                const promptReturned = await send.sendChat({ preview: true, historyLimit: false })
                prompt = JSON.parse(JSON.stringify(send.previewFormated))
                resetScriptCache()
                const bodyReturned = await send.sendChat({ previewPrompt: true, historyLimit: false })
                // A character that escapes its output shows the escaped body, which is no longer JSON.
                body = entry.character?.escapeOutput ? send.previewBody : JSON.parse(send.previewBody)
                returned = { prompt: promptReturned, body: bodyReturned }
                await runtime.flushPendingDataLocally(`preview-${entry.id}-result`)
                await alerts.drain()
            } finally {
                alerts.unsubscribe()
            }
            expect(alerts.shown, entry.id).toEqual([])
            // A failed request preview returns false and keeps the previous body.
            expect(returned, entry.id).toEqual({ prompt: true, body: true })
            const changed = changedFields(database, await storedRecords())
            const stored = { unchanged: changed.length === 0 && (await store.readRoot()).revision === revision, changed }
            // Only a stock Gemini model under googleClaudeTokenizing asks the count API.
            expect(counts.length > 0, entry.id).toBe(entry.root?.googleClaudeTokenizing === true)
            results.push({ database, prompt, body, stored, ...(counts.length > 0 ? { counts } : {}) })
        }
    } finally {
        globalThis.fetch = forward
    }
    expect(unexpected).toEqual([])
    const compact = compactRoots(results)
    expect(settleOracle(set, compact, {
        generator: import.meta.url,
        tsSources: [...tsSources, 'src/ts/process/request/openAI/responses.ts', 'src/ts/process/request/anthropic.ts',
            'src/ts/process/request/google.ts', 'src/ts/process/templates/chatTemplate.ts', 'src/ts/process/models/nai.ts'],
    })).toMatch(/written|matched/)
}, 240000)
