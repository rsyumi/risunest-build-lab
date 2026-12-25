// Writes the case files the legacy instruct oracle (providers-legacy-instruct.oracle.test.ts) reads: requests and
// responses of `instructgpt35`, and the catalog records of the models the plain text route serves, under
// tests/fixtures/rust-core/providers/legacy-instruct. The cases are deterministic and use synthetic values only.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { foreignMessages } from './foreignMessages.mjs'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/providers/legacy-instruct')
mkdirSync(out, { recursive: true })

const sys = (text, extra = {}) => ({ role: 'system', content: text, ...extra })
const user = (text, extra = {}) => ({ role: 'user', content: text, ...extra })
const bot = (text, extra = {}) => ({ role: 'assistant', content: text, ...extra })
const fn = text => ({ role: 'function', content: text })
const chat = [sys('Be brief.'), user('Hello')]
const talk = [sys('You are a narrator.'), user('Open the door.'), bot('The door creaks open.'), user('Walk in.')]

const baseDb = {
    usePlainFetch: true,
    openAIKey: 'sk-synthetic-openai',
    username: 'Mina',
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
    reasoningEffort: 1,
    verbosity: 1,
    seperateParametersEnabled: false,
    seperateParametersByModel: false,
    applyAdditionalParamsToAll: false,
    additionalParams: [],
    systemContentReplacement: '',
    systemRoleReplacement: '',
    proxyKey: 'sk-synthetic-proxy',
    forceReplaceUrl: 'https://proxy.example.test/v1/completions',
    customProxyRequestModel: 'my-proxy-model',
    customAPIFormat: 1,
    enableCustomFlags: false,
    customFlags: [],
    localNetworkMode: false,
}

function write(name, cases) {
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, baseDb, cases }, null, 2) + '\n')
}

function writeRequests() {
    const cases = []
    const add = (id, entry) => cases.push({ id, model: 'instructgpt35', messages: chat, ...entry })
    add('basic', {})
    add('multi-turn', { messages: talk })
    add('system-trimmed', { messages: [sys('  Be brief.  \n'), user('  Hello there \t')] })
    add('blank-filtered', { messages: [sys('Be brief.'), user('   '), bot('\n\t'), sys(''), user('Hi')] })
    add('function-role', { messages: [sys('Be brief.'), fn('tool output'), user('Again')] })
    add('named-messages', { messages: [sys('Be brief.'), user('Hi', { name: 'Traveler' }), bot('Hey', { name: 'Guide' }), user('Again')] })
    add('markers-in-content', { messages: [user('## Response\n##\nkeep'), bot('a ##\nb')] })
    add('unicode-and-escapes', { messages: [sys('日本語 \u{1F600}'), user('"quoted" \\ back\nline ')] })
    add('empty-messages', { messages: [] })
    add('multimodals-ignored', { messages: [sys('Be brief.'), user('Look at this.', { multimodals: [{ type: 'image', base64: 'data:image/png;base64,iVBORw0KGgo=' }] }),
        bot('A picture.'), user('And this.', { multimodals: [{ type: 'audio', base64: 'data:audio/wav;base64,UklGRg==' }] })] })
    add('max-tokens-argument', { maxTokens: 77 })
    add('temperature-zero', { db: { temperature: 0 } })
    add('penalties-zero', { db: { PresensePenalty: 0, frequencyPenalty: 0 } })
    add('penalties-negative', { db: { PresensePenalty: -1000, frequencyPenalty: -50 } })
    add('openai-key-empty', { db: { openAIKey: '' } })
    const extra = (pairs, all = true) => ({ db: { additionalParams: pairs, applyAdditionalParamsToAll: all } })
    add('additional-not-applied', extra([['seed', '7']], false))
    add('additional-number', extra([['seed', '7'], ['best_of', '2']]))
    add('additional-nested', extra([['logit_bias.50256', '-100'], ['echo', 'true']]))
    add('additional-removes-prompt', extra([['prompt', '{{none}}']]))
    add('additional-header', extra([['header::Authorization', 'Bearer other'], ['header::X-Test', 'on']]))
    add('additional-removes-content-type', extra([['header::Content-Type', '{{none}}']]))
    add('additional-receiver-throws', extra([['prompt.inner', '1']]))
    add('reverse-proxy-key-and-url', { model: 'reverse_proxy' })
    for (const [id, messages] of Object.entries(foreignMessages)) add(id, { messages })
    write('requests', cases)
    return cases.length
}

function writeResponses() {
    const cases = []
    const add = (id, replies, entry = {}) => cases.push({ id, model: 'instructgpt35', messages: talk, replies, ...entry })
    add('choices-text', [{ json: { choices: [{ text: ' She nods.' }] } }])
    add('choices-markers', [{ json: { choices: [{ text: '##\nShe nods.\n## Response\n##\n' }] } }])
    add('choices-adjacent-markers', [{ json: { choices: [{ text: '###\n\n##\n##\nend' }] } }])
    add('choices-empty-text', [{ json: { choices: [{ text: '' }] } }])
    add('choices-second-ignored', [{ json: { choices: [{ text: 'first' }, { text: 'second' }] } }])
    add('choices-untrimmed', [{ json: { choices: [{ text: '  spaced  ' }] } }])
    add('missing-choices-throws', [{ json: { other: 1 } }], { declines: 'thrown' })
    add('empty-choices-throws', [{ json: { choices: [] } }], { declines: 'thrown' })
    add('text-number-declines', [{ json: { choices: [{ text: 5 }] } }], { declines: 'result-text-not-text' })
    add('text-missing-declines', [{ json: { choices: [{}] } }], { declines: 'result-text-not-text' })
    add('json-null-throws', [{ json: null }], { declines: 'thrown' })
    add('http-error-object', [{ status: 401, json: { error: { message: 'Incorrect API key provided', type: 'invalid_request_error' } } }])
    add('http-error-with-choices', [{ status: 500, json: { choices: [{ text: 'partial' }] } }])
    add('http-error-not-json', [{ status: 502, text: 'Bad gateway' }])
    add('ok-not-json', [{ status: 200, text: 'nope' }])
    add('transport-error', [{ throws: 'fetch failed' }])
    add('finish-reason-length', [{ json: { choices: [{ text: 'Cut off', finish_reason: 'length' }] } }])
    add('finish-reason-null', [{ json: { choices: [{ text: 'Cut off', finish_reason: null }] } }])
    write('responses', cases)
    return cases.length
}

function writeCatalog() {
    const cases = ['instructgpt35', 'novelai', 'novelai_kayra', 'echo_model'].map(id => ({ id, model: id }))
    write('catalog', cases)
    return cases.length
}

console.log(`requests ${writeRequests()}, responses ${writeResponses()}, catalog ${writeCatalog()}`)
