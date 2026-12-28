import { afterAll, beforeAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'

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
import { sendChat } from '../../src/ts/process/index.svelte'
import { LLMFlags, LLMFormat, LLMProvider, LLMTokenizer } from '../../src/ts/model/types'
import { customV3ProviderMetaStore } from '../../src/ts/plugins/apiV3/v3.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { precomputedResponseVariants, projectResponseVariant } from '../../src/ts/responseVariants'
import type { Message } from '../../src/ts/storage/database.svelte'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { encodeWithTokenizer, tokenize } from '../../src/ts/tokenizer'
import { isLastCharPunctuation } from '../../src/ts/util'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, readBase, storedConversation, storedRecords,
    writeFreshCapture, type Overrides, type RecordValue,
} from './openaiOracleSupport'

const previews = readOracleCases<Overrides & { id: string }>('native-generation/previews', 'preview')
const base = readBase(previews)
const expected = 'tests/fixtures/native-generation/buffered-continue.json'
const suffix = '   across the river 한강.  '
const chat = { choices: [{ index: 0, finish_reason: 'stop', message: { role: 'assistant', content: suffix } }] }
const responses = { id: 'resp_synthetic', status: 'completed', output: [
    { type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text: suffix, annotations: [] }] },
] }
const claude = { content: [{ type: 'text', text: suffix }], stop_reason: 'end_turn' }
const gemini = { candidates: [{ finishReason: 'STOP', content: { role: 'model', parts: [{ text: suffix }] } }] }
const completion = { choices: [{ text: suffix }] }
const generated = { results: [{ text: suffix }] }
const vertexKey = JSON.parse(readFileSync('tests/fixtures/rust-core/providers/google/requests.cases.json', 'utf8')).baseDb.vertexPrivateKey
const gpt = { aiModel: 'gpt4o' }
const proxy = 'synthetic-preview.invalid'
const openai = 'api.openai.com'
const google = 'generativelanguage.googleapis.com'
const cloud = 'ollama.com'
type Profile = {
    id: string; preview?: string; host: string; reply: object | null; root?: RecordValue; preset?: RecordValue
    tail?: 'user' | 'blank' | 'empty' | 'default' | 'cbs'
    output?: boolean
}

function requestModule(id: string) {
    return { id, name: id, description: '', lorebook: [], trigger: [
        { type: 'request', comment: '', conditions: [], effect: [
            { type: 'v2SetRequestState', index: '0', indexType: 'value', value: id, valueType: 'value', indent: 0 },
        ] },
        { type: 'start', comment: '', conditions: [], effect: [
            { type: 'v2SystemPrompt', location: 'promptend', value: 'Start of ' + id, valueType: 'value', indent: 0 },
        ] },
    ] }
}

const profiles: Profile[] = [
    { id: 'gpt4o', preview: 'openai-direct-multigen', preset: gpt, host: openai, reply: chat },
    { id: 'reverse-user', tail: 'user', host: proxy, reply: chat },
    { id: 'reverse-blank', tail: 'blank', host: proxy, reply: chat },
    { id: 'reverse-empty', tail: 'empty', host: proxy, reply: chat },
    { id: 'reverse-cbs', tail: 'cbs', host: proxy, reply: chat },
    { id: 'default', tail: 'default', preview: 'openai-direct-stream', preset: gpt, host: openai, reply: chat },
    { id: 'responses', preview: 'openai-responses', host: openai, reply: responses },
    { id: 'openrouter', preview: 'openrouter', host: 'openrouter.ai', reply: chat },
    { id: 'nanogpt', preview: 'nanogpt', host: 'nano-gpt.com', reply: chat },
    { id: 'deepseek', preview: 'deepseek', host: 'api.deepseek.com', reply: chat },
    { id: 'deepinfra', preset: { aiModel: 'deepinfra_deepseek-ai/DeepSeek-V3' }, host: 'api.deepinfra.com',
        root: { OaiCompAPIKeys: { deepinfra: 'synthetic-deepinfra' } }, reply: chat },
    { id: 'anthropic', preview: 'anthropic-direct', host: 'api.anthropic.com', reply: claude },
    { id: 'reverse-claude', preview: 'anthropic-reverse-proxy', host: proxy, reply: claude },
    { id: 'custom-claude', preview: 'custom-anthropic', host: proxy, reply: claude },
    { id: 'bedrock', preset: { aiModel: 'anthropic.claude-opus-4-1-20250805-v1:0' },
        root: { claudeAPIKey: 'synthetic-id:synthetic-secret:us-east-1' }, host: 'bedrock-runtime.us-east-1.amazonaws.com', reply: claude },
    { id: 'gemini', preview: 'gemini-flash', host: google, reply: gemini },
    { id: 'vertex', preset: { aiModel: 'gemini-2.5-flash-vertex' }, host: 'us-central1-aiplatform.googleapis.com', reply: gemini,
        root: { google: { projectId: 'synthetic-vertex-project', accessToken: '' }, vertexClientEmail: 'synthetic@synthetic-vertex-project.iam.gserviceaccount.com',
            vertexRegion: 'us-central1', vertexPrivateKey: vertexKey } },
    { id: 'detached', preview: 'gemini-flash', host: google, reply: gemini,
        preset: { ...gpt, seperateModelsForAxModels: true, seperateModels: { model: 'gemini-flash-latest', memory: '', emotion: '', translate: '', otherAx: '' } } },
    { id: 'mistral', preview: 'mistral-direct', host: 'api.mistral.ai', reply: chat },
    { id: 'cohere', preview: 'cohere-direct', host: 'api.cohere.com', reply: { text: suffix } },
    { id: 'ollama-cloud', preview: 'ollama-cloud', host: cloud, reply: { message: { role: 'assistant', content: suffix }, done: true } },
    { id: 'ollama-cloud-chat', preview: 'ollama-cloud-chat', host: cloud, reply: chat },
    { id: 'ollama-cloud-responses', preview: 'ollama-cloud-responses', root: { ollamaApiKey: 'synthetic-cloud' }, host: cloud, reply: responses },
    { id: 'ollama-cloud-messages', preview: 'ollama-cloud-messages', host: cloud, reply: claude },
    { id: 'kobold', preview: 'kobold', host: 'synthetic-kobold.invalid', reply: generated },
    { id: 'ooba', preview: 'ooba', host: 'synthetic-ooba.invalid', reply: completion },
    { id: 'mancer', preview: 'mancer', host: 'synthetic-mancer.invalid', reply: generated },
    { id: 'horde', preset: { aiModel: 'horde:::koboldcpp/Synth-7B', instructChatTemplate: 'chatml' },
        host: 'stablehorde.net', reply: { done: true, is_possible: true, generations: [{ text: suffix }] } },
    { id: 'novelai', preview: 'novelai', host: 'text.novelai.net', reply: { output: suffix } },
    { id: 'novellist', preset: { aiModel: 'novellist' }, root: { novellistAPI: 'synthetic-novellist' },
        host: 'api.tringpt.com', reply: { data: ['夜空 🦊」'] } },
    { id: 'instruct', preview: 'openai-legacy-instruct', host: openai, reply: completion },
    { id: 'echo', preview: 'echo', host: '', reply: null },
    { id: 'ollama-hosted', preview: 'ollama-hosted', host: 'synthetic-ollama.invalid',
        root: { enabledModules: ['selected'], modules: [requestModule('selected'), requestModule('inactive')] },
        reply: { message: { role: 'assistant', content: suffix }, done: true } },
]

function baseMessage({ id, tail }: Profile) {
    // The composer has already submitted the default user row by the time sendChat runs.
    const user = tail === 'user' || tail === 'blank' || tail === 'default'
    const data = tail === 'default' ? '*says nothing*' : tail === 'blank' || tail === 'empty' ? ''
        : tail === 'cbs' ? 'The {{lower::BOAT}}{{#if {{equal::a::a}}}} drifted{{/if}} past {{char}}' : '   The boat drifted'
    const row: Message = { role: user ? 'user' : 'char', chatId: 'continue-base', data, ...(!user && { saying: 'character' }) }
    if (id !== 'novellist') return row
    const carrier = precomputedResponseVariants(row, ['Earlier reply.', data]).responseVariants!
    return projectResponseVariant(carrier, carrier.candidates[1].id)[0]
}

const promptFields = ['messages', 'prompt', 'input', 'instructions', 'system', 'contents', 'system_instruction',
    'systemInstruction', 'text', 'message', 'chat_history', 'preamble', 'n']

function automaticPlan({ id, reply }: Profile) {
    const withText = (text: string): object => JSON.parse(JSON.stringify(reply, (_, value) => value === suffix ? text : value))
    // Each smile is one o200k token but two cl100k tokens. The third full row brings the carry to six.
    if (id === 'gpt4o') return { minimum: 6, replies: Array.from({ length: 3 }, () => withText('😊')) }
    if (id === 'echo') return { minimum: 2, replies: [null, null] }
    // NovelList wraps the text in punctuation, so use the minimum to request another turn.
    if (id === 'novellist') return { minimum: 8, replies: [{ data: ['1」'] }, { data: ['夜空に月が輝いていた。 🦊」'] }] }
    return { minimum: 0, replies: [withText('The boat drifted'), reply] }
}

function activateRoots() {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

function streamFrame(id: string, text: string, final?: string) {
    const done = final !== undefined
    const event = (value: object) => 'data: ' + JSON.stringify(value) + '\n\n'
    switch (id) {
        case 'ollama-hosted':
        case 'ollama-cloud':
            return JSON.stringify({ message: { role: 'assistant', content: text }, done }) + '\n'
        case 'anthropic':
            return event({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })
                + (done ? event({ type: 'message_stop' }) : '')
        case 'gemini':
            return event({ candidates: [{ content: { role: 'model', parts: [{ text }] }, ...(done && { finishReason: 'STOP' }) }] })
        case 'responses':
            return event({ type: 'response.output_text.delta', delta: text })
                + (done ? event({ type: 'response.completed', response: { id: responses.id, status: 'completed', output_text: final,
                    output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: final }] }] } }) : '')
        default:
            return event({ choices: [{ index: 0, delta: { content: text }, finish_reason: done ? 'stop' : null }] })
                + (done ? 'data: [DONE]\n\n' : '')
    }
}

const across = '   across.'
const river = ' The river 한강.'
function streamPlan(id: string, automatic: boolean) {
    const partial = streamFrame(id, across)
    // With a stream, each emoji adds one o200k token. Counting the stored row would stop a round early.
    const minimum = automatic && id === 'gpt4o' ? 3 : 0
    const replies = automatic
        ? (minimum ? ['😊', '😊', '😊'] : ['The boat drifted', across + river]).map(text => streamFrame(id, text, text))
        : [partial + streamFrame(id, river + (id === 'gpt4o' ? ' Incomplete' : ''), across + river)]
    return { minimum, replies, partial }
}

function streamResponse(id: string, reply: string, stop: boolean, signal?: AbortSignal | null) {
    const headers = { 'content-type': id.startsWith('ollama-') ? 'application/x-ndjson' : 'text/event-stream' }
    if (!stop) return new Response(reply, { headers })
    return new Response(new ReadableStream<Uint8Array>({
        start(controller) {
            controller.enqueue(new TextEncoder().encode(reply))
            signal?.addEventListener('abort', () => controller.error(signal.reason), { once: true })
        },
    }), { headers })
}

const luaWasm = createRequire(import.meta.url).resolve('wasmoon/dist/glue.wasm')
const listener = (code: string) => ({ type: 'start', comment: '', conditions: [], effect: [{ type: 'triggerlua', code }] })
const mark = (source2: string) => ({ type: 'v2ConcatString', source1: 'order', source1Type: 'var',
    source2, source2Type: 'value', outputVar: 'order', indent: 0 })
const outputTriggers = [
    listener(`listenEdit("editOutput", function(id, value, meta)
    if meta.index ~= getChatLength(id) - 1 then return "Wrong Continue index" end
    if value:find("river", 1, true) then setChatVar(id, "order", getChatVar(id, "order") .. "L") end
    return value .. "[" .. getChatData(id, meta.index) .. "]"
end)`),
    { type: 'output', comment: '', conditions: [], effect: [mark('C')] },
]
const outputModule = {
    id: 'continue-output', name: 'Continue', description: '', lorebook: [], trigger: [
        listener(`listenEdit("editOutput", function(id, value) return value .. " M" end)
listenEdit("editInput", function(id, value) setChatVar(id, "order", "edited input") return value end)
function onInput(id) setChatVar(id, "order", "input") end`),
        { type: 'output', comment: '', conditions: [], effect: [
            mark('M'),
            { type: 'v2GetLastMessage', outputVar: 'shown', indent: 0 },
            { type: 'v2ModifyChat', index: '{{lastmessageid}}', indexType: 'value',
                value: '{{getvar::shown}} {{getvar::order}}', valueType: 'value', indent: 0 },
        ] },
    ],
}

function partialText(profile: Profile) {
    if (profile.id === 'gpt4o') return 'The ship sailed across.'
    return 'The boat drifted' + across + (profile.output ? '[' + baseMessage(profile).data + '] M' : '')
}

async function run(profile: Profile, automatic: boolean, streaming?: 'complete' | 'stop') {
    const { id, host, reply, preview } = profile
    const stream = streaming && streamPlan(id, automatic)
    const stop = streaming === 'stop'
    const scripted = !!stream && !automatic && id === 'gpt4o'
    const { minimum, replies } = stream ?? (automatic ? automaticPlan(profile) : { minimum: 0, replies: [reply] })
    const settings = previews.cases.find(entry => entry.id === preview)
    if (preview && !settings) throw new Error('Missing provider fixture ' + preview)
    const runtime = await installCase(databaseFor(base, {
        root: { ...settings?.root, ...profile.root, googleClaudeTokenizing: false, usePlainFetch: true,
            ...(automatic && { genTime: 1, autoContinueMinTokens: minimum, autoContinueChat: !minimum }),
            ...(automatic && id === 'echo' && { echoMessage: '!' }),
            ...(automatic && id === 'vertex' && { vertexClientEmail: 'auto-continue@synthetic.iam.gserviceaccount.com' }),
            ...(profile.output && { modules: [outputModule], enabledModules: [outputModule.id] }),
            ...(stream && { genTime: 1, streamingDisplayOptimizationMode: 'off', ttsAutoSpeech: true }),
            useStreaming: !!stream, requestRetrys: 0, removeIncompleteResponse: scripted, useSayNothing: id === 'default' },
        preset: { ...settings?.preset, ...profile.preset },
        ...(profile.output && { conversation: { scriptstate: { $order: 'seed' } } }),
        ...(stream && { character: { ttsMode: 'webspeech',
            ...(profile.output && { triggerscript: outputTriggers }),
            customscript: scripted ? [{ type: 'editoutput', in: '^The boat drifted   across', out: 'The ship sailed across' }] : [] } }),
        messages: automatic ? base.messages : [...base.messages, { ...baseMessage(profile), futureMessage: 'keep me' }],
    }), 'continue-' + id, activateRoots)
    const { root, preset, character } = await storedRecords()
    if (id === 'vertex') root.vertexPrivateKey = ''
    const before = (await storedConversation()).message
    const alerts = observeAlerts()
    const unexpected: string[] = []
    const bodies: string[] = []
    const outputs: string[] = []
    const spoken: string[] = []
    let firstId: string | undefined
    if (stream) {
        vi.stubGlobal('SpeechSynthesisUtterance', class { voice: unknown; constructor(readonly text: string) {} })
        vi.stubGlobal('speechSynthesis', { getVoices: () => [], speak: ({ text }: { text: string }) => spoken.push(text) })
    }
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        const lua = luaAssetResponse(input)
        if (lua) return lua
        if (url === luaWasm) return new Response(new Uint8Array(readFileSync(luaWasm)), { headers: { 'Content-Type': 'application/wasm' } })
        if (url.startsWith('/token/')) return new Response(new Uint8Array(readFileSync('public' + url)))
        if (id === 'vertex' && url === 'https://oauth2.googleapis.com/token') {
            return Response.json({ access_token: 'synthetic-token', expires_in: 3600, token_type: 'Bearer' })
        }
        if (id === 'horde' && url === 'https://stablehorde.net/api/v2/generate/text/status/synthetic-job') return Response.json(replies[bodies.length - 1])
        if (new URL(url).hostname !== host || init?.method !== 'POST' || bodies.length >= replies.length) {
            unexpected.push(url)
            throw new Error('Unexpected Continue request for ' + id)
        }
        const body = typeof init.body === 'string' ? init.body : ArrayBuffer.isView(init.body)
            ? new TextDecoder('utf-8', { fatal: true }).decode(init.body) : ''
        if (!body) throw new Error('Missing Continue request body for ' + id)
        if (bodies.length) {
            const row = (await storedConversation()).message.at(-1)!
            firstId ??= row.chatId
            if (stream) expect(row.chatId, id).toBe(firstId)
            outputs.push(row.data)
        }
        bodies.push(body)
        if (stream) return streamResponse(id, stop ? stream.partial : stream.replies[bodies.length - 1], stop, init.signal)
        return id === 'horde' ? Response.json({ id: 'synthetic-job' }, { status: 202 }) : Response.json(replies[bodies.length - 1])
    })
    const abort = new AbortController()
    try {
        resetScriptCache()
        const pending = sendChat({ continue: !automatic, historyLimit: false, ...(stop && { signal: abort.signal }) })
        if (stop) {
            const visible = partialText(profile)
            try {
                await Promise.race([
                    vi.waitFor(() => expect(runtime.getActiveConversationSession()?.readLatest(1).messages[0]?.data, id)
                        .toBe(visible), { timeout: 10_000 }),
                    pending.then(() => { throw new Error('Continue settled before Stop for ' + id) }),
                ])
            } finally {
                abort.abort()
                await pending
            }
        }
        const sent = await pending
        await runtime.flushPendingDataLocally('continue-result-' + id)
        await alerts.drain()
        expect(unexpected, id).toEqual([])
        expect(alerts.shown, id).toEqual([])
        expect(sent, id).toBe(!stop)
    } finally {
        fetch.mockRestore()
        if (stream) vi.unstubAllGlobals()
        alerts.unsubscribe()
    }
    expect(bodies, id).toHaveLength(stream || reply ? replies.length : 0)
    if (!stream && id === 'ollama-hosted') {
        for (const body of bodies) expect(JSON.parse(body).messages[0].content, id).toBe('selected')
    }
    const reopened = createPersistentDataStore()
    await reopened.open()
    const { message: rows, scriptstate } = (await reopened.readConversation('character', 'conversation'))!.value
    return { root, preset, character, before, rows, scriptstate, bodies, replies, outputs, minimum, spoken, firstId, partial: stream?.partial }
}

async function capture(profile: Profile, first: boolean) {
    const { id, reply } = profile
    const { root, preset, character, before, rows, bodies } = await run(profile, false)
    const tail = before.at(-1)!
    const database = first ? { root, preset, character } : { root, preset, tail }
    const parsed = reply ? JSON.parse(bodies[0]) : null
    const request = parsed && Object.fromEntries(promptFields.filter(key => Object.hasOwn(parsed, key)).map(key => [key, parsed[key]]))
    if (reply) expect(Object.keys(request ?? {}), id).not.toHaveLength(0)
    else expect(request, id).toBeNull()
    if (id === 'gpt4o') expect(request, id).not.toHaveProperty('n')
    expect(rows.slice(0, -1), id).toEqual(before.slice(0, -1))
    const row = rows.at(-1)! as Message & { futureMessage?: string }
    const stored = { role: row.role, data: row.data, count: rows.length, futureMessage: row.futureMessage,
        replaced: !!row.chatId && row.chatId !== tail.chatId, responseVariants: row.responseVariants }
    expect(stored, id).toMatchObject({ role: 'char', count: before.length, replaced: true, futureMessage: 'keep me' })
    expect(stored.data, id).not.toBe(tail.data)
    expect(stored.responseVariants, id).toEqual(tail.responseVariants)
    return { id, model: preset.aiModel, base: profile.tail ?? 'char', database, request, reply, stored }
}

async function captureAutomatic(profile: Profile, first: boolean) {
    const { id } = profile
    const { root, preset, character, before, rows, bodies, replies, outputs, minimum } = await run(profile, true)
    const database = first ? { root, preset, character } : { root, preset }
    expect(rows.slice(0, -1), id).toEqual(before)
    const row = rows.at(-1)!
    const stored = { role: row.role, data: row.data, count: rows.length }
    expect(stored.role, id).toBe('char')
    if (id === 'echo') {
        // Echo has no HTTP boundary. Each round returns the configured text unchanged.
        expect(stored.data, id).toBe('!!')
        outputs.push(String(root.echoMessage))
    }
    outputs.push(stored.data)
    expect(outputs, id).toHaveLength(replies.length)
    const rounds = []
    let usedContinueTokens = 0
    for (const [index, data] of outputs.entries()) {
        if (index) {
            expect(data.startsWith(outputs[index - 1]), id).toBe(true)
            expect(data, id).not.toBe(outputs[index - 1])
        }
        usedContinueTokens += await tokenize(data)
        const unfinished = !isLastCharPunctuation(data)
        expect(minimum ? usedContinueTokens < minimum : unfinished, id).toBe(index + 1 < replies.length)
        rounds.push({ body: bodies[index] ?? null, reply: replies[index], data, usedContinueTokens, unfinished })
    }
    if (id === 'gpt4o') {
        expect(usedContinueTokens).toBe(minimum)
        expect(await tokenize(stored.data)).toBeLessThan(minimum)
        let cl100k = 0
        for (const text of outputs.slice(0, -1)) cl100k += (await encodeWithTokenizer(text, 'tik')).length
        expect(cl100k).toBeGreaterThanOrEqual(minimum)
    }
    return { id, model: preset.aiModel, database, rounds, stored }
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

beforeAll(async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Start the WASM loader on its WebView path under Happy DOM.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(readFileSync('public/token/claude/claude.json')).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
})

it('records real buffered Continue requests and replaced rows across wired providers', async () => {
    const cases = []
    for (const profile of profiles) cases.push(await capture(profile, !cases.length))
    const result = { schema: 1, cases: compactRoots(cases) }
    if (process.env.RISUNEST_BUFFERED_CONTINUE_ORACLE) writeFreshCapture('RISUNEST_BUFFERED_CONTINUE_ORACLE', result)
    else expect(JSON.parse(JSON.stringify(result))).toEqual(JSON.parse(readFileSync(expected, 'utf8')))
}, 240_000)

it('records automatic buffered Continue through the final stored reply across wired providers', async () => {
    const cases = []
    for (const profile of profiles) {
        // An ordinary send always starts from the submitted user message.
        if (profile.tail && profile.tail !== 'user') continue
        cases.push(await captureAutomatic(profile, !cases.length))
    }
    const result = { schema: 1, cases: compactRoots(cases) }
    const expectedAuto = 'tests/fixtures/native-generation/buffered-auto-continue.json'
    if (process.env.RISUNEST_BUFFERED_AUTO_CONTINUE_ORACLE) writeFreshCapture('RISUNEST_BUFFERED_AUTO_CONTINUE_ORACLE', result)
    else expect(JSON.parse(JSON.stringify(result))).toEqual(JSON.parse(readFileSync(expectedAuto, 'utf8')))
}, 240_000)

async function captureStream(profile: Profile, automatic: boolean) {
    const id = (automatic ? 'auto-' : profile.output ? 'output-' : '') + profile.id
    const { root, preset, character, before, rows, scriptstate, bodies, replies, outputs, minimum, spoken, firstId, partial } =
        await run(profile, automatic, 'complete')
    const tail = before.at(-1)!
    const row = rows.at(-1)! as Message & { futureMessage?: string }
    const database = { root, preset, character, ...(!automatic && { tail }) }
    expect(rows.slice(0, -1), id).toEqual(automatic ? before : before.slice(0, -1))
    const originalId = automatic ? firstId : tail.chatId
    expect(originalId, id).toBeTruthy()
    const stored = { role: row.role, data: row.data, count: rows.length, replaced: row.chatId !== originalId,
        futureMessage: row.futureMessage, ...(profile.output && { scriptstate }) }
    expect(stored, id).toMatchObject({ role: automatic ? 'char' : tail.role, replaced: false,
        ...(!automatic && { futureMessage: 'keep me' }) })
    let visible: string | undefined
    let partialScriptstate: typeof scriptstate | undefined
    if (!automatic) {
        const stopped = await run(profile, false, 'stop')
        expect(stopped.spoken, id).toEqual([])
        expect(stopped.bodies, id).toEqual(bodies)
        expect(stopped.rows.slice(0, -1), id).toEqual(before.slice(0, -1))
        expect(stopped.rows.at(-1), id).toMatchObject({ role: tail.role, chatId: tail.chatId, futureMessage: 'keep me' })
        visible = stopped.rows.at(-1)!.data
        expect(visible, id).toBe(partialText(profile))
        if (profile.output) {
            partialScriptstate = stopped.scriptstate
            expect(partialScriptstate, id).toEqual({ $order: 'seed' })
            const shown = tail.data.trim() + across + river + '[' + visible + '] M'
            expect(scriptstate, id).toEqual({ $order: 'seedLCM', $shown: shown })
            expect(stored.data, id).toBe(shown + ' seedLCM')
        } else expect(stored.data, id).toBe(visible + river)
        // The punctuation test looks past whitespace, so the space before the incomplete word survives in speech.
        expect(spoken, id).toEqual([across + river + (id === 'gpt4o' ? ' ' : '')])
    }
    outputs.push(stored.data)
    expect(spoken, id).toHaveLength(replies.length)
    expect(outputs, id).toHaveLength(replies.length)
    let usedContinueTokens = 0
    const rounds = []
    for (const [index, raw] of spoken.entries()) {
        usedContinueTokens += await tokenize(raw)
        const unfinished = !isLastCharPunctuation(raw)
        if (automatic) {
            expect(minimum ? usedContinueTokens < minimum : unfinished, id).toBe(index + 1 < replies.length)
            expect(outputs[index], id).toBe((outputs[index - 1] ?? '') + raw)
        }
        rounds.push({ body: bodies[index], reply: replies[index], ...(!automatic && { partial, visible }),
            ...(profile.output && { partialScriptstate }), data: outputs[index], raw, usedContinueTokens, unfinished })
    }
    return { id, model: preset.aiModel, database, automatic, rounds, stored }
}

it('records streamed Continue, Stop and automatic requests across streaming families', async () => {
    const hosted = { id: 'ollama-hosted', preview: 'ollama-hosted', host: 'synthetic-ollama.invalid', reply: null }
    const streamed: Profile[] = [
        ...profiles.filter(({ id }) => ['gpt4o', 'reverse-user', 'responses', 'anthropic', 'gemini', 'ollama-cloud'].includes(id))
            .map(profile => profile.id === 'gpt4o' ? { ...profile, preview: 'openai-direct-stream' } : profile),
        hosted,
    ]
    const cases = []
    for (const profile of streamed) cases.push(await captureStream(profile, false))
    for (const profile of streamed) if (!profile.tail) cases.push(await captureStream(profile, true))
    cases.push(await captureStream({ ...hosted, output: true }, false))
    const result = { schema: 1, cases: compactRoots(cases) }
    const expectedStream = 'tests/fixtures/native-generation/streamed-continue.json'
    if (process.env.RISUNEST_STREAMED_CONTINUE_ORACLE) writeFreshCapture('RISUNEST_STREAMED_CONTINUE_ORACLE', result)
    else expect(JSON.parse(JSON.stringify(result))).toEqual(JSON.parse(readFileSync(expectedStream, 'utf8')))
}, 240_000)

it('keeps an implicit plugin Continue on the user row and distinguishes empty text from no delta', async () => {
    const name = 'fixture'
    const aiModel = 'pluginmodel:::' + name
    const user = { role: 'user', chatId: 'message-c', data: ' Second question. ' }
    for (const { chunks, data } of [
        { chunks: ['first'], data: 'Second question. first' },
        { chunks: [], data: user.data },
        { chunks: [''], data: user.data.trim() },
    ]) {
        const runtime = await installCase(databaseFor(base, {
            root: { useStreaming: false, requestRetrys: 1, streamingDisplayOptimizationMode: 'off' },
            preset: { aiModel, temperature: 45 },
            messages: [...base.messages.slice(0, -1), user],
        }), 'implicit-continue', activateRoots)
        const before = (await storedConversation()).message
        customV3ProviderMetaStore.push({ id: aiModel, name, internalID: aiModel, provider: LLMProvider.AsIs,
            format: LLMFormat.Plugin, flags: [LLMFlags.hasFullSystemPrompt], parameters: ['temperature'], tokenizer: LLMTokenizer.Unknown })
        pluginV2.providers.set(name, async () => ({ success: true, content: new ReadableStream<string>({
            start(controller) {
                for (const chunk of chunks) controller.enqueue(chunk)
                controller.close()
            },
        }) }))
        try {
            resetScriptCache()
            expect(await sendChat({ continue: true, historyLimit: false })).toBe(true)
            await runtime.flushPendingDataLocally('implicit-continue')
            const reopened = createPersistentDataStore()
            await reopened.open()
            const rows = (await reopened.readConversation('character', 'conversation'))!.value.message
            expect(rows.slice(0, -1)).toEqual(before.slice(0, -1))
            expect(rows.at(-1)).toMatchObject({ ...user, data })
        } finally {
            pluginV2.providers.delete(name)
            customV3ProviderMetaStore.pop()
        }
    }
}, 60_000)
