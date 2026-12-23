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
import { precomputedResponseVariants, recoverRerollMessages, type RerollRecovery } from '../../src/ts/responseVariants'
import { generationCancellation, reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { getDatabase, type Chat, type Message } from '../../src/ts/storage/database.svelte'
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
const partial = 'Synthetic streamed partial.'
const tail = ' Synthetic streamed tail.'
const gemmaPath = '/token/gemma/gemma4.json'
const chatUrl = 'https://api.openai.com/v1/chat/completions'
const geminiModel = 'https://generativelanguage.googleapis.com/v1beta/models/gemini-flash-lite-latest'

type Family = 'chat' | 'responses' | 'gemini' | 'anthropic' | 'ollama' | 'ollama-cloud'
// replace: the wrapper completes a candidate. stop: Stop during the reply. kill: the process dies during the
// streamed reply. prepared: an ordinary Send while the conversation holds a prepared reroll record.
type Mode = 'replace' | 'stop' | 'kill' | 'prepared'
type Profile = { id: string; family: Family; model: string; url: string; mode: Mode; streaming?: boolean; bound?: boolean }

const profiles: Profile[] = [
    { id: 'chat-completions-replace', family: 'chat', model: 'gpt41-mini', url: chatUrl, mode: 'replace' },
    { id: 'chat-completions-stop', family: 'chat', model: 'gpt41-mini', url: chatUrl, mode: 'stop' },
    { id: 'responses-replace', family: 'responses', model: 'gpt41-mini-response-api', url: 'https://api.openai.com/v1/responses', mode: 'replace' },
    { id: 'gemini-bound-replace', family: 'gemini', model: 'gemini-flash-lite-latest', url: geminiModel + ':generateContent?key=' + key,
        mode: 'replace', bound: true },
    { id: 'prepared-ordinary', family: 'chat', model: 'gpt41-mini', url: chatUrl, mode: 'prepared' },
    { id: 'chat-completions-stream-replace', family: 'chat', model: 'gpt41-mini', url: chatUrl, mode: 'replace', streaming: true },
    { id: 'chat-completions-stream-stop', family: 'chat', model: 'gpt41-mini', url: chatUrl, mode: 'stop', streaming: true },
    { id: 'chat-completions-stream-kill', family: 'chat', model: 'gpt41-mini', url: chatUrl, mode: 'kill', streaming: true },
    { id: 'gemini-stream-replace', family: 'gemini', model: 'gemini-flash-lite-latest',
        url: geminiModel + ':streamGenerateContent?key=' + key + '&alt=sse', mode: 'replace', streaming: true },
    { id: 'anthropic-stream-replace', family: 'anthropic', model: 'claude-sonnet-4-6', url: 'https://api.anthropic.com/v1/messages',
        mode: 'replace', streaming: true },
    { id: 'ollama-stream-replace', family: 'ollama', model: 'ollama-hosted', url: 'http://synthetic-ollama.invalid:80/api/chat',
        mode: 'replace', streaming: true },
    { id: 'ollama-cloud-stream-replace', family: 'ollama-cloud', model: 'ollama-cloud', url: 'https://ollama.com:443/api/chat',
        mode: 'replace', streaming: true },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

type Reply = { contentType: string; body: string; held?: boolean }

function bufferedReply(family: Family) {
    switch (family) {
        case 'chat': return { choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', content: replacement } }] }
        case 'responses': return { id: 'resp_synthetic', status: 'completed', output: [
            { type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text: replacement, annotations: [] }] },
        ] }
        case 'gemini': return { candidates: [{ finishReason: 'STOP', content: { role: 'model', parts: [{ text: replacement }] } }] }
        default: throw new Error('No buffered fixture for ' + family)
    }
}

const event = (value: unknown, end = '\r\n\r\n') => 'data: ' + JSON.stringify(value) + end
const ollamaLine = (content: string, done: boolean) => JSON.stringify({
    model: 'synthetic-model', created_at: '2026-12-07T00:00:00Z', message: { role: 'assistant', content }, done,
}) + '\n'

// A held reply sends its first part and then waits until the transport is aborted.
function replyFor(profile: Profile): Reply {
    if (!profile.streaming) return { contentType: 'application/json', body: JSON.stringify(bufferedReply(profile.family)) }
    const held = profile.mode === 'stop' || profile.mode === 'kill'
    const parts = (first: string, rest: string) => first + (held ? '' : rest)
    switch (profile.family) {
        case 'chat': return { contentType: 'text/event-stream', held, body: parts(
            event({ choices: [{ index: 0, delta: { content: partial }, finish_reason: null }] }),
            event({ choices: [{ index: 0, delta: { content: tail }, finish_reason: 'stop' }] }) + 'data: [DONE]\r\n\r\n') }
        case 'gemini': return { contentType: 'text/event-stream', held, body: parts(
            event({ candidates: [{ content: { role: 'model', parts: [{ text: partial }] } }] }),
            event({ candidates: [{ content: { role: 'model', parts: [{ text: tail }] }, finishReason: 'STOP' }] })) }
        case 'anthropic': return { contentType: 'text/event-stream', held, body: parts(
            event({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: partial } }, '\n\n'),
            event({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: tail } }, '\n\n')
                + event({ type: 'message_stop' }, '\n\n')) }
        case 'ollama':
        case 'ollama-cloud': return { contentType: 'application/x-ndjson', held, body: parts(ollamaLine(partial, false), ollamaLine(tail, true)) }
        default: throw new Error('No streamed fixture for ' + profile.family)
    }
}

function fixtureResponse(reply: Reply, signal?: AbortSignal | null) {
    const headers = { 'content-type': reply.contentType }
    if (!reply.held) return new Response(reply.body, { headers })
    return new Response(new ReadableStream<Uint8Array>({
        start(stream) {
            stream.enqueue(new TextEncoder().encode(reply.body))
            signal?.addEventListener('abort', () => stream.error(signal.reason), { once: true })
        },
    }), { headers })
}

function familyRoot(family: Family) {
    switch (family) {
        case 'anthropic': return { claudeAPIKey: key }
        case 'ollama': return { ollamaURL: 'http://synthetic-ollama.invalid', ollamaModel: 'synthetic-model' }
        case 'ollama-cloud': return { ollamaApiKey: key, ollamaCloudModel: 'synthetic-cloud:latest' }
        default: return {}
    }
}

// The Anthropic Send oracle's preset values, which its native profile admits.
const anthropicPreset = { temperature: 100, top_p: 1, top_k: 0, thinkingTokens: null, thinkingType: 'budget', adaptiveThinkingEffort: 'high' }

function trackedShape(conversation: Chat, row: Message) {
    const recovery = conversation.rerollRecovery!
    expect(recovery.phase).toBe('generating')
    expect(recovery.firstOutput).toEqual({ id: row.chatId, offset: 0 })
    expect(Object.keys(recovery.outputs)).toEqual([row.chatId])
    // Recovery drops an output row only when it serializes exactly as its saved copy.
    expect(JSON.stringify(recovery.outputs[row.chatId!])).toBe(JSON.stringify(row))
    return { startIndex: recovery.startIndex, firstOutputOffset: recovery.firstOutput!.offset, outputCount: 1 }
}

it('records real Reroll dispatch, recovery, acceptance, Stop and kill for buffered and streamed providers', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Under Happy DOM the WASM loader needs the WebView branch.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(readFileSync('public' + gemmaPath)).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
    const cases = []
    for (const profile of profiles) {
        const { id, family, model, mode } = profile
        const streaming = profile.streaming === true
        const bound = profile.bound === true
        const effectivePresetId = bound ? boundPreset : 'preset-a'
        const prepared: RerollRecovery | undefined = mode === 'prepared' ? {
            attemptId: 'synthetic-prepared-attempt', phase: 'prepared', startIndex: base.messages.length,
            anchorId: (base.messages.at(-1) as Message).chatId, original: [original], responseCount: 1, outputs: {},
        } : undefined
        const input = databaseFor(base, {
            root: {
                openAIKey: key, google: { accessToken: key, projectId: '' }, googleClaudeTokenizing: false,
                usePlainFetch: true, useStreaming: streaming, requestRetrys: 0, removeIncompleteResponse: false,
                ...(streaming ? { streamingDisplayOptimizationMode: 'off' } : {}), ...familyRoot(family),
            },
            preset: {
                aiModel: model, forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions',
                mainPrompt: bound ? 'Synthetic bound Gemini prompt.' : 'Synthetic direct Reroll prompt.',
                ...(family === 'anthropic' ? anthropicPreset : {}),
            },
            conversation: { ...(bound ? { promptPresetId: boundPreset } : {}), ...(prepared ? { rerollRecovery: prepared } : {}) },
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
        const history = prepared ? before.message : before.message.slice(0, -1)
        const lease = await runtime.acquireCompleteConversation(id)
        const current = () => getDatabase().characters[0].chats[0]
        const flush = () => runtime.flushPendingDataLocally(id)
        const abort = new AbortController()
        const reservation = reserveGeneration(() => abort.abort())
        if (!reservation) throw new Error('Could not reserve the Reroll test')
        const response = replyFor(profile)
        let release: () => void
        const gate = new Promise<void>(resolve => { release = resolve })
        const requests: { url: string; path: string; method: string; headers: Record<string, string>; body: string; reply: Reply }[] = []
        const unexpected: string[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            if (url.startsWith('/token/')) return new Response(new Uint8Array(readFileSync('public' + url)))
            if (url !== profile.url || !init) {
                unexpected.push(url)
                throw new Error('Unexpected Reroll fixture request')
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized Reroll request')
            const headers = Object.fromEntries([...new Headers(init.headers)].map(([name, value]) => [name.toLowerCase(), value]))
            const parsed = new URL(url)
            requests.push({ url, path: parsed.pathname + parsed.search, method: init.method ?? '', headers, body, reply: response })
            await gate
            return fixtureResponse(response, init.signal)
        })
        const latest = () => runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data

        resetScriptCache()
        const alerts = observeAlerts()
        const started = Date.now()
        let owner: { output: ReturnType<typeof outputObservation> | null; conversation: Chat } | undefined
        const generate = async () => {
            const completed = await sendChat({ historyLimit: false, signal: abort.signal }, reservation)
            await flush()
            const conversation = await storedConversation()
            const row = conversation.message.length > history.length ? conversation.message.at(-1) : undefined
            owner = { conversation, output: row ? outputObservation(row, started, Date.now()) : null }
            return completed
        }
        const pending = mode === 'prepared' ? generate() : generateResponseCandidate({
            chat: current(), currentChat: current, session: () => runtime.getActiveConversationSession(),
            isCurrent: () => current().id === 'conversation', createId: () => crypto.randomUUID(),
            flush, aborted: () => abort.signal.aborted, generate,
        })
        const stop = () => {
            const cancel = get(generationCancellation)
            if (!cancel) throw new Error('Stop was unavailable in the Reroll harness')
            cancel()
        }
        let killed: Chat | null = null
        let tracked: ReturnType<typeof trackedShape> | null = null
        try {
            await vi.waitFor(() => expect(requests, `${id} ${unexpected.join(' ')}`).toHaveLength(1), { timeout: 10_000 })
            await flush()
            const active = await storedConversation()
            expect(active.message, id).toEqual(history)
            if (prepared) {
                // No reroll runs, so the send ends the leftover record before its request.
                expect(before.rerollRecovery, id).toEqual(prepared)
                expect(active.rerollRecovery, id).toBeUndefined()
            } else {
                expect(active.rerollRecovery, id).toMatchObject({
                    phase: 'generating', startIndex: history.length, anchorId: history.at(-1)?.chatId,
                    original: [expect.objectContaining({ chatId: original.chatId, data: original.data })], responseCount: 1, outputs: {},
                })
                expect(recoverRerollMessages(active), id).toEqual(before.message)
            }
            if (mode === 'stop' && !streaming) stop()
            release!()
            if (response.held) {
                await vi.waitFor(() => expect(latest(), id).toBe(partial), { timeout: 10_000 })
                if (mode === 'kill') {
                    // The durable state a process kill leaves, and what recovery on the next open restores.
                    await flush()
                    killed = await storedConversation()
                    expect(killed.message.slice(0, history.length), id).toEqual(history)
                    expect(killed.message, id).toHaveLength(history.length + 1)
                    const row = killed.message.at(-1)!
                    expect(row.data, id).toBe(partial)
                    tracked = trackedShape(killed, row)
                    expect(recoverRerollMessages(killed), id).toEqual(before.message)
                }
                stop()
            }
            const completed = mode === 'replace' || mode === 'prepared'
            expect(await pending, id).toBe(completed)
            await alerts.drain()
            expect(alerts.shown, id).toEqual([])
            expect(unexpected, id).toEqual([])
            expect(requests, id).toHaveLength(1)
            const request = requests[0]
            expect(request.method, id).toBe('POST')
            if (family === 'chat' || family === 'responses') expect(request.headers.authorization, id).toBe('Bearer ' + key)
            if (bound) {
                expect(request.body, id).toContain('Synthetic bound Gemini prompt.')
                expect(request.body, id).not.toContain('Inactive preset prompt.')
            }
            if (prepared) expect(request.body, id).toContain(original.data)
            else expect(request.body, id).not.toContain(original.data)
            if (family === 'chat' || family === 'ollama' || family === 'ollama-cloud') expect(JSON.parse(request.body).stream, id).toBe(streaming)

            const reopened = createPersistentDataStore()
            await reopened.open()
            const final = (await reopened.readConversation('character', 'conversation'))!.value
            expect(final.message.slice(0, history.length), id).toEqual(history)
            const text = streaming ? (completed ? partial + tail : partial) : replacement
            if (prepared) {
                expect(final.rerollRecovery, id).toBeUndefined()
                expect(final.message, id).toHaveLength(history.length + 1)
                expect(owner!.output, id).toMatchObject({ text })
                expect(final.message.at(-1), id).toEqual(owner!.conversation.message.at(-1))
            } else if (!completed) {
                expect(final.rerollRecovery, id).toBeUndefined()
                expect(final.message, id).toEqual(before.message)
                if (streaming) {
                    // The stopped reply keeps its partial row until the wrapper restores the original.
                    const conversation = owner!.conversation
                    expect(conversation.message, id).toHaveLength(history.length + 1)
                    const row = conversation.message.at(-1)!
                    expect(row.data, id).toBe(partial)
                    if (mode === 'stop') tracked = trackedShape(conversation, row)
                } else {
                    expect(owner?.conversation.message, id).toEqual(history)
                }
            } else {
                expect(final.rerollRecovery, id).toBeUndefined()
                const row = owner!.conversation.message.at(-1)!
                expect(owner!.output, id).toMatchObject({ text })
                tracked = trackedShape(owner!.conversation, row)
                const visible = final.message.at(-1)!
                expect(visible.data, id).toBe(text)
                const variants = visible.responseVariants!
                const previous = before.message.at(-1)!.responseVariants!
                expect(final.message, id).toHaveLength(history.length + 1)
                expect(variants.groupId, id).toBe(previous.groupId)
                expect(variants.candidates.slice(0, -1), id).toEqual(previous.candidates)
                expect(variants.selectedId, id).toBeTruthy()
                expect(previous.candidates.map(candidate => candidate.id), id).not.toContain(variants.selectedId)
                // The visible reply keeps the group ID, while its snapshot keeps the generated ID.
                expect(row.chatId, id).not.toBe(previous.groupId)
                expect(variants.candidates.at(-1), id).toEqual({ id: variants.selectedId, messages: [row] })
                expect(visible, id).toEqual({ ...row, chatId: previous.groupId, responseVariants: variants })
                expect(variants.candidates.map(candidate => candidate.messages.map(row => row.data)), id)
                    .toEqual([[original.data], ['Earlier alternative.'], [text]])
                expect(variants.candidates.find(candidate => candidate.id === variants.selectedId)?.messages[0].data, id).toBe(text)
            }

            const stoppedOutput = !completed && owner?.output ? owner.output : null
            cases.push({ id, family, mode, streaming, stopped: mode === 'stop', effectivePresetId, requests,
                database: { root: records.root, presets, character: records.character },
                active, output: completed ? owner!.output : mode === 'kill' ? outputObservation(killed!.message.at(-1), started, Date.now()) : stoppedOutput,
                tracked, killed, candidate: mode === 'replace' ? final.message.at(-1)! : null })
        } finally {
            abort.abort()
            release!()
            await pending.catch(() => {})
            alerts.unsubscribe()
            fetch.mockRestore()
            reservation.release()
            lease.release()
        }
    }
    writeFreshCapture('RISUNEST_DIRECT_REROLL_ORACLE', { schema: 1, cases })
}, 240_000)
