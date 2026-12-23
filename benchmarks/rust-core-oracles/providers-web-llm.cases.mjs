// Writes the cases the page-run model oracle (providers-web-llm.oracle.test.ts) reads:
// tests/fixtures/rust-core/providers/web-llm. The cases are deterministic and use synthetic values only.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/providers/web-llm')
mkdirSync(out, { recursive: true })

const baseDb = {
    instructChatTemplate: 'chatml', username: 'Mina', maxResponse: 300, temperature: 80,
    ooba: {
        max_new_tokens: 180, do_sample: true, temperature: 0.7, top_p: 0.9, typical_p: 0.95, repetition_penalty: 1.15, top_k: 20,
        formating: { header: 'Header.', systemPrefix: '### Instruction:', userPrefix: '### Input:', assistantPrefix: '### Response:', seperator: '', useName: false },
    },
    applyAdditionalParamsToAll: false, additionalParams: [], enableCustomFlags: false, customFlags: [],
    systemContentReplacement: '', systemRoleReplacement: '',
}

const messages = [
    { role: 'system', content: 'You are a narrator.' },
    { role: 'user', content: 'Open the door.' },
    { role: 'assistant', content: 'The door creaks open.' },
    { role: 'system', content: 'Stay brief.' },
    { role: 'user', content: 'Walk in.' },
]

const model = 'hf:::Xenova/opt-350m'
const params = [['top_k', '{{none}}'], ['header::X-Synthetic', 'yes'], ['temperature', '0.25'], ['num_beams', '3'], ['do_sample', 'true'],
    ['bad_words_ids', 'json::[[1,2]]'], ['prefix', '"plain"']]

const cases = [
    { id: 'listed', model },
    { id: 'unlisted', model: 'hf:::Synthetic/small-model' },
    { id: 'second-separator', model: 'hf:::Synthetic/small:::model' },
    { id: 'no-repository', model: 'hf:::' },
    { id: 'caller-limits', model, mode: 'memory', maxTokens: 120, temperature: 0.4 },
    { id: 'parameters-not-applied', model, db: { additionalParams: params } },
    { id: 'parameters-applied', model, db: { additionalParams: params, applyAdditionalParamsToAll: true } },
    { id: 'custom-flags', model, db: { enableCustomFlags: true, customFlags: [7], systemRoleReplacement: 'assistant', systemContentReplacement: 'Note: {{slot}}' } },
    { id: 'empty-reply', model, reply: '' },
    { id: 'no-reply', model, reply: null },
    { id: 'reply-with-a-speaker', model, reply: ' The hall is dark.\nMina: Go on.' },
    { id: 'reply-with-a-system-line', model, reply: 'The hall is dark. \nsystem: Stop.' },
]

writeFileSync(`${out}/requests.cases.json`, JSON.stringify({ schema: 1, baseDb, messages, cases }, null, 2) + '\n')
