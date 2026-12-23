import 'fake-indexeddb/auto'
import { afterAll, expect, it, vi } from 'vitest'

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

import { LLMFlags, LLMFormat, LLMTokenizer } from '../../src/ts/model/types'
import { reserveGeneration } from '../../src/ts/process/generationState'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { createPersistentDataStore } from '../../src/ts/storage/persistentDataStoreFactory'
import { readOracleCases } from '../rust-core-oracles/oracleFile'
import {
    databaseFor, installCase, observeAlerts, outputObservation, readBase, storedConversation, storedRecords, writeFreshCapture,
} from './openaiOracleSupport'

const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const origin = 'https://synthetic-settings.invalid'
const custom = 'xcustom:::settings'
const text = 'Synthetic settings reply.'
const assistant = { role: 'assistant', content: text }
const chat = { choices: [{ index: 0, finish_reason: 'stop', message: assistant }] }
const responses = { status: 'completed', output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text }] }] }
const anthropic = { type: 'message', role: 'assistant', content: [{ type: 'text', text }], stop_reason: 'end_turn' }
const proxyKey = 'synthetic-proxy-key'
const deviceKey = 'synthetic-unused-key'
const chatPath = '/v1/chat/completions'
const flags = [LLMFlags.hasFirstSystemPrompt, LLMFlags.requiresAlternateRole, LLMFlags.mustStartWithUserInput]
const separate = (model: string) => ({ model, memory: '', emotion: '', translate: '', otherAx: '' })

type Profile = {
    id: string
    format: LLMFormat
    path: string
    reply: object
    target?: string
    baseModel?: string
    byModel?: boolean
    missing?: boolean
    extraFlags?: LLMFlags[]
}

const profiles: Profile[] = [
    { id: 'flags-ollama', format: LLMFormat.Ollama, target: '', path: '/api/chat',
        reply: { model: 'synthetic-local', message: assistant, done: true } },
    { id: 'flags-cloud', format: LLMFormat.Ollama, target: 'ollama-cloud', path: '/api/chat',
        reply: { model: 'synthetic-cloud', message: assistant, done: true } },
    { id: 'override-openai', format: LLMFormat.OpenAICompatible, path: chatPath, reply: chat, byModel: true,
        extraFlags: [LLMFlags.DeveloperRole, LLMFlags.OAICompletionTokens] },
    { id: 'override-responses', format: LLMFormat.OpenAIResponseAPI, path: '/v1/responses', reply: responses },
    { id: 'override-anthropic', format: LLMFormat.Anthropic, path: '/v1/messages', byModel: true,
        extraFlags: [LLMFlags.claudeThinkingOnByDefault],
        reply: anthropic },
    { id: 'override-google', format: LLMFormat.GoogleCloud, path: '/v1beta', extraFlags: [LLMFlags.geminiBlockOff],
        reply: { candidates: [{ content: { role: 'model', parts: [{ text }] }, finishReason: 'STOP' }] } },
    { id: 'override-mistral', format: LLMFormat.Mistral, path: chatPath, reply: chat },
    { id: 'override-cohere', format: LLMFormat.Cohere, path: '/v1/chat', reply: { text, finish_reason: 'COMPLETE' } },
    { id: 'override-custom', format: LLMFormat.OpenAICompatible, path: chatPath, target: custom, reply: chat },
    { id: 'missing-openai', format: LLMFormat.OpenAICompatible, path: chatPath, reply: chat, missing: true },
    { id: 'missing-responses', format: LLMFormat.OpenAIResponseAPI, path: '/v1/responses', reply: responses, missing: true },
    { id: 'flags-anthropic', format: LLMFormat.Anthropic, baseModel: 'reverse_proxy', target: '', path: '/v1/messages',
        byModel: true, extraFlags: [LLMFlags.hasPrefill], reply: anthropic },
    { id: 'flags-cloud-chat', format: LLMFormat.OpenAICompatible, target: 'ollama-cloud', path: chatPath, reply: chat },
    { id: 'flags-cloud-responses', format: LLMFormat.OpenAIResponseAPI, target: 'ollama-cloud', path: '/v1/responses', reply: responses },
    { id: 'flags-cloud-anthropic', format: LLMFormat.Anthropic, target: 'ollama-cloud', path: '/v1/messages', reply: anthropic },
    { id: 'override-kobold', format: LLMFormat.Kobold, target: 'kobold', path: '/api/v1/generate', reply: { results: [{ text }] } },
    { id: 'override-novelai', format: LLMFormat.NovelAI, target: 'novelai_kayra', path: '/ai/generate', reply: { output: text } },
    { id: 'override-legacy', format: LLMFormat.OpenAILegacyInstruct, target: 'instructgpt35', path: '/v1/completions',
        reply: { choices: [{ text }] } },
]

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('captures effective request models, flags and sampling parameters with the base prompt and tokenizer', async () => {
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    const cases = []
    for (const { id, format, baseModel = 'ollama-hosted', target = 'reverse_proxy', path, reply, byModel, missing, extraFlags = [] } of profiles) {
        const url = origin + path
        const endpoint = target === 'ollama-cloud' ? 'https://ollama.com' + path
            : target === 'novelai_kayra' ? 'https://text.novelai.net' + path
            : target === 'instructgpt35' ? 'https://api.openai.com' + path
            : format === LLMFormat.GoogleCloud ? url + '/models/synthetic-target:generateContent?key=' + proxyKey : url
        const database = databaseFor(base, {
            root: {
                openAIKey: deviceKey, usePlainFetch: true, useStreaming: false, requestRetrys: 0,
                removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
                ollamaURL: origin, ollamaModel: 'synthetic-local', ollamaCloudModel: 'synthetic-cloud',
                ollamaApiKey: 'synthetic-cloud-key', ollamaRequestFormat: target === 'ollama-cloud' ? format : LLMFormat.Ollama,
                ...(target === 'novelai_kayra' && { novelai: { token: 'synthetic-novelai-key' } }),
                seperateParametersByModel: !!(byModel || missing),
                ...(target === custom ? {
                    doNotChangeSeperateModels: true,
                    protectedPresetValues: { seperateModelsForAxModels: true, seperateModels: separate(custom) },
                    customModels: [{ id: custom, name: 'Synthetic', internalId: 'synthetic-custom', format, url,
                        tokenizer: LLMTokenizer.tiktokenCl100kBase, flags: [LLMFlags.hasFullSystemPrompt], key: '', params: '' }],
                } : {}),
            },
            preset: {
                aiModel: baseModel, mainPrompt: 'Base {{model}}. CBS {{prefill_supported}}/{{metadata::modelformat}}.',
                temperature: 37, top_p: 0.78,
                ...(target === 'kobold' && { koboldURL: url, instructChatTemplate: 'chatml' }),
                customAPIFormat: format, customProxyRequestModel: 'synthetic-target', forceReplaceUrl: url, proxyKey,
                enableCustomFlags: true, customFlags: [...flags, ...extraFlags], thinkingType: 'off',
                globalNote: format === LLMFormat.Ollama ? 'Closing note.' : '',
                systemContentReplacement: 'Note: {{slot}}', systemRoleReplacement: 'assistant',
                seperateModelsForAxModels: true, seperateModels: separate(target === custom ? 'pluginmodel:::unused' : target),
                seperateParametersEnabled: true, seperateParameters: {
                    memory: { temperature: 91 }, emotion: {}, translate: {}, otherAx: { temperature: 92 },
                    overrides: { 'ollama-hosted': { temperature: 83 },
                        ...(!missing && { reverse_proxy: { temperature: 61, top_p: 0.42, frequency_penalty: 12, presence_penalty: -21 } }) },
                },
            },
            messages: [
                ...base.messages, { role: 'user', data: 'Another question.', chatId: 'message-d' },
            ],
        })
        await installCase(database, id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const records = await storedRecords()
        const before = (await storedConversation()).message
        const answer = { status: 200, contentType: 'application/json', body: JSON.stringify(reply) }
        const requests: { url: string; method: string; headers: Record<string, string>; body: string; reply: typeof answer }[] = []
        const unexpected: string[] = []
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
            const href = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
            // The Ollama SDK spells out the default HTTPS port. Compare the URL fetch sends.
            const url = new URL(href).href
            if (url !== endpoint || !init) {
                unexpected.push(url)
                throw new Error(`${id}: unexpected model settings fixture request to ${url}`)
            }
            const body = typeof init.body === 'string' ? init.body
                : ArrayBuffer.isView(init.body) ? new TextDecoder().decode(init.body) : null
            if (body === null) throw new Error('Expected a serialized request')
            // Happy DOM uses set for record inputs, losing case variants that Fetch appends in order.
            const entries = init.headers instanceof Headers || Array.isArray(init.headers)
                ? init.headers : Object.entries(init.headers ?? {})
            const fields = new Headers()
            for (const [name, value] of entries) {
                fields.append(name.toLowerCase(), String(value).replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, ''))
            }
            const headers = Object.fromEntries(fields)
            requests.push({ url, method: init.method ?? '', headers, body, reply: answer })
            return new Response(answer.body, { status: answer.status, headers: { 'content-type': answer.contentType } })
        })
        const alerts = observeAlerts()
        resetScriptCache()
        const start = Date.now()
        let thrown: string | null = null
        let result: boolean | undefined
        // The chat screen owns the reservation and releases it even when request construction throws.
        const generation = reserveGeneration()
        try {
            if (!generation) throw new Error(`${id}: generation already busy`)
            result = await sendChat({ historyLimit: false }, generation).catch((error: Error) => {
                if (!missing) throw error
                thrown = error.message
                return undefined
            })
            await alerts.drain()
        } finally {
            generation?.release()
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        expect(unexpected, id).toEqual([])
        expect(alerts.shown, id).toEqual([])
        const reopened = createPersistentDataStore()
        await reopened.open()
        const saved = (await reopened.readConversation('character', 'conversation'))!.value.message
        expect(saved.slice(0, before.length), id).toEqual(before)
        let output = null
        if (missing) {
            expect(thrown, id).toBe('No seperate parameters found for model reverse_proxy in model mode model. Please set parameters for this model')
            expect(requests, id).toEqual([])
            expect(saved, id).toHaveLength(before.length)
        } else {
            expect(result, id).toBe(true)
            expect(requests, id).toHaveLength(1)
            const [request] = requests
            expect(request.method, id).toBe('POST')
            expect(request.body, id).toContain(baseModel === 'reverse_proxy' ? 'Base reverse_proxy. CBS 0/0.' : 'Base ollama-hosted. CBS 0/15.')
            if (target === 'instructgpt35') expect(request.headers.authorization, id).toBe('Bearer ' + deviceKey)
            else expect(JSON.stringify(request), id).not.toContain(deviceKey)
            const body = JSON.parse(request.body)
            if (format === LLMFormat.Ollama) {
                expect(body.messages.slice(0, 3).map((m: { role: string }) => m.role), id).toEqual(['system', 'user', 'assistant'])
                expect(body.messages.at(-1), id).toEqual({ role: 'assistant', content: 'Note: Closing note.' })
                expect(body.messages.at(-2).content, id).toBe('Second question.\nAnother question.')
            } else {
                expect((body.generation_config ?? body.parameters ?? body).temperature, id).toBe(byModel ? 0.61 : 0.37)
                if (body.prompt || target === 'novelai_kayra') {
                    expect(body.prompt ?? body.input, id).toContain('Second question.\nAnother question.')
                }
                if (id === 'override-openai') {
                    expect(body.max_completion_tokens, id).toBe(64)
                    expect(body.messages[0].role, id).toBe('developer')
                }
                if (target === custom) {
                    expect(request.headers.authorization, id).toBe('Bearer')
                    expect(body.messages.at(-1).content, id).toBe('Another question.')
                }
            }
            expect(saved, id).toHaveLength(before.length + 1)
            output = outputObservation(saved.at(-1), start, Date.now())
            expect(output, id).toMatchObject({ text, role: 'char', timeWithinSend: true, chatIdIsGenerationId: true })
        }
        cases.push({ id, database: records, requests, output, alerts: alerts.shown, thrown })
    }
    writeFreshCapture('RISUNEST_MODEL_SETTINGS_SEND_ORACLE', { schema: 1, cases })
}, 120_000)
