// Writes the synthetic Anthropic Send fixture inputs.
import { mkdirSync, writeFileSync } from 'node:fs'
import { batchReply } from '../../tests/native/anthropicFixture.mjs'

const output = new URL('../../tests/fixtures/rust-core/native-generation/anthropic/', import.meta.url)
mkdirSync(output, { recursive: true })

const user = (data, chatId) => ({ role: 'user', data, chatId })
const assistant = (data, chatId) => ({ role: 'char', data, chatId })
const base = {
    root: {
        formatversion: 3,
        botPresetsId: 0,
        selectedPersona: 0,
        personas: [{ id: 'persona-a', name: 'Synthetic user', personaPrompt: 'Synthetic persona.', note: '', icon: '' }],
        aiModel: 'inactive-root-model',
        plugins: [], modules: [], enabledModules: [], loadouts: [],
    },
    preset: {
        id: 'preset-a', name: 'Synthetic preset', aiModel: 'claude-sonnet-4-6',
        mainPrompt: 'Synthetic main.', jailbreak: '', globalNote: '',
        maxContext: 4000, maxResponse: 1000, temperature: 100, top_p: 1, top_k: 0,
        thinkingTokens: null, thinkingType: 'budget', adaptiveThinkingEffort: 'high',
        promptTemplate: null, promptPreprocess: false,
        formatingOrder: ['main', 'description', 'personaPrompt', 'chats', 'lastChat', 'jailbreak', 'lorebook', 'globalNote', 'authorNote'],
    },
    character: {
        type: 'character', chaId: 'character', name: 'Synthetic character', chatPage: 0, desc: 'Synthetic description.',
        firstMessage: 'Synthetic greeting.', bias: [], globalLore: [], customscript: [], triggerscript: [],
    },
    conversation: { id: 'conversation', name: 'Synthetic conversation', note: '', fmIndex: -1, localLore: [], scriptstate: {} },
    messages: [user('First question.', 'message-a'), assistant('First answer.', 'message-b'), user('Second question.', 'message-c')],
}

const plain = (text) => ({ type: 'plain', type2: 'normal', role: 'system', text })
const chat = { type: 'chat', rangeStart: 0, rangeEnd: 'end' }
const cacheTemplate = [plain('Synthetic cache prompt.'), chat]
const cacheCardTemplate = [...cacheTemplate, { type: 'cache', role: 'user', depth: 1, name: 'Cache' }]
const proxy = { aiModel: 'reverse_proxy', customAPIFormat: 2, customProxyRequestModel: 'synthetic-proxy-claude' }

// Stored tool call markers: two in one row beside text, a text and an image result, a part of another type, a string
// and an object arg, an unknown id, an id only the object prototype has, a record without a response, and a marker
// whose inner text starts with another open tag.
const marker = (id, name) => `<tool_call>${id}${name}</tool_call>`
const toolCalls = {
    call_text: { call: { id: 'call_text', name: 'synthetic_lookup', arg: '{"query":"cats"}' },
        response: [{ type: 'text', text: 'Synthetic fact.' }, { type: 'text', text: 'Second line 한글.' }] },
    stored_image: { call: { id: 'call_image', name: 'synthetic_picture', arg: { query: 'picture', size: 2 } },
        response: [{ type: 'image', mimeType: 'image/png', data: 'c3ludGhldGlj' }, { type: 'text', text: 'Image caption.' },
            { type: 'resource', uri: 'synthetic://resource' }] },
    call_no_response: { call: { id: 'call_no_response', name: 'synthetic_lookup', arg: {} } },
}
const toolRows = [
    user('Find facts.', 'message-a'),
    assistant(`Before.${marker('call_text', 'synthetic_lookup')}\n\nMiddle.${marker('stored_image', 'synthetic_picture')}\n\nAfter.`, 'message-b'),
    user('Second question.', 'message-c'),
    assistant(marker('call_missing', 'synthetic_lookup') + marker('constructor', 'synthetic_lookup')
        + marker('call_no_response', 'synthetic_lookup') + '\n\nUnknown marker text.', 'message-d'),
    user('Third question.', 'message-e'),
    assistant(`<tool_call>${marker('call_text', 'synthetic_lookup')}Quirk text.`, 'message-f'),
    user('Last question.', 'message-g'),
]
const toolHistory = { conversation: { toolCalls }, messages: toolRows }

const send = [
    { id: 'default-sonnet', shippedPreset: true },
    { id: 'synthetic-sonnet', preset: { bias: [['{{char}}', 1.5]] }, character: { bias: [['synthetic', -2]] } },
    { id: 'missing-key', credential: 'missing' },
    { id: 'empty-key', credential: 'empty' },
    { id: 'null-key', credential: 'null' },
    { id: 'reverse-proxy-autofill', preset: { ...proxy, forceReplaceUrl: '{origin}/fixture/v1' }, expectPath: '/fixture/v1/messages' },
    { id: 'reverse-proxy-no-autofill', preset: { ...proxy, forceReplaceUrl: '{origin}/fixture/custom' },
        root: { autofillRequestUrl: false }, expectPath: '/fixture/custom' },
    { id: 'adaptive-opus', preset: { aiModel: 'claude-opus-4-7' } },
    { id: 'budget-thinking', preset: { maxContext: 8192, maxResponse: 4096, thinkingTokens: 2048 } },
    { id: 'thinking-history', followUp: 'Please continue the synthetic explanation.', replies: [{
        kind: 'json', body: { content: [
            { type: 'thinking', thinking: 'Synthetic thought.' },
            { type: 'redacted_thinking', data: 'synthetic-opaque-block' },
            { type: 'text', text: 'Synthetic reply.' },
        ] },
    }] },
    { id: 'cache-card', preset: { promptTemplate: cacheCardTemplate } },
    { id: 'cache-card-one-hour', root: { claude1HourCaching: true }, preset: { promptTemplate: cacheCardTemplate } },
    { id: 'automatic-cache', root: { automaticCachePoint: true }, preset: { promptTemplate: cacheTemplate } },
    { id: 'automatic-cache-one-hour', root: { automaticCachePoint: true, claude1HourCaching: true }, preset: { promptTemplate: cacheTemplate } },
    { id: 'model-metadata', preset: { promptTemplate: [
        plain('Prefill={{prefill_supported}} Model={{metadata::modelname}} Format={{metadata::modelformat}}.'), chat,
    ] } },
    { id: 'claude-token-budget', preset: { maxResponse: 64, maxContext: 310 },
        history: { oldQuestion: '오래된 질문입니다. ', oldReply: '오래된 대답입니다. ', repetitions: 18 } },
    { id: 'schema-and-blank-fallback', preset: { jsonSchemaEnabled: true, fallbackWhenBlankResponse: true } },
    { id: 'adaptive-redacted-thinking', preset: { aiModel: 'claude-opus-4-7' },
        followUp: 'Please continue the synthetic explanation.', replies: [{
            kind: 'json', body: { content: [
                { type: 'thinking', thinking: 'Synthetic first thought.' },
                { type: 'redacted_thinking', data: 'synthetic-opaque-block' },
                { type: 'text', text: 'Synthetic visible reply.' },
                { type: 'thinking', thinking: 'Synthetic late thought.' },
                { type: 'text', text: ' Synthetic ending.' },
            ] },
        }] },
    { id: 'legacy-claude-2-1', preset: { aiModel: 'claude-2.1', promptTemplate: [
        plain('Prefill={{prefill_supported}} Model={{metadata::modelname}} Format={{metadata::modelformat}}.'), chat,
    ] } },
    { id: 'direct-additional-params', root: { applyAdditionalParamsToAll: true, additionalParams: [
        ['header::x-synthetic-trace', 'synthetic-trace-value'], ['metadata', 'json::{"user_id":"synthetic-user"}'],
    ] } },
    { id: 'custom-thinking', preset: { ...proxy, forceReplaceUrl: '{origin}/fixture/custom' },
        root: { autofillRequestUrl: false, additionalParams: [['thinking.type', 'adaptive']] }, expectPath: '/fixture/custom',
        replies: [{ kind: 'json', body: { content: [
            { type: 'thinking', thinking: 'Synthetic proxy thought.' },
            { type: 'text', text: 'Synthetic proxy reply.' },
        ] } }] },
    { id: 'stored-tool-calls', ...toolHistory },
    { id: 'stored-tool-calls-reverse-proxy', preset: { ...proxy, forceReplaceUrl: '{origin}/fixture/v1' },
        expectPath: '/fixture/v1/messages', ...toolHistory },
]

const overloaded = { kind: 'json', status: 529, body: { type: 'error', error: { type: 'overloaded_error', message: 'Synthetic overload.' } } }
const owner = [
    { id: 'http-400', root: { requestRetrys: 0 }, replies: [{
        kind: 'json', status: 400, body: { type: 'error', error: { type: 'invalid_request_error', message: 'Synthetic invalid request.' } },
    }] },
    ...[
        ['zero', 0, false, 1], ['zero-half', 0, true, 1], ['default', 2, false, 3], ['half', 2, true, 5],
    ].map(([label, requestRetrys, antiServerOverloads, attempts]) => ({
        id: 'overload-' + label, root: { requestRetrys, antiServerOverloads }, replies: [overloaded],
        repeatReply: true, attempts, overload: true,
    })),
    { id: 'http-500-non-json', root: { requestRetrys: 0 }, replies: [{ kind: 'text', status: 500, body: 'Synthetic non-JSON failure.' }] },
    { id: 'http-500-non-json-plain-fetch', root: { requestRetrys: 0, usePlainFetch: true }, replies: [{ kind: 'text', status: 500, body: 'Synthetic non-JSON failure.' }] },
    { id: 'empty-content', root: { requestRetrys: 0 }, replies: [{ kind: 'json', body: { content: [] } }] },
    { id: 'stop-while-response-held', action: 'stop-held', root: { requestRetrys: 0 } },
]

// Ollama Cloud in `ollamaRequestFormat` 2 (Anthropic Messages) and 0 (OpenAI-compatible chat), sent to ollama.com.
const cloudPreset = { aiModel: 'ollama-cloud' }
const cloudRoot = { ollamaCloudModel: 'synthetic-cloud:latest', ollamaCloudModelName: 'Synthetic Cloud', ollamaModel: 'synthetic-local:latest', ollamaModelName: '' }
// `requestOpenAI` throws on a record without a response and on an id only the object prototype has, so the chat
// history leaves those two markers out.
const { call_no_response: _, ...chatToolCalls } = toolCalls
const chatToolHistory = { conversation: { toolCalls: chatToolCalls }, messages: toolRows.map(row => row.chatId === 'message-d'
    ? assistant(marker('call_missing', 'synthetic_lookup') + '\n\nUnknown marker text.', 'message-d') : row) }
const cloud = [
    { id: 'cloud-messages', preset: cloudPreset, root: { ...cloudRoot, ollamaRequestFormat: 2 } },
    { id: 'cloud-chat', preset: cloudPreset, root: { ...cloudRoot, ollamaModelName: 'Synthetic Local', ollamaRequestFormat: 0 },
        expectPath: '/v1/chat/completions', replies: [{ kind: 'json', body: { choices: [{ message: { role: 'assistant', content: 'Synthetic reply.' } }] } }] },
    // Both keys empty: native sends this request for an empty Ollama key even when the Claude key is set.
    { id: 'cloud-messages-empty-keys', preset: cloudPreset, credential: 'empty', ollamaKey: 'empty', root: { ...cloudRoot, ollamaRequestFormat: 2 } },
    { id: 'cloud-chat-empty-keys', preset: cloudPreset, credential: 'empty', ollamaKey: 'empty', root: { ...cloudRoot, ollamaRequestFormat: 0 },
        expectPath: '/v1/chat/completions', replies: [{ kind: 'json', body: { choices: [{ message: { role: 'assistant', content: 'Synthetic reply.' } }] } }] },
    // Stored tool call markers replay in both formats as they do on the direct routes.
    { id: 'cloud-messages-stored-tool-calls', preset: cloudPreset, root: { ...cloudRoot, ollamaRequestFormat: 2 }, ...toolHistory },
    { id: 'cloud-chat-stored-tool-calls', preset: cloudPreset, root: { ...cloudRoot, ollamaRequestFormat: 0 }, ...chatToolHistory,
        expectPath: '/v1/chat/completions', replies: [{ kind: 'json', body: { choices: [{ message: { role: 'assistant', content: 'Synthetic reply.' } }] } }] },
]

const bedrockUs = 'anthropic.claude-opus-4-1-20250805-v1:0'
const bedrockGlobal = 'anthropic.claude-sonnet-4-5-20250929-v1:0'
const bedrock = [
    { id: 'bedrock-us' },
    { id: 'bedrock-global-thinking', preset: { aiModel: bedrockGlobal, maxContext: 8192, maxResponse: 4096,
        thinkingTokens: 2048, temperature: 45, top_k: 20, top_p: 0.75 },
        root: { useStreaming: true, claudeRetrivalCaching: true },
        replies: [{ kind: 'json', body: { content: [
            { type: 'thinking', thinking: 'Synthetic thought.' }, { type: 'text', text: 'Synthetic reply.' },
        ] } }] },
    { id: 'bedrock-non-ok', failure: true, root: { requestRetrys: 1, antiServerOverloads: true },
        replies: [overloaded], attempts: 2, repeatReply: true },
    { id: 'bedrock-error', failure: true, replies: [{ kind: 'json', body: { error: { message: 'Synthetic failure.' } } }] },
    { id: 'bedrock-empty', failure: true, replies: [{ kind: 'json', body: { content: [] } }] },
    { id: 'bedrock-invalid-key', failure: true, credential: 'invalid', attempts: 0 },
].map(entry => ({
    ...entry, nowMs: 1767225600000, preset: entry.preset ?? { aiModel: bedrockUs },
    root: { requestRetrys: 0, ...entry.root },
    expectPath: '/model/' + (entry.preset ? 'global.' + bedrockGlobal : 'us.' + bedrockUs) + '/invoke',
}))

// Retrieval caching: the Send, then the observer's 20-second ticks driven past its five keep-alive requests.
const keepalive = [
    { id: 'retrieval-caching', root: { claudeRetrivalCaching: true }, keepAliveTicks: 100 },
    { id: 'retrieval-caching-proxy', root: { claudeRetrivalCaching: true }, preset: { ...proxy, forceReplaceUrl: '{origin}/fixture/v1' },
        expectPath: '/fixture/v1/messages', keepAliveTicks: 15 },
    // Ollama Cloud in the Messages format registers its request with the same observer.
    { id: 'retrieval-caching-cloud', preset: cloudPreset, root: { ...cloudRoot, ollamaRequestFormat: 2, claudeRetrivalCaching: true },
        keepAliveTicks: 15 },
]

const created = batchReply('create', { id: 'msgbatch_fixture' })
const pending = batchReply('poll', { processing_status: 'in_progress' })
const ended = batchReply('poll', { processing_status: 'ended' })
const result = (type, fields = {}) => batchReply('results', JSON.stringify({ result: { type, ...fields } }) + '\n')
const succeeded = result('succeeded', { message: { content: [
    { type: 'thinking', thinking: 'Synthetic thought.' }, { type: 'text', text: 'Synthetic reply.' },
] } })
const rejected = batchReply('create', 'Synthetic create failure.', 400)
const noId = batchReply('create', { type: 'message_batch' })
const batch = [
    { id: 'batch-succeeded', replies: [created, pending, pending, ended, { ...succeeded, body: 'malformed\n\n' + succeeded.body }] },
    { id: 'batch-proxy', preset: { ...proxy, forceReplaceUrl: '{origin}/fixture/v1' }, root: { useStreaming: true },
        replies: [created, ended, succeeded].map(reply => ({ ...reply, path: '/fixture' + reply.path })) },
    { id: 'batch-errored', replies: [created, ended, result('errored', {
        error: { error: { type: 'invalid_request_error', message: 'Synthetic batch error.' } },
    })] },
    { id: 'batch-canceled', replies: [created, ended, result('canceled')] },
    { id: 'batch-expired', replies: [created, ended, result('expired')] },
    { id: 'batch-malformed', replies: [created, ended, batchReply('results', 'malformed\n'), ended, succeeded] },
    { id: 'batch-create-http', replies: [rejected, rejected] },
    { id: 'batch-create-no-id', replies: [noId, noId] },
    { id: 'batch-poll-http', replies: [created, batchReply('poll', 'Synthetic poll failure.', 500)] },
    { id: 'batch-results-http', replies: [created, ended, batchReply('results', 'Synthetic results failure.', 500)] },
    { id: 'batch-stop', replies: [created, pending, batchReply('cancel', { processing_status: 'canceling' }), pending] },
    { id: 'batch-timeout', replies: [created] },
].map(entry => ({
    ...entry, nowMs: 1767225600000, root: { claudeBatching: true, requestRetrys: 1, ...entry.root },
}))

for (const [name, cases] of [['send', send], ['owner-response', owner], ['keepalive', keepalive], ['cloud-send', cloud], ['bedrock-send', bedrock], ['batch-send', batch]]) {
    if (process.argv[2] && process.argv[2] !== name) continue
    writeFileSync(new URL(name + '.cases.json', output), JSON.stringify({ schema: 1, base, cases }, null, 2) + '\n')
}
