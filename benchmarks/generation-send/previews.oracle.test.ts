import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { createRequire } from 'node:module'
import { isDeepStrictEqual } from 'node:util'

vi.mock('../../src/ts/appVersion', () => ({ appVer: '2026.1.7', appSubVer: '' }))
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

import { luaAssetResponse } from './happyDomLuaRuntime'
import * as send from '../../src/ts/process/index.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { captureNativeHost } from '../../src/ts/process/nativeHostCapture'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import { pinDefaultLocale } from '../rust-core-oracles/pinnedLocale'
import { compactRoots, databaseFor, installCase, observeAlerts, readBase, storedRecords, tsSources, type Overrides } from './openaiOracleSupport'

type Case = Overrides & { id: string; family: string; image?: boolean; requestHooks?: boolean }
const set = readOracleCases<Case>('native-generation/previews', 'preview')
const base = readBase(set)

const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.unstubAllGlobals()
    vi.unstubAllEnvs()
    vi.restoreAllMocks()
})

// Lua iterates table keys in an unspecified order. Keep the prompt fields in their
// canonical order, including in Chat Completions, which forwards the message objects.
function orderLuaFields(_key: string, value: unknown) {
    if (value && typeof value === 'object' && 'role' in value && 'content' in value) {
        const { role, content, name, memo, attr, multimodals, thoughts, removable, cachePoint, ...other } = value as Fields
        return { role, content, name, memo, attr, multimodals, thoughts, removable, cachePoint, ...other }
    }
    if (value && typeof value === 'object' && 'type' in value && 'base64' in value) {
        const { type, base64, ...other } = value
        return { type, base64, ...other }
    }
    return value
}

type Records = Awaited<ReturnType<typeof storedRecords>>
type Fields = Record<string, unknown>

function captureRequestHooks() {
    const tape: { input?: send.OpenAIChat[]; replacement?: send.OpenAIChat[]; provider?: string } = {}
    const before = (messages: send.OpenAIChat[], mode: string) => {
        expect(mode).toBe('model')
        expect(tape.input).toBeUndefined()
        expect(messages.some(row => row.content === 'Second question with {escaped} braces.')).toBe(true)
        tape.input = structuredClone(messages)
        const replacement: send.OpenAIChat[] = [{ role: 'user', content: 'Plugin edit.',
            multimodals: [{ type: 'image', base64: 'data:image/png;base64,AAAA', width: 1, height: 1 }] }, ...messages.slice(1)]
        tape.replacement = structuredClone(replacement)
        return replacement
    }
    const after = (text: string, mode: string) => {
        expect(mode).toBe('model')
        expect(tape.provider).toBeUndefined()
        tape.provider = text
        return JSON.stringify({ ...JSON.parse(text), edited: true })
    }
    pluginV2.replacerbeforeRequest.add(before)
    pluginV2.replacerafterRequest.add(after)
    return { tape, dispose() {
        pluginV2.replacerbeforeRequest.delete(before)
        pluginV2.replacerafterRequest.delete(after)
    } }
}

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
    const luaWasm = createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm')
    const forward = globalThis.fetch
    const unexpected: string[] = []
    let counts: { url: string; method: string; body: string; totalTokens: number }[] = []
    // Tokenizer models are served from the repository, and the Google count API answers each text with a total derived
    // from its length; a preview sends nothing else.
    globalThis.fetch = async (input, init) => {
        const luaAsset = luaAssetResponse(input)
        if (luaAsset) return luaAsset
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (url === luaWasm) return new Response(new Uint8Array(readFileSync(luaWasm)), { headers: { 'Content-Type': 'application/wasm' } })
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
    vi.stubGlobal('innerWidth', 390)
    vi.stubGlobal('innerHeight', 844)
    pinDefaultLocale()
    vi.stubEnv('TZ', 'UTC')
    const results = []
    try {
        for (const entry of set.cases) {
            const input = databaseFor(base, entry)
            if (entry.image) {
                input.characters[0].triggerscript = [{
                    comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code: `listenEdit("editRequest", function(id, messages)
  for i = #messages, 1, -1 do
    if messages[i].role == "user" then
      messages[i].multimodals = { { type = "image", base64 = "data:image/png;base64,AAAA" } }
      break
    end
  end
  return messages
end)` }],
                }]
            }
            const runtime = await installCase(input, `preview-${entry.id}`, activateRoots)
            const database = await storedRecords()
            const host = entry.id === 'ollama-cbs-host' ? captureNativeHost(1767312245678) : undefined
            const revision = (await store.readRoot()).revision
            const alerts = observeAlerts()
            counts = []
            let returned: { prompt: boolean; body: boolean }
            let prompt: unknown
            let body: unknown
            const hooks = entry.requestHooks ? captureRequestHooks() : undefined
            try {
                resetScriptCache()
                const promptReturned = await send.sendChat({ preview: true, historyLimit: false })
                prompt = JSON.parse(JSON.stringify(send.previewFormated, entry.image ? orderLuaFields : undefined))
                if (hooks) expect(hooks.tape).toEqual({})
                if (entry.image) {
                    expect(send.previewFormated.some(message => message.role === 'user'
                        && message.multimodals?.some(media => media.base64 === 'data:image/png;base64,AAAA')), entry.id).toBe(true)
                }
                resetScriptCache()
                const bodyReturned = await send.sendChat({ previewPrompt: true, historyLimit: false })
                // A character that escapes its output shows the escaped body, which is no longer JSON.
                body = entry.character?.escapeOutput ? send.previewBody : JSON.parse(send.previewBody)
                if (entry.image && entry.family === 'openai-compatible') body = JSON.parse(JSON.stringify(body, orderLuaFields))
                returned = { prompt: promptReturned, body: bodyReturned }
                await runtime.flushPendingDataLocally(`preview-${entry.id}-result`)
                await alerts.drain()
            } finally {
                hooks?.dispose()
                alerts.unsubscribe()
            }
            expect(alerts.shown, entry.id).toEqual([])
            // A failed request preview returns false and keeps the previous body.
            expect(returned, entry.id).toEqual({ prompt: true, body: true })
            const changed = changedFields(database, await storedRecords())
            const stored = { unchanged: changed.length === 0 && (await store.readRoot()).revision === revision, changed }
            // Only a stock Gemini model under googleClaudeTokenizing asks the count API.
            expect(counts.length > 0, entry.id).toBe(entry.root?.googleClaudeTokenizing === true)
            if (entry.id === 'ollama-request-module') {
                expect(JSON.stringify(prompt)).not.toContain('Request only.')
                expect(body).toMatchObject({ body: { messages: expect.arrayContaining([expect.objectContaining({ content: 'Request only.' })]) } })
            }
            if (hooks) {
                expect(body).toMatchObject({ edited: true })
                expect(hooks.tape.provider).toContain('Request by user')
                expect(hooks.tape.provider).toContain('data:image/png;base64,AAAA')
            }
            results.push({ database, prompt, body, stored, ...(hooks ? { hooks: hooks.tape } : {}),
                ...(host ? { host } : {}), ...(counts.length > 0 ? { counts } : {}) })
        }
    } finally {
        globalThis.fetch = forward
    }
    expect(unexpected).toEqual([])
    const compact = compactRoots(results)
    expect(settleOracle(set, compact, {
        generator: import.meta.url,
        tsSources: [...tsSources, 'src/ts/process/nativeHostCapture.ts', 'src/ts/process/request/openAI/responses.ts', 'src/ts/process/request/anthropic.ts',
            'src/ts/tokenizer.ts', 'src/ts/model/providers/openai.ts', 'src/ts/process/files/inlays.ts',
            'src/ts/process/request/google.ts', 'src/ts/process/templates/jsonSchema.ts', 'src/ts/parser/parser.svelte.ts',
            'src/ts/process/templates/chatTemplate.ts', 'src/ts/process/models/nai.ts', 'src/ts/process/triggers.ts',
            'src/ts/process/modules.ts', 'src/ts/plugins/plugins.svelte.ts'],
    })).toMatch(/written|matched/)
}, 240000)
