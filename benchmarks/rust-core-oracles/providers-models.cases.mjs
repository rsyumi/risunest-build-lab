// Writes the case files the model lookup oracle (providers-models.oracle.test.ts) reads: the records `getModelInfo` answers
// for the starting list, the live registry and an id no list holds, the requests those models send, and the requests of a
// custom model in each format its editor offers, under tests/fixtures/rust-core/providers/models. The cases are deterministic and use synthetic values only.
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

// The variants of GPT-5.6 in both formats, and the flag of a custom Kimi K3 model.
for (const id of ['gpt-5.6', 'gpt-5.6-sol', 'gpt-5.6-terra', 'gpt-5.6-luna']) {
    request(`listed-${id}`, id, { db: { reasoningEffort: 4 } })
    request(`listed-${id}-responses`, `${id}-response-api`, { db: { reasoningEffort: 4 } })
}
request('stored-custom-kimi-k3', 'xcustom:::one', { db: { customModels: [customModel({ flags: [8, 28] })] } })
request('listed-custom-flag-kimi-k3', 'gpt-5.6', { db: { enableCustomFlags: true, customFlags: [8, 28] } })

// A custom model in every format its editor offers besides the OpenAI-compatible ones. `sends` also records the request
// itself, which the preview of some formats does not show.
const customs = []
const custom = (id, format, record = {}, extra = {}) => customs.push({ id, model: 'xcustom:::one', customModels: [customModel({ format,
    url: 'https://custom.example.test/synthetic/generate', ...record })], ...extra })
const textSettings = {
    username: 'Mina',
    novelai: { token: 'sk-synthetic-novelai', model: '' },
    NAIsettings: { topK: 12, topP: 0.85, topA: 0.1, tailFreeSampling: 0.915, repetitionPenalty: 2.8, repetitionPenaltyRange: 2048,
        repetitionPenaltySlope: 0.02, repostitionPenaltyPresence: 0, seperator: '', frequencyPenalty: 0.03, presencePenalty: 0, typicalp: 1,
        starter: '', cfg_scale: 1, mirostat_tau: 0, mirostat_lr: 1 },
    NAIadventure: false,
    NAIappendName: true,
    novellistAPI: 'sk-synthetic-novellist',
    ainconfig: { top_p: 0.7, rep_pen: 1.0625, top_a: 0.08, rep_pen_slope: 1.7, rep_pen_range: 1024, typical_p: 1, badwords: '', stoptokens: '', top_k: 140 },
    koboldURL: 'http://kobold.example.test:5001',
    textgenWebUIBlockingURL: 'https://ooba.example.test/api/',
    textgenWebUIStreamURL: 'wss://ooba.example.test/api/',
    mancerHeader: 'sk-synthetic-mancer',
    instructChatTemplate: 'chatml',
    ooba: { max_new_tokens: 180, do_sample: true, temperature: 0.7, top_p: 0.9, typical_p: 1, repetition_penalty: 1.15, encoder_repetition_penalty: 1,
        top_k: 20, min_length: 0, no_repeat_ngram_size: 0, num_beams: 1, penalty_alpha: 0, length_penalty: 1, early_stopping: false, seed: -1,
        add_bos_token: true, truncation_length: 4096, ban_eos_token: false, skip_special_tokens: true, top_a: 0, tfs: 1, epsilon_cutoff: 0, eta_cutoff: 0,
        formating: { header: 'Header.', systemPrefix: '### Instruction:', userPrefix: '### Input:', assistantPrefix: '### Response:', seperator: '', useName: false } },
    reverseProxyOobaArgs: { mode: 'instruct' },
    maxContext: 4000,
    google: { accessToken: 'synthetic-google', projectId: 'synthetic-project' },
    vertexRegion: 'us-central1',
    vertexClientEmail: 'synthetic@synthetic-project.iam.gserviceaccount.com',
    vertexPrivateKey: 'synthetic-vertex-key',
}
const sends = { sends: true }
const params = { params: 'top_k=7\nheader::X-Synthetic=yes' }
for (const [name, format] of [['legacy-instruct', 1], ['novellist', 7], ['novelai', 9], ['ooba-legacy', 11], ['ooba', 13], ['kobold', 14]]) {
    custom(name, format, {}, sends)
    custom(`${name}-no-address`, format, { url: undefined }, sends)
    custom(`${name}-no-key`, format, { key: '' }, sends)
    custom(`${name}-parameters`, format, params, sends)
    custom(`${name}-stream`, format, {}, { stream: true })
}
custom('novelai-empty-address', 9, { url: '' }, sends)
custom('ooba-legacy-empty-address', 11, { url: '' }, sends)
custom('anthropic-legacy', 3)
custom('anthropic-legacy-stream', 3, params, { stream: true })
const bedrock = { internalId: 'anthropic.claude-sonnet-4-5-20250929-v1:0', key: 'AKIDSYNTHETIC:synthetic-secret:us-west-2' }
custom('bedrock', 17, bedrock)
custom('bedrock-stream', 17, { ...bedrock, internalId: 'anthropic.claude-3-5-haiku-20241022-v1:0', flags: [8, 21] }, { stream: true })
custom('bedrock-parameters', 17, { ...bedrock, ...params })
custom('vertex', 6)
custom('vertex-stream', 6, { flags: [8] }, { stream: true })
custom('vertex-no-key', 6, { key: '' })
custom('vertex-no-address', 6, { url: undefined })
custom('vertex-empty-address-stream', 6, { url: '', flags: [8], ...params }, { stream: true })
custom('vertex-global-only', 6, { url: '', internalId: 'gemini-3-pro-preview' })
custom('google-image-output', 5, { flags: [1, 8] }, { stream: true })
custom('google-sound-output', 5, { flags: [3, 8] }, { stream: true })
custom('google-no-model', 5, { internalId: undefined })
customs.push({ id: 'listed-google-image-flag', model: 'gemini-2.5-pro', db: { enableCustomFlags: true, customFlags: [1, 8] }, stream: true })
customs.push({ id: 'listed-google-sound-flag', model: 'gemini-2.5-pro', db: { enableCustomFlags: true, customFlags: [3, 8] }, stream: true })

const write = (name, extra, cases) => writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, ...extra, cases }, null, 2) + '\n')
write('records', { registry, baseDb }, records)
write('requests', { registry, baseDb, messages }, requests)
write('customs', { registry, baseDb: { ...baseDb, ...textSettings }, messages }, customs)
console.log(`records ${records.length}, requests ${requests.length}, customs ${customs.length}`)
