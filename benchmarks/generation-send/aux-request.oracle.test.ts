import 'fake-indexeddb/auto'
import { readFileSync, writeFileSync } from 'node:fs'
import { get } from 'svelte/store'
import { afterAll, expect, it, vi } from 'vitest'
import { language } from '../../src/lang'
import { getCurrentCharacter, normalizeDatabaseDefaults, setDatabaseLite, type Database } from '../../src/ts/storage/database.svelte'
import { deriveEffectivePersonaMirrors } from '../../src/ts/storage/effectiveIdentityState'
import { alertStore, selectedCharID } from '../../src/ts/stores.svelte'
import { requestChatData, requestChatDataMain } from '../../src/ts/process/request/request'
import { RisuAccessClient } from '../../src/ts/process/mcp/risuaccess'
import { buildImageTranslationRequest } from '../../src/ts/process/request/imageTranslation'
import { readSingleReply } from '../../src/ts/process/request/singleReply'
import { runTrigger, type triggerscript } from '../../src/ts/process/triggers'
import { getModelInfo } from '../../src/ts/model/modellist'
import { customV3ProviderMetaStore } from '../../src/ts/plugins/apiV3/v3.svelte'
import { pluginV2 } from '../../src/ts/plugins/plugins.svelte'
import { testNetwork } from '../../tests/support/testNetwork'
import { luaAssetResponse } from './happyDomLuaRuntime'
import { loadSyntheticPlugin, recordSubrequestPlugin, unloadSyntheticPlugin, type SubrequestPlugin } from './pluginOracleSupport'

// Vitest evaluates Svelte roots before circular imports of the database have settled.
const startup = vi.hoisted(() => ({ ready: false, roots: [] as (() => void)[], dispose: [] as (() => void)[] }))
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

// The browser decodes and stores a generated image. The recording keeps what it was given under a fixed id.
const images = vi.hoisted(() => ({ stored: [] as { key: string; data: string }[], failure: '' }))
vi.mock('../../src/ts/process/files/inlays', async original => ({
    ...await original<typeof import('../../src/ts/process/files/inlays')>(),
    writeInlayImage: async (image: HTMLImageElement, { id }: { id: string }) => {
        images.stored.push({ key: id, data: image.src.split(',')[1] })
        if (images.failure) throw Error(images.failure)
        return id
    },
}))

type Args = Parameters<typeof requestChatData>
type Reply = { status: number; body?: unknown; frames?: unknown[]; text?: string }
type Case = {
    id: string
    mode: Args[1]
    settings: Partial<Database>
    options: Pick<Args[0], 'bias' | 'maxTokens' | 'temperature' | 'noMultiGen' | 'useStreaming' | 'staticModel' | 'blockPlugins' | 'schema'>
        & { expectedModel?: string; forceStreaming?: boolean }
    /** Set by the caller, which then reads the whole reply. The native command takes it as given with a schema. */
    extractJson?: Args[0]['extractJson']
    direct?: boolean
    messages: Args[0]['formated']
    replies: Reply[]
    cancel?: 'before' | 'during'
    /** The caller also reads a streamed reply. */
    acceptStream?: true
    /** The native request is offered no tools of the selected MCP modules. */
    withoutTools?: true
    /** The caller offers the tools of the Risu Access client, as Iris does. */
    risuAccess?: true
    plugin?: SubrequestPlugin
    context?: { chat: typeof requestContext.chat; triggerscript: triggerscript[] }
    /** No conversation is open, as on the home screen. */
    withoutCharacter?: true
    /** Storing a generated image fails with this message. */
    storeFailure?: string
}
type RequestRecord = { method: string; path: string; body: unknown; url?: string; headers?: Record<string, string> }

const fixturePath = 'tests/fixtures/native-generation/aux-request.json'
const write = process.env.RUST_CORE_ORACLE_WRITE === '1'
const expected = write ? undefined : JSON.parse(readFileSync(fixturePath, 'utf8'))
const captures: unknown[] = []
const defaults = {
    aiModel: 'gpt4o', subModel: 'gpt41-mini', openAIKey: 'synthetic-openai', claudeAPIKey: 'synthetic-claude',
    usePlainFetch: true, useStreaming: true, genTime: 1, requestRetrys: 0, antiServerOverloads: false,
    maxResponse: 321, temperature: 80, top_p: 0.9, top_k: 30, frequencyPenalty: 20, PresensePenalty: 30,
    thinkingType: 'off', thinkingTokens: 1024, fallbackWhenBlankResponse: false,
    seperateModelsForAxModels: false,
    seperateModels: { memory: 'gpt4om', emotion: 'gpt41-nano', translate: 'gpt4om', otherAx: 'gpt41-nano' },
} satisfies Partial<Database>

const answer = (content: string, reason?: string): Reply => ({ status: 200, body: { choices: [
    { message: { role: 'assistant', content }, ...(reason && { finish_reason: reason }) },
] } })
/** A reply in a character set that the case excludes. */
const banned = answer('안녕')
const stream = (...frames: unknown[]): Reply => ({ status: 200, frames })
const openaiFrame = (content: string) => ({ choices: [{ index: 0, delta: { content } }] })
const geminiFrame = (text: string) => ({ candidates: [{ content: { role: 'model', parts: [{ text }] } }] })
const failure = { status: 400, body: { error: { message: 'First model failed' } } }
const overload = { status: 529, body: { type: 'error', error: { type: 'overloaded_error', message: 'Overloaded' } } }
const recovered = { status: 200, body: { type: 'message', role: 'assistant', content: [{ type: 'text', text: 'Recovered' }], stop_reason: 'end_turn' } }
const fallback = (...memory: string[]) => ({ model: [], memory, emotion: [], translate: [], otherAx: [] })
const params = (temperature: number) => ({ temperature, top_p: 0.75, presence_penalty: 5, frequency_penalty: 10 })
const separate = {
    seperateModelsForAxModels: true, seperateParametersEnabled: true,
    seperateParameters: { memory: params(15), emotion: params(25), translate: params(35), otherAx: params(45), overrides: {} },
} satisfies Partial<Database>

function row(id: string, mode: Case['mode'], settings: Case['settings'], options: Partial<Case['options']> = {},
    replies: Reply[] = [answer('Accepted')]): Case {
    return { id, mode, settings, options: { bias: {}, ...options }, messages: [{ role: 'user', content: 'The tide rose.' }], replies }
}

const gemini = { google: { accessToken: 'synthetic-google', projectId: '' } }
const provider = 'synthetic-provider'
const pluginModel = 'pluginmodel:::' + provider

const lookup = { name: 'risu-list-characters', input: { count: 1, offset: 0 } }
const chatCall: Reply = { status: 200, body: { choices: [{ message: { role: 'assistant', content: 'Looking.', tool_calls: [
    { id: 'call_1', type: 'function', function: { name: lookup.name, arguments: JSON.stringify(lookup.input) } },
] } }] } }

/** One round of a Risu Access tool. */
function iris(id: string, settings: Case['settings'], replies: Reply[]): Case {
    return { ...row('risu-access-' + id, 'otherAx', settings, { noMultiGen: true }, replies), risuAccess: true, messages: [
        { role: 'system', content: 'You are a guide.' },
        { role: 'user', content: 'Who is selected?' },
    ] }
}

const unknown = { name: 'lookup', input: { query: 'synthetic' } }
const unknownCall = { id: 'call_1', type: 'function', function: { name: unknown.name, arguments: JSON.stringify(unknown.input) } }
const chatUnknown: Reply = { status: 200, body: { choices: [{ message: { role: 'assistant', content: 'Looking.', tool_calls: [unknownCall] } }] } }
const claudeUnknown: Reply = { status: 200, body: { type: 'message', role: 'assistant', stop_reason: 'tool_use', content: [
    { type: 'text', text: 'Looking.' }, { type: 'tool_use', id: 'toolu_1', ...unknown },
] } }
const parameters = { type: 'object', properties: { query: { type: 'string' } } }

/** A request whose model calls a tool that no client offers. An additional parameter can declare it. */
function toolCall(id: string, settings: Case['settings'], replies: Reply[], declaration?: unknown, options: Partial<Case['options']> = {}): Case {
    const additionalParams: [string, string][] = declaration ? [['tools', 'json::' + JSON.stringify([declaration])]] : []
    return row('tools-' + id, 'submodel', { applyAdditionalParamsToAll: true, additionalParams, ...settings }, { noMultiGen: true, ...options }, replies)
}
const chatTool = { type: 'function', function: { name: unknown.name, parameters } }

const kobold = {
    koboldURL: 'https://synthetic-kobold.invalid', maxContext: 4096, instructChatTemplate: 'jinja',
    JinjaTemplate: '{% for message in messages %}[{{ message.role }}|{{ risu_user }}|{{ risu_char }}] {{ message.content }}\n{% endfor %}',
}
const customId = 'xcustom:::synthetic-cohere'
const cohere = { cohereAPIKey: 'synthetic-cohere', systemContentReplacement: 'replacement {{slot}}' }

function profile(id: string, memory: string, settings: Case['settings'], replies: Reply[]): Case {
    const entry = row('profile-' + id, 'memory', {
        ...separate, seperateModels: { ...defaults.seperateModels, memory }, ...settings,
    }, { maxTokens: 94, useStreaming: false, ...(memory === 'ollama-cloud' ? {} : { temperature: 0.26 }) }, replies)
    entry.messages = [
        { role: 'system', content: 'Summarize the tide.' },
        { role: 'user', content: 'The tide rose.' },
        { role: 'assistant', content: 'The boats moved.' },
        { role: 'system', content: 'Include the boats.' },
        { role: 'user', content: 'What happened?' },
    ]
    return entry
}

function cloud(id: string, format: Database['ollamaRequestFormat'], reply: Reply): Case {
    return profile('cloud-' + id, 'ollama-cloud', {
        ollamaRequestFormat: format, ollamaApiKey: 'synthetic-ollama', ollamaCloudModel: 'synthetic-cloud:latest',
    }, [reply])
}
const structured = {
    jsonSchemaEnabled: true, strictJsonSchema: true, extractJson: 'answer',
    jsonSchema: '{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}',
}
const buffered = { useStreaming: false, noMultiGen: true }

const requestContext = {
    chat: { scriptstate: { $prefix: 'high' }, message: [{ role: 'user', data: 'Tide', chatId: 'last' }] },
    triggerscript: [{ type: 'request', comment: '', conditions: [], effect: [
        { type: 'v2GetRequestState', index: '0', indexType: 'value', outputVar: 'current', indent: 0 },
        { type: 'v2ConcatString', source1: 'current', source1Type: 'var', source2: ' {{getvar::prefix}}{{lastmessageid}}', source2Type: 'value', outputVar: 'edited', indent: 0 },
        { type: 'v2SetRequestState', index: '0', indexType: 'value', value: 'edited', valueType: 'var', indent: 0 },
    ] }] satisfies triggerscript[],
}
/** TypeScript runs an editRequest listener only for the main request. */
const listenerContext = {
    chat: requestContext.chat,
    triggerscript: [{ type: 'start', comment: '', conditions: [], effect: [{ type: 'triggerlua',
        code: "listenEdit('editRequest', function(id, value) value[1].content = 'Changed.' return value end)" }] }] satisfies triggerscript[],
}
const dynamicSchema = {
    ...structured, subModel: 'gpt4om',
    jsonSchema: 'interface Reply {\n    {{getvar::prefix}}{{lastmessage}}: string;\n}',
    extractJson: '{{getvar::prefix}}{{lastmessage}}',
}
const dynamicReply = answer('{"highTide":"Full tide."}')
const png = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='
const translated = { content: 'Tide', translation: 'Marée' }
const regions = JSON.stringify([{ ...translated, x_min: 0, y_min: 0, x_max: 1, y_max: 1, bg_hex_color: '#ffffff', text_hex_color: '#000000' }])

function imageTranslation(id: string, mode: 'auto' | 'manual', settings: Case['settings'], reply: Reply): Case {
    const { formated, bias, schema, extractJson } = buildImageTranslationRequest(mode, 'Translate into {{slot}}.', 'French', png)
    return { ...row('image-translation-' + id, 'translate', settings, { bias, schema }, [reply]), extractJson, messages: formated }
}

function novelList(id: string, body: Reply['body'], status = 200): Case {
    return {
        ...row(id, 'model', { novellistAPI: 'synthetic-novellist' },
            { blockPlugins: true, staticModel: 'novellist_damsel' }, [{ status, body }]),
        direct: true,
        messages: [{ role: 'assistant', content: '「Hello.」' }, { role: 'user', content: '「The tide rose.」' }],
    }
}

const cases: Case[] = [
    { ...row('schema-selected', 'submodel', dynamicSchema, buffered, [dynamicReply]), context: requestContext },
    { ...row('direct-schema-selected', 'memory', { ...dynamicSchema, fallbackModels: fallback('gpt4o') },
        { staticModel: 'gpt4om', blockPlugins: true }, [dynamicReply]), context: requestContext, direct: true },
    { ...row('trigger-retry-reset', 'translate', {
        requestRetrys: 1, fallbackModels: { ...fallback(), translate: ['gpt4o', 'gpt41-nano'] },
    }, {}, [failure, failure, answer('Recovered')]), messages: [{ role: 'user', content: '\uE9B8hello\uE9B9' }],
        context: requestContext, plugin: 'replacers' },
    { ...row('request-listener', 'submodel', {}), context: listenerContext },
    imageTranslation('auto', 'auto', { subModel: 'gpt4om', gptVisionQuality: 'high' }, answer(regions)),
    imageTranslation('manual', 'manual', {
        ...structured, extractJson: 'translation', subModel: 'gemini-2.5-flash', google: { accessToken: 'synthetic-google', projectId: '' },
    }, { status: 200, body: { candidates: [
        { finishReason: 'STOP', content: { role: 'model', parts: [{ text: JSON.stringify(translated) }] } },
    ] } }),
    imageTranslation('claude', 'auto', { subModel: 'claude-sonnet-4-6' },
        { ...recovered, body: { ...recovered.body, content: [{ type: 'text', text: regions }] } }),
    row('schema-translate', 'translate', { ...separate, ...structured }, { ...buffered, maxTokens: 512 },
        [answer('{"answer":"La marea subió."}')]),
    row('schema-memory-fallback', 'memory', {
        ...structured, fallbackWhenBlankResponse: true, fallbackModels: fallback('claude-sonnet-4-6', 'gpt4o'),
    }, buffered, [
        // The first answer has no value at the extraction path, so it is blank.
        { ...recovered, body: { ...recovered.body, content: [{ type: 'text', text: '{"note":"First summary."}' }] } },
        answer('{"answer":"Second summary."}'),
    ]),
    row('schema-memory-gemini', 'memory', {
        ...structured, jsonSchema: 'interface Summary {\n    answer: string;\n}',
        subModel: 'gemini-flash-lite-latest', google: { accessToken: 'synthetic-google', projectId: '' },
    }, buffered, [{ status: 200, body: { candidates: [
        { finishReason: 'STOP', content: { role: 'model', parts: [{ text: '{"answer":"Gemini summary."}' }] } },
    ] } }]),
    profile('cloud-schema-responses', 'ollama-cloud', {
        ...structured, ollamaRequestFormat: 18, ollamaApiKey: 'synthetic-ollama', ollamaCloudModel: 'synthetic-cloud:latest',
    }, [{ status: 200, body: { output_text: '{"answer":"Responses summary."}' } }]),
    ...(['model', 'submodel', 'memory', 'emotion', 'translate', 'otherAx'] as const).flatMap(mode => [
        row(mode + '-shared', mode, {}),
        mode === 'translate'
            ? row('translate-separate', mode, { ...separate, genTime: 2 }, { useStreaming: false, noMultiGen: true, maxTokens: 512 })
            : row(mode + '-separate', mode, separate),
    ]),
    { ...row('suggestion', 'submodel', {}, {}, [answer('Accepted', 'stop')]), messages: [
        { role: 'system', content: 'Suggest a reply.' },
        { role: 'user', content: 'Synthetic User:Hello,Synthetic Character:\uE9B8hello\uE9B9.' },
    ] },
    { ...row('image-prompt', 'submodel', { genTime: 2 }, { temperature: 0.2, maxTokens: 300, noMultiGen: true, useStreaming: false }),
        messages: [{ role: 'system', content: 'Describe the scene.' }, { role: 'user', content: 'Chat:\nThe tide rose.' }] },
    row('emotion-bias', 'emotion', {}, { maxTokens: 30, bias: { 23: -8, 401: 4 } }),
    row('missing-model-parameters', 'translate', { ...separate, seperateParametersByModel: true }, {}, []),
    row('fallback-replaces-separate', 'memory', { ...separate, fallbackModels: fallback('gpt4o') }),
    row('fallback-after-retries', 'memory', { requestRetrys: 1, fallbackModels: fallback('gpt4o', 'gpt41-nano') },
        {}, [failure, failure, failure, answer('Second model')]),
    row('last-failure', 'memory', { fallbackModels: fallback('gpt4o', 'gpt41-nano') },
        {}, [failure, { status: 400, body: { error: { message: 'Last model failed' } } }]),
    row('blank-switch', 'memory', { fallbackWhenBlankResponse: true, fallbackModels: fallback('gpt4o', 'gpt41-nano') },
        {}, [answer(' \n'), answer('Second model')]),
    row('blank-accepted', 'memory', { fallbackModels: fallback('gpt4o', 'gpt41-nano') }, {}, [answer('')]),
    row('blank-exhausted', 'memory', { fallbackWhenBlankResponse: true, fallbackModels: fallback('gpt4o') }, {}, [answer('')]),
    row('banned-script', 'submodel', { banCharacterset: ['Hang'] }, {}, [banned]),
    { ...row('banned-accepted', 'submodel', { banCharacterset: ['Thai', 'Hang'], requestRetrys: 2 }, {}, [banned, answer('Hello')]),
        context: requestContext },
    { ...row('banned-exhausted', 'translate', { banCharacterset: ['Hang'], requestRetrys: 1,
        fallbackModels: { ...fallback(), translate: ['gpt4o', 'gpt41-nano'] } }, {}, [banned, banned, banned, banned]),
        context: requestContext, plugin: 'replacers' },
    row('banned-after-overload', 'submodel', { subModel: 'claude-sonnet-4-6', antiServerOverloads: true, requestRetrys: 1, banCharacterset: ['Hang'] },
        {}, [overload, { ...recovered, body: { ...recovered.body, content: [{ type: 'text', text: '안녕' }] } }]),
    row('overload-recovery', 'submodel', { subModel: 'claude-sonnet-4-6', antiServerOverloads: true, requestRetrys: 1 },
        {}, [overload, overload, recovered]),
    row('overload-failure', 'submodel', { subModel: 'claude-sonnet-4-6' }, {}, [overload]),
    row('anthropic-failure', 'submodel', { subModel: 'claude-sonnet-4-6' }, {}, [failure]),
    row('anthropic-empty', 'submodel', { subModel: 'claude-sonnet-4-6' }, {}, [{ status: 200, body: { content: [] } }]),
    row('overload-fallback', 'memory', { fallbackModels: fallback('claude-sonnet-4-6', 'gpt4o') },
        {}, [overload, answer('Second model')]),
    row('plugin-early-return', 'emotion', { currentPluginProvider: 'missing',
        fallbackModels: { ...fallback(), emotion: ['custom', 'gpt4o'] } }, {}, []),
    { ...row('cancel-before', 'submodel', {}, {}, []), cancel: 'before' },
    { ...row('cancel-during', 'memory', { fallbackModels: fallback('gpt4o', 'gpt41-nano') }), cancel: 'during' },
    { ...row('direct-static', 'memory', { ...separate, fallbackModels: fallback('gpt4o'), banCharacterset: ['Hangul'] },
        { blockPlugins: true, staticModel: 'gpt41-nano' }, [answer('안녕')]), direct: true,
        messages: [{ role: 'user', content: 'Literal \uE9B8hello\uE9B9.' }] },
    { ...row('direct-separate', 'memory', { ...separate, fallbackModels: fallback('gpt4o') },
        { blockPlugins: false, staticModel: '', expectedModel: defaults.seperateModels.memory }), direct: true },
    { ...row('direct-finish-reason', 'model', {}, { blockPlugins: true, expectedModel: defaults.aiModel },
        [answer('Accep', 'length')]), direct: true },
    { ...row('direct-failure', 'model', { requestRetrys: 2 }, { blockPlugins: true, expectedModel: defaults.aiModel }, [failure]), direct: true },
    { ...row('direct-multigen-chat', 'model', { ...structured, genTime: 2 }, { blockPlugins: true, expectedModel: defaults.aiModel },
        [{ status: 200, body: { choices: [
            { message: { role: 'assistant', content: '' } },
            { message: { role: 'assistant', content: '{"answer":"Second choice"}' } },
        ] } }]), direct: true },
    { ...row('direct-multigen-reasons', 'model', { genTime: 2 }, { blockPlugins: true, staticModel: 'gpt4o' },
        [{ status: 200, body: { choices: [
            { message: { role: 'assistant', content: 'First tide.' } },
            { message: { role: 'assistant', content: 'Second tide.' }, finish_reason: 'stop' },
        ] } }]), direct: true },
    { ...row('direct-multigen-empty', 'model', { genTime: 2 }, { blockPlugins: true, staticModel: 'gpt4o' },
        [{ status: 200, body: { choices: [] } }]), direct: true },
    { ...row('direct-multigen-responses', 'model', { genTime: 2 }, { blockPlugins: true, staticModel: 'gpt4o-response-api' },
        [{ status: 200, body: { output_text: 'Single response' } }]), direct: true },
    novelList('direct-novellist', { data: ['Welcome.」Synthetic User 「Thanks.」'] }),
    novelList('direct-novellist-error', { error: 'Invalid token' }),
    novelList('direct-novellist-401', { error: 'Invalid token' }, 401),
    { ...row('direct-blocked-configured', 'submodel', { subModel: pluginModel }, { blockPlugins: true, expectedModel: pluginModel }, []), direct: true },
    { ...row('direct-blocked-static', 'model', {}, { blockPlugins: true, staticModel: pluginModel }, []), direct: true },
    { ...row('direct-allowed', 'model', { min_p: 0, repetition_penalty: 1 }, { blockPlugins: false, staticModel: 'pluginmodel:::synthetic' }, []),
        direct: true, plugin: 'provider' },
    { ...row('direct-legacy-provider', 'model', { aiModel: 'custom', currentPluginProvider: 'synthetic', min_p: 0, repetition_penalty: 1 },
        { blockPlugins: true, expectedModel: 'custom' }, []), direct: true, plugin: 'provider' },
    { ...row('direct-media', 'model', { gptVisionQuality: 'high' }, { blockPlugins: true, staticModel: 'gpt4o' }), direct: true,
        messages: [{ role: 'user', content: 'Describe.', multimodals: [{ type: 'image', base64: png, width: 1, height: 1 }] }] },
    { ...row('direct-image-address', 'model', {}, { blockPlugins: true, staticModel: 'gpt4o' }), direct: true,
        messages: [{ role: 'user', content: 'Describe.', multimodals: [{ type: 'image', base64: 'https://synthetic.invalid/image.png' }] }] },
    { ...row('direct-foreign-messages', 'model', {}, { blockPlugins: true, staticModel: 'gpt4o' }), direct: true, messages: [
        { role: 'user', content: [{ type: 'text', text: 'Describe.' }, { type: 'image_url', image_url: { url: 'https://synthetic.invalid/image.png' } }] },
        { role: 'assistant', content: null, tool_calls: [unknownCall] },
        { role: 'tool', content: 'Sunny.', tool_call_id: 'call_1' },
        { role: 'developer', content: 'Aside.', memo: null },
    ] as unknown as Case['messages'] },
    { ...row('script-foreign-roles', 'otherAx', {}, { noMultiGen: true }), messages: [
        { role: 'user', content: 'Hi' }, { role: 'tool', content: 'Sunny.' }, { role: 'developer', content: 'Aside.' },
    ] as unknown as Case['messages'] },
    { ...row('stream-subtitle', 'model', { ...gemini, aiModel: 'gemini-2.5-flash' }, { useStreaming: true, noMultiGen: true },
        [stream(geminiFrame('[00:00] '), geminiFrame('Low tide'))]), acceptStream: true,
        messages: [{ role: 'user', content: 'Transcribe.', multimodals: [
            { type: 'video', base64: 'data:video/mp4;base64,AAAA' }, { type: 'audio', base64: 'data:audio/mp3;base64,AAEC' },
        ] }] },
    { ...row('stream-turned-off', 'model', { useStreaming: false, genTime: 2 }, { useStreaming: true, noMultiGen: true }), acceptStream: true },
    { ...row('stream-script', 'otherAx', { useStreaming: false, subModel: 'gpt4om' }, { useStreaming: true, forceStreaming: true, noMultiGen: true },
        [stream(openaiFrame('Low '), openaiFrame('tide.'))]), acceptStream: true,
        messages: [{ role: 'user', content: 'Describe.', multimodals: [{ type: 'image', base64: png }] }] },
    { ...row('script-images', 'model', { aiModel: 'claude-sonnet-4-6' }, buffered, [recovered]), messages: [
        { role: 'system', content: 'Compare the pictures.' },
        { role: 'user', content: 'First.', multimodals: [{ type: 'image', base64: png }, { type: 'image', base64: 'data:image/webp;base64,AAAA' }] },
        { role: 'user', content: 'Second.' },
    ] },
    { ...row('selected-mcp-module', 'submodel', {
        modules: [{ id: 'synthetic-module', name: 'Synthetic', description: '', mcp: { url: 'internal:dice' } }], enabledModules: ['synthetic-module'],
    }), withoutTools: true },
    iris('chat', { subModel: 'gpt4om' }, [chatCall, answer('Synthetic Character.')]),
    iris('chat-banned', { subModel: 'gpt4om', banCharacterset: ['Hang'], requestRetrys: 1 }, [chatCall, banned, chatCall, answer('Synthetic Character.')]),
    iris('chat-banned-fallback', { banCharacterset: ['Hang'], fallbackModels: { ...fallback(), otherAx: ['gpt4om', 'gpt4o'] } },
        [chatCall, banned, chatCall, answer('Synthetic Character.')]),
    iris('chat-follow-up-fails', { subModel: 'gpt4om' }, [chatCall, failure]),
    iris('claude', { subModel: 'claude-sonnet-4-6' }, [
        { ...recovered, body: { ...recovered.body, stop_reason: 'tool_use', content: [
            { type: 'text', text: 'Looking.' }, { type: 'tool_use', id: 'toolu_1', ...lookup },
        ] } },
        recovered,
    ]),
    iris('gemini', { ...gemini, subModel: 'gemini-2.5-flash' }, [
        { status: 200, body: { candidates: [{ finishReason: 'STOP', content: { role: 'model', parts: [
            { text: 'Looking.' }, { functionCall: { name: lookup.name, args: lookup.input } },
        ] } }] } },
        { status: 200, body: { candidates: [{ finishReason: 'STOP', content: { role: 'model', parts: [{ text: 'Synthetic Character.' }] } }] } },
    ]),
    iris('not-offered', { ...cohere, subModel: 'cohere-command-r-plus-04-2024' }, [{ status: 200, body: { text: 'No tools.' } }]),
    toolCall('declared-chat', { subModel: 'gpt4om' }, [chatUnknown, answer('Low tide.')], chatTool),
    { ...toolCall('declared-chat-stream', { subModel: 'gpt4om' }, [
        stream(openaiFrame('Looking.'), { choices: [{ index: 0, delta: { tool_calls: [{ index: 0, ...unknownCall }] } }] }),
        stream(openaiFrame('Low tide.')),
    ], chatTool, { useStreaming: true }), acceptStream: true },
    { ...toolCall('declared-direct', {}, [chatUnknown, answer('Low tide.')], chatTool, { blockPlugins: true, staticModel: 'gpt4o' }), direct: true },
    toolCall('undeclared-responses', { subModel: 'gpt4o-response-api' }, [
        { status: 200, body: { output: [
            { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Looking.' }] },
            { type: 'function_call', id: 'fc_1', call_id: 'call_1', name: unknown.name, arguments: JSON.stringify(unknown.input) },
        ] } },
        { status: 200, body: { output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Low tide.' }] }] } },
    ]),
    toolCall('declared-gemini', { ...gemini, subModel: 'gemini-2.5-flash' }, [
        { status: 200, body: { candidates: [{ finishReason: 'STOP', content: { role: 'model', parts: [
            { text: 'Looking.' }, { functionCall: { name: unknown.name, args: unknown.input } },
        ] } }] } },
        { status: 200, body: geminiFrame('Low tide.') },
    ], { functionDeclarations: [{ name: unknown.name, parameters }] }),
    toolCall('declared-claude', { subModel: 'claude-sonnet-4-6' }, [claudeUnknown, recovered], { name: unknown.name, input_schema: parameters }),
    toolCall('undeclared-chat', { subModel: 'gpt4om' }, [chatUnknown, answer('Low tide.')]),
    toolCall('undeclared-claude', { subModel: 'claude-sonnet-4-6' }, [claudeUnknown, recovered]),
    toolCall('undeclared-claude-retry', { subModel: 'claude-sonnet-4-6', requestRetrys: 1 }, [claudeUnknown, failure, recovered]),
    toolCall('responses-search', { subModel: 'gpt4o-response-api', modelTools: ['search'] }, [{ status: 200, body: { output_text: 'Low tide.' } }]),
    profile('echo', 'echo_model', { echoMessage: 'Echo summary.', echoDelay: 0 }, []),
    profile('echo-banned', 'echo_model', { echoMessage: '안녕', echoDelay: 0, banCharacterset: ['Hang'], requestRetrys: 1 }, []),
    profile('novelai', 'novelai_kayra', { novelai: { token: 'synthetic-novelai', model: 'kayra-v1' }, NAIappendName: true },
        [{ status: 200, body: { output: 'NovelAI summary.' } }]),
    profile('instruct', 'instructgpt35', {}, [{ status: 200, body: { choices: [{ text: '##\nInstruct summary.' }] } }]),
    profile('cohere', 'cohere-command-r-plus-04-2024', cohere, [{ status: 200, body: { text: 'Cohere summary.' } }]),
    profile('custom-keyless', customId, {
        ...cohere, customModels: [{
            id: customId, internalId: 'synthetic', name: 'Synthetic', format: 8, tokenizer: 11, flags: [7],
            url: 'https://synthetic-cohere.invalid/v1/chat', key: '', params: '',
        }],
    }, [{ status: 200, body: { text: 'Keyless summary.' } }]),
    profile('template', 'kobold', kobold, [{ status: 200, body: { results: [{ text: 'Kobold summary.' }] } }]),
    { ...profile('cohere-empty', 'cohere-command-r-plus-04-2024', cohere, []),
        messages: [{ role: 'user', content: 'What happened?' }] },
    profile('template-noretry', 'kobold', {
        ...kobold, requestRetrys: 2, fallbackModels: fallback('kobold', 'echo_model'), echoMessage: 'Fallback summary.',
    }, [failure]),
    profile('template-ooba', 'ooba', {
        textgenWebUIBlockingURL: 'https://synthetic-ooba.invalid/api', instructChatTemplate: 'chatml',
        localStopStrings: ['END', '\\nUser:'],
    }, [{ status: 200, body: { choices: [{ text: '##\nOoba summary.' }] } }]),
    profile('template-missing', 'kobold', { ...kobold, seperateParametersByModel: true }, []),
    cloud('native', 15, { status: 200, body: { message: { role: 'assistant', content: 'Ollama summary.' }, done: true } }),
    profile('cloud-banned', 'ollama-cloud', {
        ollamaRequestFormat: 15, ollamaApiKey: 'synthetic-ollama', ollamaCloudModel: 'synthetic-cloud:latest', banCharacterset: ['Hang'], requestRetrys: 1,
    }, Array(2).fill({ status: 200, body: { message: { role: 'assistant', content: '안녕' }, done: true } })),
    cloud('chat', 0, answer('Chat summary.')),
    cloud('responses', 18, { status: 200, body: { output_text: 'Responses summary.' } }),
    cloud('anthropic', 2, recovered),
    { ...row('pp3-submodel-retry', 'submodel', { requestRetrys: 1 }, {}, [failure, answer('Recovered')]), plugin: 'hooks' },
    { ...row('pp3-submodel-throw', 'submodel', {}, {}, []), plugin: 'throw' },
    { ...row('pp3-submodel-custom', 'submodel', { subModel: 'custom', currentPluginProvider: 'synthetic',
        requestRetrys: 1, min_p: 0, repetition_penalty: 1 }, {}, []), plugin: 'provider' },
    { ...row('pp3-translate-provider', 'translate', { ...separate, seperateModels: {
        ...defaults.seperateModels, translate: 'pluginmodel:::synthetic',
    } }, { maxTokens: 70 }, []), plugin: 'provider' },
    { ...row('banned-plugin-model', 'translate', { ...separate, banCharacterset: ['Latn'], requestRetrys: 1,
        fallbackModels: { ...fallback(), translate: ['pluginmodel:::synthetic', 'gpt4o'] } }, { maxTokens: 70 }, []), plugin: 'provider' },
]

const choices: Reply = { status: 200, body: { choices: ['First tide.', 'Second tide.'].map(content => ({ message: { role: 'assistant', content }, finish_reason: 'stop' })) } }
const batching = { claudeBatching: true, useStreaming: false, subModel: 'claude-sonnet-4-6' }
const batchId = 'msgbatch_synthetic'
const batchStatus = (processing_status: string): Reply => ({ status: 200, body: { id: batchId, processing_status } })
const batchResult = (result: unknown): Reply => ({ status: 200, text: JSON.stringify({ custom_id: 'synthetic', result }) + '\n' })

/** Claude answers a batch with a stream whatever the caller asks for. This caller reads it. */
function batch(id: string, replies: Reply[], settings: Case['settings'] = {}): Case {
    return { ...row('claude-batch-' + id, 'submodel', { ...batching, ...settings }, buffered, replies), acceptStream: true }
}

const drawing = { ...gemini, subModel: 'gemini-2.5-flash-image' }
const drawn: Reply = { status: 200, body: { candidates: [{ content: { role: 'model', parts: [
    { text: 'Low tide.' }, { inlineData: { mimeType: 'image/png', data: png.split(',')[1] } }, { text: 'Rising.' },
] } }] } }

cases.push(
    row('gemini-image-output', 'submodel', { ...gemini, subModel: 'gemini-2.5-flash', outputImageModal: true }, {},
        [{ status: 200, body: geminiFrame('Low tide.') }]),
    { ...row('gemini-image-output-stream', 'submodel', { ...gemini, subModel: 'gemini-2.5-flash', outputImageModal: true },
        { useStreaming: true, noMultiGen: true }, [stream(geminiFrame('Low '), geminiFrame('tide.'))]), acceptStream: true },
    row('choices-chat', 'submodel', { subModel: 'gpt4om', genTime: 2 }, {}, [choices]),
    { ...row('choices-unchanged', 'emotion', {
        genTime: 2, banCharacterset: ['Latin'], fallbackWhenBlankResponse: true, fallbackModels: { ...fallback(), emotion: ['gpt4o', 'gpt4om'] },
    }, {}, [choices]), plugin: 'hooks' },
    row('choices-responses', 'submodel', { subModel: 'gpt4o-response-api', genTime: 2 }, {}, [{ status: 200, body: { output_text: 'Low tide.' } }]),
    row('choices-novellist', 'submodel', { subModel: 'novellist_damsel', novellistAPI: 'synthetic-novellist' }, buffered,
        [{ status: 200, body: { data: ['Welcome.」Synthetic User 「Thanks.」'] } }]),
    batch('text', [batchStatus('in_progress'), batchStatus('in_progress'), batchStatus('ended'),
        batchResult({ type: 'succeeded', message: recovered.body })]),
    batch('errored', [batchStatus('in_progress'), batchStatus('ended'),
        batchResult({ type: 'errored', error: { type: 'error', error: { type: 'invalid_request_error', message: 'Bad batch.' } } })]),
    batch('canceled', [batchStatus('in_progress'), batchStatus('ended'), batchResult({ type: 'canceled' })]),
    batch('create-retry', [failure, batchStatus('in_progress'), batchStatus('ended'),
        batchResult({ type: 'succeeded', message: recovered.body })], { requestRetrys: 1 }),
    batch('create-fail', [failure]),
    imageTranslation('kobold', 'auto', { ...kobold, subModel: 'kobold', repetition_penalty: 1, top_a: 0 }, { status: 200, body: { results: [{ text: regions }] } }),
    { ...row('stream-fallback', 'otherAx', { useStreaming: true, fallbackModels: { ...fallback(), otherAx: ['gpt4o', 'gpt4om'] } },
        { useStreaming: true, noMultiGen: true }, [failure, stream(openaiFrame('Low '), openaiFrame('tide.'))]), acceptStream: true },
    { ...row('schema-without-character', 'translate', { ...dynamicSchema, seperateModelsForAxModels: false,
        globalChatVariables: { toggle_tide: 'high' }, jsonSchema: 'interface Reply {\n    {{getglobalvar::toggle_tide}}Tide: string;\n}',
        extractJson: '{{getglobalvar::toggle_tide}}Tide' }, buffered, [dynamicReply]), withoutCharacter: true },
    row('image-reply', 'submodel', drawing, {}, [drawn]),
    { ...row('image-reply-direct', 'submodel', drawing, { blockPlugins: true }, [drawn]), direct: true },
    { ...row('image-reply-not-stored', 'submodel', drawing, {}, [drawn]), storeFailure: 'The storage is full.' },
)

const endpoints = new Set([
    'https://api.tringpt.com//api',
    'https://api.openai.com/v1/chat/completions', 'https://api.openai.com/v1/responses',
    'https://api.anthropic.com/v1/messages', 'https://api.anthropic.com/v1/messages/batches',
    ...['', '/results'].map(path => 'https://api.anthropic.com/v1/messages/batches/' + batchId + path),
    'https://text.novelai.net/ai/generate', 'https://api.openai.com/v1/completions', 'https://api.cohere.com/v1/chat',
    'https://synthetic-ooba.invalid/v1/completions',
    'https://synthetic-kobold.invalid/api/v1/generate', 'https://synthetic-cohere.invalid/v1/chat',
    'https://ollama.com/api/chat', 'https://ollama.com/v1/chat/completions', 'https://ollama.com/v1/responses',
    'https://ollama.com/v1/messages',
    'https://generativelanguage.googleapis.com/v1beta/models/gemini-flash-lite-latest:generateContent?key=synthetic-google',
    'https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?key=synthetic-google',
    'https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?key=synthetic-google&alt=sse',
    'https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash-image:generateContent?key=synthetic-google',
])

function configure(settings: Partial<Database>, context?: Case['context']) {
    const database = normalizeDatabaseDefaults({
        selectedPersona: 0, personas: [{ id: 'selected', name: 'Synthetic User', personaPrompt: '', note: '', icon: '' }],
        characters: [{ type: 'character', chaId: 'synthetic-character', name: 'Synthetic Character', chatPage: 0,
            chats: [{ id: 'synthetic-chat', name: 'Synthetic chat', message: [], ...structuredClone(context?.chat) }],
            customscript: [], triggerscript: structuredClone(context?.triggerscript ?? []), globalLore: [], bias: [] }],
        botPresets: [], plugins: [], modules: [], enabledModules: [], ...structuredClone(defaults), ...structuredClone(settings),
    } as unknown as Database)
    deriveEffectivePersonaMirrors(database)
    setDatabaseLite(database)
    selectedCharID.set(0)
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

it('uses the first Start reply for the submodel schema and extraction path', async () => {
    const ollamaURL = 'http://synthetic-ollama.invalid'
    const forceReplaceUrl = 'https://synthetic-proxy.invalid/fixture/custom'
    configure({
        aiModel: 'ollama-hosted', ollamaURL, ollamaModel: 'synthetic-model', useStreaming: false,
        subModel: 'reverse_proxy', forceReplaceUrl, autofillRequestUrl: false, customProxyRequestModel: 'synthetic-proxy',
        ...structured, jsonSchema: 'interface Reply {\n    {{getvar::first}}: string;\n}', extractJson: '{{getvar::first}}',
    })
    const card = getCurrentCharacter()
    card.lowLevelAccess = true
    card.triggerscript = [{ type: 'start', comment: '', conditions: [], effect: [
        { type: 'runLLM', value: '<|im_start|>system\nBrief<|im_end|><|im_start|>user\nHello<|im_end|>', inputVar: 'first' },
        { type: 'v2RunLLM', model: 'submodel', value: 'first', valueType: 'var', outputVar: 'second', indent: 0 },
    ] }]
    const requests: unknown[] = []
    const network = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url)
        if (url.href === ollamaURL + '/api/chat') return Response.json({ message: { role: 'assistant', content: 'answer' }, done: true })
        if (url.href !== forceReplaceUrl) {
            testNetwork.check(input)
            throw Error('Unexpected Start endpoint')
        }
        const body = typeof init?.body === 'string' ? init.body : new TextDecoder().decode(init?.body as Uint8Array)
        requests.push(JSON.parse(body))
        return Response.json(answer('{"answer":"Sub answer."}').body)
    })
    try {
        const result = await runTrigger(card, 'start', { chat: card.chats[card.chatPage] })
        expect(requests).toEqual([expect.objectContaining({ model: 'synthetic-proxy', response_format: {
            type: 'json_schema', json_schema: { name: 'format', strict: true, schema: {
                $schema: 'https://json-schema.org/draft/2020-12/schema', type: 'object', additionalProperties: false,
                properties: { answer: { type: 'string' } }, required: ['answer'],
            } },
        } })])
        expect(result?.chat.scriptstate).toMatchObject({ $first: 'answer', $second: 'Sub answer.' })
    } finally {
        network.mockRestore()
    }
})

it('renders the schema with what a script has written and gives the script every line of a reply', async () => {
    configure({ subModel: 'novellist_damsel', novellistAPI: 'synthetic-novellist', ...structured,
        seperateModelsForAxModels: true, seperateModels: { ...defaults.seperateModels, otherAx: 'gpt4om' },
        jsonSchema: 'interface Reply {\n    {{getvar::topic}}: string;\n}', extractJson: '{{getvar::topic}}' })
    const card = getCurrentCharacter()
    card.lowLevelAccess = true
    card.triggerscript = [{ type: 'start', comment: '', conditions: [], effect: [{ type: 'triggerlua', code: `onStart = async(function(id)
  setChatVar(id, 'topic', 'tea')
  setChatVar(id, 'answer', axLLM(id, { { role = 'user', content = 'Hi.' } }).result)
  local r = axLLM(id, { { role = 'user', content = 'Hi.' } }, false, { mode = 'submodel' })
  setChatVar(id, 'success', tostring(r.success))
  setChatVar(id, 'lines', r.result[1][1] .. ': ' .. r.result[1][2] .. ', ' .. r.result[2][1] .. ': ' .. r.result[2][2])
end)` }] }]
    const requests: unknown[] = []
    const network = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const asset = luaAssetResponse(input as RequestInfo)
        if (asset) return asset
        if (String(input) === 'https://api.tringpt.com//api') return Response.json({ data: ['Welcome.」Synthetic User 「Thanks.」'] })
        if (String(input) !== 'https://api.openai.com/v1/chat/completions') {
            // The Lua module reads its own file when a fetch of it fails.
            if (!String(input).endsWith('glue.wasm')) testNetwork.check(input)
            throw Error('Unexpected Start endpoint')
        }
        const body = typeof init?.body === 'string' ? init.body : new TextDecoder().decode(init?.body as Uint8Array)
        requests.push(JSON.parse(body))
        return Response.json(answer('{"tea":"Green."}').body)
    })
    try {
        const result = await runTrigger(card, 'start', { chat: card.chats[card.chatPage] })
        expect(requests).toEqual([expect.objectContaining({ response_format: {
            type: 'json_schema', json_schema: { name: 'format', strict: true, schema: expect.objectContaining({ required: ['tea'] }) },
        } })])
        expect(result?.chat.scriptstate).toEqual({
            $topic: 'tea', $answer: 'Green.', $success: 'false', $lines: 'char: 「Welcome.」, user: 「Thanks.」',
        })
    } finally {
        network.mockRestore()
    }
})

/** The native reply to a caller that takes a stream carries the whole text. */
async function wholeReply(reply: Awaited<ReturnType<typeof requestChatData>>) {
    if (reply.type !== 'streaming') return reply
    return { ...reply, result: (await readSingleReply(reply, () => {})).result }
}

/** Every stored image has a random id. */
function named<T>(value: T): T {
    return JSON.parse(images.stored.reduce((text, { key }, index) => text.replaceAll(key, 'image-' + index), JSON.stringify(value)))
}

for (const entry of cases) it('auxiliary request ' + entry.id, async () => {
    configure(entry.settings, entry.context)
    if (entry.withoutCharacter) selectedCharID.set(-1)

    const requests: RequestRecord[] = []
    images.stored = []
    images.failure = entry.storeFailure ?? ''
    const viaPlugin = entry.options.staticModel === 'novellist_damsel' || entry.id === 'direct-schema-selected'
    const caller = new AbortController()
    if (entry.cancel === 'before') caller.abort()
    // A batch waits three seconds before each poll.
    const { setTimeout: wait } = globalThis
    if (entry.settings.claudeBatching) vi.stubGlobal('setTimeout', (run: () => void, ms?: number) => wait(run, ms === 3000 ? 0 : ms))
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = new URL(typeof input === 'string' ? input : input instanceof URL ? input.href : input.url)
        if (!endpoints.has(url.href)) {
            testNetwork.check(input)
            throw Error('Unexpected provider endpoint')
        }
        const body = typeof init?.body === 'string' ? init.body : new TextDecoder().decode(init?.body as Uint8Array)
        const request: RequestRecord = { method: init?.method ?? 'GET', path: url.pathname + url.search, body: body ? JSON.parse(body) : null }
        if (entry.settings.claudeBatching && body) (request.body as { requests: { custom_id: string }[] }).requests[0].custom_id = 'synthetic'
        if (entry.id.startsWith('profile-') || entry.id === 'risu-access-not-offered' || entry.options.staticModel === 'novellist_damsel' || entry.id === 'choices-novellist') {
            const headers = new Headers(init?.headers)
            headers.delete('user-agent') // The Ollama SDK adds platform and version information.
            request.url = url.href
            request.headers = Object.fromEntries(headers.entries())
        }
        requests.push(request)
        const reply = entry.replies[requests.length - 1]
        if (!reply) throw Error('Unexpected extra request')
        if (entry.cancel === 'during') {
            caller.abort()
            if (init?.signal?.aborted) throw new DOMException('This operation was aborted', 'AbortError')
        }
        if (reply.frames) return new Response(reply.frames.map(frame => `data: ${JSON.stringify(frame)}\n\n`).join(''),
            { status: reply.status, headers: { 'Content-Type': 'text/event-stream' } })
        if (reply.text != null) return new Response(reply.text, { status: reply.status })
        return Response.json(reply.body, { status: reply.status })
    })
    const blockedProvider = entry.direct && !viaPlugin && !entry.plugin
    try {
        if (blockedProvider) {
            customV3ProviderMetaStore.push({ ...getModelInfo('custom'), id: pluginModel, internalID: pluginModel })
            pluginV2.providers.set(provider, async () => ({ success: true, content: 'Plugin reply' }))
        }
        const pluginTape = entry.plugin && await recordSubrequestPlugin(entry.plugin, entry.id === 'pp3-submodel-custom')
        const currentChar = entry.id === 'suggestion' || entry.id === 'image-prompt' ? getCurrentCharacter() : undefined
        const request = entry.direct ? requestChatDataMain : requestChatData
        const { expectedModel: _expectedModel, ...options } = structuredClone(entry.options)
        const messages = structuredClone(entry.messages)
        // Two definitions show how a request offers them.
        const tools = entry.risuAccess && (await new RisuAccessClient().getToolList())
            .filter(tool => ['risu-get-character-info', lookup.name].includes(tool.name))
        const toolCalls: { name: string; arguments: unknown; result: unknown }[] = []
        const { callTool } = RisuAccessClient.prototype
        vi.spyOn(RisuAccessClient.prototype, 'callTool').mockImplementation(async function (this: RisuAccessClient, name, args, dispatch) {
            const call = { name, arguments: structuredClone(args) }
            const result = await callTool.call(this, name, args, dispatch)
            toolCalls.push({ ...call, result })
            return result
        })
        alertStore.set({ type: 'none', msg: '' })
        const pending = viaPlugin
            ? (await loadSyntheticPlugin()).runLLMModel({ mode: entry.mode, messages, staticModel: options.staticModel })
            : request({ currentChar, formated: messages, extractJson: entry.extractJson, ...options,
                ...(entry.withoutTools && { tools: [] }), ...(tools && { tools }) }, entry.mode, caller.signal)
        const outcome = await pending.then(async result => ({ result: await wholeReply(result) })).catch((error: Error) => ({ thrown: error.message }))
        expect(requests).toHaveLength(entry.replies.length)
        if (entry.id === 'schema-selected' || entry.id === 'direct-schema-selected') {
            expect(requests[0].body).toMatchObject({
                messages: [{ content: entry.direct ? 'The tide rose.' : 'The tide rose. high0' }],
                response_format: { json_schema: { schema: { required: ['highTide'], properties: { highTide: { type: 'string' } } } } },
            })
            expect(outcome).toEqual({ result: { type: 'success', result: 'Full tide.' } })
        }
        if (entry.id === 'trigger-retry-reset') {
            expect(requests.map(request => request.body)).toMatchObject([
                { model: 'gpt-4o', messages: [{ content: '{hello}! high0' }] },
                { model: 'gpt-4o', messages: [{ content: '{hello}! high0' }] },
                { model: 'gpt-4.1-nano', messages: [{ content: '{hello}! high0' }] },
            ])
            expect(outcome).toEqual({ result: { type: 'success', result: 'Recovered!', model: 'gpt41-nano' } })
        }
        const rejection = { type: 'fail', result: language.bannedCharacterset('Hangul') }
        if (entry.id === 'banned-script' || entry.id === 'profile-echo-banned') expect(outcome).toEqual({ result: rejection })
        if (entry.id === 'banned-accepted') {
            expect(requests.map(request => request.body)).toMatchObject(Array(2).fill({ messages: [{ content: 'The tide rose. high0' }] }))
            expect(outcome).toMatchObject({ result: { type: 'success', result: 'Hello' } })
        }
        if (entry.id === 'banned-exhausted') {
            expect(requests.map(request => request.body)).toMatchObject(['gpt-4o', 'gpt-4o', 'gpt-4.1-nano', 'gpt-4.1-nano']
                .map(model => ({ model, messages: [{ content: 'The tide rose.! high0' }] })))
            expect(outcome).toEqual({ result: rejection })
        }
        if (entry.id === 'profile-cloud-banned') expect(outcome).toEqual({ result: { ...rejection, model: 'ollama-cloud' } })
        if (entry.id === 'banned-plugin-model') {
            expect(outcome).toEqual({ result: { type: 'fail', result: language.bannedCharacterset('Latin'), model: 'pluginmodel:::synthetic' } })
        }
        if (entry.id === 'request-listener') expect(requests[0].body).toMatchObject({ messages: [{ content: 'The tide rose.' }] })
        if (entry.id === 'image-translation-auto') {
            expect(requests[0].body).toMatchObject({
                messages: [{ content: [{ image_url: { url: png, detail: 'high' } }, { text: 'Translate into French.' }] }],
                response_format: { json_schema: { schema: JSON.parse(entry.options.schema!) } },
            })
        }
        if (entry.id === 'image-translation-manual') {
            expect(requests[0].body).toMatchObject({
                contents: [{ parts: [{ text: 'Translate into French.' }, { inlineData: { mimeType: 'image/png', data: png.split(',')[1] } }] }],
                generation_config: { response_schema: { properties: { translation: { type: 'string' } } } },
            })
            expect(outcome).toEqual({ result: { type: 'success', result: JSON.stringify(translated) } })
        }
        if (entry.id === 'image-translation-claude') {
            expect(requests[0].body).toMatchObject({ messages: [{ content: [
                { type: 'image', source: { type: 'base64', media_type: 'image/png', data: png.split(',')[1] } },
                { type: 'text', text: 'Translate into French.' },
            ] }] })
        }
        if (entry.id === 'image-translation-auto' || entry.id === 'image-translation-claude') {
            expect(outcome).toEqual({ result: { type: 'success', result: regions } })
        }
        if (entry.id === 'direct-multigen-chat') {
            expect(requests[0].body).toMatchObject({
                model: 'gpt-4o', n: 2, stream: false,
                response_format: {
                    type: 'json_schema',
                    json_schema: { name: 'format', strict: true, schema: JSON.parse(structured.jsonSchema) },
                },
            })
            expect(outcome).toEqual({ result: { type: 'multiline', result: [['char', ''], ['char', 'Second choice']], finishReasons: [undefined, undefined] } })
        }
        if (entry.id === 'suggestion') expect(outcome).toMatchObject({ result: { type: 'success', finishReason: 'stop' } })
        if (entry.id === 'direct-finish-reason') expect(outcome).toMatchObject({ result: { type: 'success', finishReason: 'length' } })
        if (entry.id === 'direct-multigen-reasons') expect(outcome).toMatchObject({ result: { finishReasons: [undefined, 'stop'] } })
        if (entry.id === 'direct-novellist') {
            expect(requests[0].body).toMatchObject({ model: 'damsel', text: expect.stringContaining('Synthetic Character 「Hello.」\n\nSynthetic User 「The tide rose.」') })
            expect(outcome).toEqual({ result: { type: 'multiline', result: [['char', '「Welcome.」'], ['user', '「Thanks.」']] } })
        }
        if (entry.id === 'direct-novellist-error') expect(outcome).toEqual({ result: { type: 'fail', result: 'Invalid api key' } })
        if (entry.id === 'direct-novellist-401') expect(outcome).toEqual({ result: { type: 'fail', result: { error: 'Invalid token' } } })
        if (entry.plugin === 'throw') expect(outcome).toEqual({ thrown: 'Synthetic before failure' })
        if (entry.plugin === 'provider' && entry.id !== 'banned-plugin-model') {
            expect(outcome).toMatchObject({ result: { type: 'success', result: entry.direct ? 'Synthetic summary A.' : 'Synthetic summary A.!' } })
        }
        if (entry.id === 'stream-subtitle') {
            expect(requests[0].body).toMatchObject({ contents: [{ parts: [{ text: 'Transcribe.' },
                { inlineData: { mimeType: 'video/mp4', data: 'AAAA' } }, { inlineData: { mimeType: 'audio/mp3', data: 'AAEC' } }] }] })
            expect(outcome).toMatchObject({ result: { type: 'streaming', result: '[00:00] Low tide' } })
        }
        if (entry.id === 'stream-script') expect(outcome).toMatchObject({ result: { type: 'streaming', result: 'Low tide.' } })
        if (entry.withoutTools) expect(requests[0].body).not.toHaveProperty('tools')
        const { type: alertType, msg: alert } = get(alertStore)
        if (entry.id === 'tools-responses-search') expect(requests[0].body).toMatchObject({ tools: [{ type: 'web_search_preview' }] })
        if (entry.id.startsWith('tools-declared-')) for (const { body } of requests) expect(body).toHaveProperty('tools')
        if (entry.id === 'risu-access-not-offered') expect(requests[0].body).not.toHaveProperty('tools')
        else if (entry.risuAccess) {
            // Another attempt starts over and calls the tool again.
            expect(toolCalls).toEqual(Array(entry.id.startsWith('risu-access-chat-banned') ? 2 : 1).fill({ name: lookup.name, arguments: lookup.input, result: [
                { type: 'text', text: expect.stringContaining('Synthetic Character') },
            ] }))
            expect(outcome).toMatchObject({ result: { type: 'success' } })
        }
        if (entry.id === 'risu-access-chat-follow-up-fails') {
            expect(alertType).toBe('error')
            expect(alert).toBe('Failed to fetch model response after tool execution')
        }
        if (entry.id.startsWith('gemini-image-output')) expect(JSON.stringify(requests[0].body)).not.toContain('responseModalities')
        if (entry.id === 'pp3-submodel-retry') expect(requests[1].body).toMatchObject({ synthetic: true })
        if (entry.id === 'choices-chat' || entry.id === 'choices-unchanged') {
            expect(outcome).toMatchObject({ result: { type: 'multiline', result: [['char', 'First tide.'], ['char', 'Second tide.']] } })
        }
        if (entry.id === 'claude-batch-text' || entry.id === 'claude-batch-create-retry') expect(outcome).toMatchObject({ result: { type: 'streaming', result: 'Recovered' } })
        if (entry.id.startsWith('image-reply')) expect(images.stored).toEqual([{ key: expect.any(String), data: png.split(',')[1] }])
        const captured = { ...entry, requests, ...named(outcome), ...(images.stored.length && { images: images.stored.map(named) }), ...(pluginTape && { pluginTape }),
            ...(tools && { tools, toolCalls, ...(alertType === 'error' && { alert }) }) }
        if (write) captures.push(captured)
        else expect(captured).toEqual(expected.cases.find((item: Case) => item.id === entry.id))
    } finally {
        if (blockedProvider) {
            customV3ProviderMetaStore.pop()
            pluginV2.providers.delete(provider)
        }
        if (entry.plugin || viaPlugin) await unloadSyntheticPlugin()
        vi.stubGlobal('setTimeout', wait)
        vi.restoreAllMocks()
    }
})

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    if (write) {
        expect(captures).toHaveLength(cases.length)
        writeFileSync(fixturePath, JSON.stringify({ defaults, cases: captures }, null, 2) + '\n')
    } else {
        expect(expected.defaults).toEqual(defaults)
        expect(expected.cases.map((item: Case) => item.id)).toEqual(cases.map(entry => entry.id))
    }
})
