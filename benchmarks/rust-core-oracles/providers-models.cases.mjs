// Writes the case files the model lookup oracle (providers-models.oracle.test.ts) reads: the records `getModelInfo` answers
// for the starting list, the live registry and an id no list holds, and the requests those models send, under
// tests/fixtures/rust-core/providers/models. The cases are deterministic and use synthetic values only.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/providers/models')
mkdirSync(out, { recursive: true })

const sys = text => ({ role: 'system', content: text })
const user = text => ({ role: 'user', content: text })
const bot = text => ({ role: 'assistant', content: text })
const messages = [sys('You are a narrator.'), user('Open the door.'), bot('The door creaks open.'), sys('Stay brief.'), user('Walk in.')]

// The model lists the providers answer. An id the starting list holds is skipped, as is a model without chat support.
const registry = {
    google: [
        { name: 'models/gemini-9-synthetic', displayName: 'Gemini 9 Synthetic', supportedGenerationMethods: ['generateContent'] },
        { name: 'models/gemini-9-unnamed', supportedGenerationMethods: ['generateContent', 'countTokens'] },
        { name: 'models/gemini-2.5-pro', displayName: 'Listed', supportedGenerationMethods: ['generateContent'] },
        { name: 'models/embedding-9', displayName: 'Embedding', supportedGenerationMethods: ['embedContent'] },
    ],
    anthropic: [
        { id: 'claude-synthetic-9-20300101', display_name: 'Claude Synthetic 9' },
        { id: 'claude-synthetic-unnamed' },
    ],
    openai: [{ id: 'gpt-9-synthetic' }, { id: 'gpt-4o' }, { id: 'o9-synthetic' }],
}

const customModel = (extra = {}) => ({ id: 'xcustom:::one', name: 'One', internalId: 'my-model', url: 'https://custom.example.test/v1/chat/completions',
    key: 'sk-synthetic-custom', params: '', format: 0, tokenizer: 0, flags: [], ...extra })

const baseDb = {
    usePlainFetch: true,
    openAIKey: 'sk-synthetic-openai',
    claudeAPIKey: 'sk-synthetic-claude',
    google: { accessToken: 'synthetic-google', projectId: '' },
    maxResponse: 300,
    temperature: 80,
    top_k: 40,
    repetition_penalty: 1.1,
    min_p: 0.05,
    top_a: 0.2,
    top_p: 0.9,
    frequencyPenalty: 20,
    PresensePenalty: 30,
    thinkingTokens: 1024,
    thinkingType: 'budget',
    adaptiveThinkingEffort: 'high',
    reasoningEffort: 1,
    verbosity: 1,
    seperateParametersEnabled: false,
    seperateParametersByModel: false,
    applyAdditionalParamsToAll: false,
    additionalParams: [],
    systemContentReplacement: '',
    systemRoleReplacement: 'user',
    generationSeed: -1,
    newOAIHandle: true,
    gptVisionQuality: 'low',
    autofillRequestUrl: true,
    enableCustomFlags: false,
    customFlags: [],
    openAIFlexProcessing: false,
    localNetworkMode: false,
    genTime: 1,
}

const gpt = 'gpt-9-synthetic'
const google = 'dynamic_google_gemini-9-synthetic'
const claude = 'dynamic_anthropic_claude-synthetic-9-20300101'

const records = [
    { id: 'starting-list', starting: true },
    { id: 'live-registry', live: true },
    { id: 'live-custom-flags', live: true, db: { enableCustomFlags: true, customFlags: [8, 6] } },
    ...[
        ['empty', ''], ['removed', 'gpt-0-removed'], ['old-response-api', 'instructgpt35-response-api'], ['unregistered-google', google],
        ['removed-plugin', 'pluginmodel:::Synthetic'], ['removed-custom', 'xcustom:::gone'], ['webllm', 'hf:::Synthetic/model'],
        ['horde', 'horde:::synthetic'], ['not-ascii', 'モデル'],
    ].map(([id, model]) => ({ id: `lookup-${id}`, model })),
    { id: 'lookup-custom-flags-skip-an-unlisted-id', model: 'gpt-0-removed', db: { enableCustomFlags: true, customFlags: [8, 6] } },
]

const requests = []
const request = (id, model, extra = {}) => requests.push({ id, model, ...extra })
request('live-openai', gpt)
request('live-openai-stream', gpt, { stream: true })
request('live-openai-multi-gen-flex-seed', gpt, { db: { genTime: 3, openAIFlexProcessing: true, generationSeed: 7 } })
request('live-openai-custom-flags', gpt, { db: { enableCustomFlags: true, customFlags: [8] } })
request('live-openai-additional-parameters', gpt, { db: { applyAdditionalParamsToAll: true, additionalParams: [['top_logprobs', '2']] } })
request('live-openai-separate-parameters', gpt, { db: { seperateParametersEnabled: true, seperateParametersByModel: true,
    seperateParameters: { memory: {}, emotion: {}, translate: {}, otherAx: {}, overrides: { [gpt]: { temperature: 11, top_p: 0.4 } } } } })
request('live-responses', `${gpt}-response-api`)
request('live-responses-stream', `${gpt}-response-api`, { stream: true, db: { genTime: 3, applyAdditionalParamsToAll: true, additionalParams: [['top_logprobs', '2']] } })
request('live-anthropic', claude)
request('live-anthropic-adaptive-stream', claude, { stream: true, db: { thinkingType: 'adaptive' } })
request('live-anthropic-custom-flags', claude, { db: { enableCustomFlags: true, customFlags: [7, 8] } })
request('live-google', google)
request('live-google-stream', google, { stream: true })
request('live-google-unnamed-additional-parameters', 'dynamic_google_gemini-9-unnamed', { db: { applyAdditionalParamsToAll: true, additionalParams: [['cachedContent', 'synthetic']] } })
request('unlisted', 'gpt-0-removed')
request('unlisted-stream-multi-gen', 'gpt-0-removed', { stream: true, db: { genTime: 2, openAIFlexProcessing: true } })
request('unlisted-custom-flags', 'old-model', { db: { enableCustomFlags: true, customFlags: [14, 6] } })
request('unlisted-google-prefix', 'dynamic_google_gemini-8-gone')
request('unlisted-plugin', 'pluginmodel:::Synthetic')
request('unlisted-not-ascii', 'モデル')
request('empty-id', '', { mainModel: '' })
request('removed-custom', 'xcustom:::gone', { db: { applyAdditionalParamsToAll: true, additionalParams: [['top_logprobs', '2']] } })
request('stored-custom', 'xcustom:::one', { db: { customModels: [customModel()] } })
request('unlisted-main-model', 'gpt4o', { mainModel: 'old-model' })
request('live-main-model', 'gpt4o', { mainModel: gpt })

const write = (name, extra, cases) => writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, ...extra, cases }, null, 2) + '\n')
write('records', { registry, baseDb }, records)
write('requests', { registry, baseDb, messages }, requests)
console.log(`records ${records.length}, requests ${requests.length}`)
