import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { get } from 'svelte/store'
import { readFileSync } from 'node:fs'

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

import { generateResponseCandidate } from '../../src/ts/durableReroll'
import { precomputedResponseVariants, recoverRerollMessages } from '../../src/ts/responseVariants'
import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { getDatabase, type Chat } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore, getPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords,
    writeFreshCapture,
} from './openaiOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const key = 'synthetic-direct-reroll-key'
const boundPreset = 'preset-reroll-gemini'
const original = precomputedResponseVariants(
    { role: 'char', chatId: 'original-reply', data: 'Original reply.', saying: 'character' },
    ['Original reply.', 'Earlier alternative.'],
)
const replacement = 'Synthetic replacement reply.'
const gemmaPath = '/token/gemma/gemma4.json'
const openAi = 'https://api.openai.com'
const gemini = 'https://generativelanguage.googleapis.com'
const profiles = [
    { id: 'chat-completions-replace', family: 'chat', model: 'gpt41-mini', origin: openAi, path: '/v1/chat/completions', stopped: false },
    { id: 'chat-completions-stop', family: 'chat', model: 'gpt41-mini', origin: openAi, path: '/v1/chat/completions', stopped: true },
    { id: 'responses-replace', family: 'responses', model: 'gpt41-mini-response-api', origin: openAi, path: '/v1/responses', stopped: false },
    { id: 'gemini-bound-replace', family: 'gemini', model: 'gemini-flash-lite-latest', origin: gemini,
        path: '/v1beta/models/gemini-flash-lite-latest:generateContent?key=' + key, stopped: false },
] as const

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

function replyFor(family: typeof profiles[number]['family']) {
    switch (family) {
        case 'chat': return { choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', content: replacement } }] }
        case 'responses': return { id: 'resp_synthetic', status: 'completed', output: [
            { type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text: replacement, annotations: [] }] },
        ] }
        case 'gemini': return { candidates: [{ finishReason: 'STOP', content: { role: 'model', parts: [{ text: replacement }] } }] }
    }
}

it('records real buffered Reroll dispatch, recovery, acceptance and Stop for direct providers', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const asset = new Uint8Array(readFileSync('public' + gemmaPath))
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Under Happy DOM the WASM loader needs the WebView branch.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(asset.buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const cases = []
    for (const profile of profiles) {
        const { id, family, model, stopped } = profile
        const bound = family === 'gemini'
        const effectivePresetId = bound ? boundPreset : 'preset-a'
        const input = databaseFor(base, {
            root: {
                openAIKey: key, google: { accessToken: key, projectId: '' }, googleClaudeTokenizing: false,
                usePlainFetch: true, useStreaming: false, requestRetrys: 0, removeIncompleteResponse: false,
            },
            preset: {
                aiModel: model, forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions',
                mainPrompt: bound ? 'Synthetic bound Gemini prompt.' : 'Synthetic direct Reroll prompt.',
            },
            conversation: bound ? { promptPresetId: boundPreset } : {},
            messages: [...base.messages, original],
        })
        if (bound) {
            const selected = input.botPresets[0]
            input.botPresets = [
                { ...selected, aiModel: 'gpt41-mini', mainPrompt: 'Inactive preset prompt.' },
                { ...selected, id: boundPreset },
            ]
        }
        const runtime = await installCase(input, id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const records = await storedRecords()
        const presets = [records.preset]
        if (bound) presets.push(JSON.parse(JSON.stringify((await getPersistentDataStore().readPreset(boundPreset))!.value)))
        const before = await storedConversation()
        const history = before.message.slice(0, -1)
        const lease = await runtime.acquireCompleteConversation(id)
        const current = () => getDatabase().characters[0].chats[0]
        const flush = () => runtime.flushPendingDataLocally(id)
        const abort = new AbortController()
        const reservation = reserveGeneration(() => abort.abort())
        if (!reservation) throw new Error('Could not reserve the buffered Reroll test')
        const response = { contentType: 'application/json', body: JSON.stringify(replyFor(family)) }
        let release: () => void
        const gate = new Promise<void>(resolve => { release = resolve })
        const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: typeof response }[] = []
        const unexpected: string[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (bound && url === gemmaPath) return new Response(asset)
            if (url !== profile.origin + profile.path || !init) {
                unexpected.push(url)
                throw new Error('Unexpected buffered Reroll fixture request')
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized Reroll request')
            const headers = Object.fromEntries([...new Headers(init.headers)].map(([name, value]) => [name.toLowerCase(), value]))
            requests.push({ url, method: init.method ?? '', headers, body, reply: response })
            await gate
            return new Response(response.body, { headers: { 'content-type': response.contentType } })
        })

        resetScriptCache()
        const alerts = observeAlerts()
        const started = Date.now()
        let owner: { output: ReturnType<typeof outputObservation>; conversation: Chat } | undefined
        const pending = generateResponseCandidate({
            chat: current(), currentChat: current, session: () => runtime.getActiveConversationSession(),
            isCurrent: () => current().id === 'conversation', createId: () => crypto.randomUUID(),
            flush, aborted: () => abort.signal.aborted,
            generate: async () => {
                const completed = await sendChat({ historyLimit: false, signal: abort.signal }, reservation)
                await flush()
                const conversation = await storedConversation()
                owner = { conversation, output: outputObservation(conversation.message.at(-1), started, Date.now()) }
                return completed
            },
        })
        try {
            await vi.waitFor(() => expect(requests, id).toHaveLength(1), { timeout: 10_000 })
            await flush()
            const active = await storedConversation()
            expect(active.message, id).toEqual(history)
            expect(active.rerollRecovery, id).toMatchObject({
                phase: 'generating', startIndex: history.length, anchorId: history.at(-1)?.chatId,
                original: [expect.objectContaining({ chatId: original.chatId, data: original.data })], responseCount: 1, outputs: {},
            })
            expect(recoverRerollMessages(active), id).toEqual(before.message)
            if (stopped) {
                const stop = get(generationCancellation)
                if (!stop) throw new Error('Stop was unavailable in the Reroll harness')
                stop()
            }
            release()
            expect(await pending, id).toBe(!stopped)
            await alerts.drain()
            expect(alerts.shown, id).toEqual([])
            expect(unexpected, id).toEqual([])
            expect(requests, id).toHaveLength(1)
            const request = requests[0]
            expect(request.method, id).toBe('POST')
            expect(request.headers.authorization, id).toBe(bound ? undefined : 'Bearer ' + key)
            expect(request.body, id).not.toContain(original.data)
            if (bound) {
                expect(request.body, id).toContain('Synthetic bound Gemini prompt.')
                expect(request.body, id).not.toContain('Inactive preset prompt.')
            } else {
                expect(JSON.parse(request.body).stream, id).toBe(false)
            }

            const reopened = createPersistentDataStore()
            await reopened.open()
            const final = (await reopened.readConversation('character', 'conversation'))!.value
            expect(final.rerollRecovery, id).toBeUndefined()
            expect(final.message.slice(0, history.length), id).toEqual(history)
            if (stopped) {
                expect(owner?.conversation.message, id).toEqual(history)
                expect(final.message, id).toEqual(before.message)
            } else {
                const row = owner!.conversation.message.at(-1)!
                expect(owner!.output, id).toMatchObject({ text: replacement, generationInfo: { model } })
                expect(owner!.conversation.rerollRecovery, id).toMatchObject({
                    firstOutput: { id: row.chatId, offset: 0 }, outputs: { [row.chatId]: row },
                })
                const visible = final.message.at(-1)!
                expect(visible.data, id).toBe(replacement)
                const variants = visible.responseVariants!
                expect(variants.candidates.map(candidate => candidate.messages.map(row => row.data)), id)
                    .toEqual([[original.data], ['Earlier alternative.'], [replacement]])
                expect(variants.candidates.find(candidate => candidate.id === variants.selectedId)?.messages[0].data, id).toBe(replacement)
            }

            cases.push({ id, family, stopped, effectivePresetId, requests,
                database: { root: records.root, presets, character: records.character },
                active, output: stopped ? null : owner!.output })
        } finally {
            abort.abort()
            release()
            await pending.catch(() => {})
            alerts.unsubscribe()
            fetch.mockRestore()
            reservation.release()
            lease.release()
        }
    }
    writeFreshCapture('RISUNEST_DIRECT_REROLL_ORACLE', { schema: 1, cases })
}, 120_000)
