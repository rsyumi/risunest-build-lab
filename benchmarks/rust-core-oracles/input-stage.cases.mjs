// Writes tests/fixtures/rust-core/input/stage.cases.json, the synthetic submits of the input stage oracle
// (`input-stage.oracle.test.ts`). Add cases here, run `node benchmarks/rust-core-oracles/input-stage.cases.mjs`, then
// regenerate the expected file with RUST_CORE_ORACLE_WRITE=1. A case's `decline` names what `native_script_input`
// declines; the oracle still records what TS does with it.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/input')
mkdirSync(out, { recursive: true })

const msg = (role, data, chatId) => ({ role, data, ...(chatId === undefined ? {} : { chatId }) })
const script = (pattern, replacement, values = {}) => ({ comment: '', in: pattern, out: replacement, type: 'editinput', flag: 'g', ableFlag: true, ...values })

const base = {
    root: {
        formatversion: 3, botPresetsId: 0, selectedPersona: 0,
        personas: [{ id: 'persona-a', name: 'Synthetic user', personaPrompt: 'Synthetic persona.', note: '', icon: '' }],
        plugins: [], modules: [], enabledModules: [], useSayNothing: true, googleClaudeTokenizing: true,
    },
    preset: {
        id: 'preset-a', name: 'Synthetic preset', aiModel: 'ollama-hosted', mainPrompt: '', jailbreak: '', globalNote: '',
        maxContext: 4000, maxResponse: 64, regex: [],
    },
    character: {
        type: 'character', chaId: 'character', name: 'Synthetic character', chatPage: 0, desc: '', firstMessage: 'Synthetic greeting.',
        alternateGreetings: [], bias: [], globalLore: [], customscript: [], triggerscript: [], emotionImages: [],
    },
    conversation: { id: 'conversation', name: 'Synthetic conversation', note: '', fmIndex: -1, localLore: [] },
    messages: [msg('user', 'First question.', 'message-a'), msg('char', 'First answer.', 'message-b')],
}

const module = (id, regex) => ({ name: `Synthetic ${id}`, description: '', id, regex, lorebook: [], trigger: [] })
const ordered = {
    preset: { regex: [script('a', 'b')] },
    character: { customscript: [script('b', 'c')] },
    root: { modules: [module('module-a', [script('c', 'd')])], enabledModules: ['module-a'] },
}
const emotions = { emotionImages: [['calm', 'calm.png'], ['happy', 'happy.png']], customscript: [script('smile', '@@emo happy')] }
// Rows of about the same length, so a small context keeps only the last few in the window.
const long = (label) => `${label} ${'word '.repeat(24).trim()}`
const history = [
    msg('user', long('Old question.'), 'history-a'), msg('char', long('Old answer.')),
    msg('user', long('Middle question.'), 'history-c'), msg('char', long('Middle answer.')),
    msg('user', long('Recent question.'), 'history-e'), msg('char', long('Recent answer.')),
]
const historyText = '[{{lastmessage}}] [{{lastmessageid}}] [{{previouscharchat}}] [{{previoususerchat}}] [{{chat_index}}]'
// A synthetic `editinput` plugin handler. It appends `append`, throws `throws`, or returns `result` (`null` or `undefined`).
// `plugins` are registered before the submit, `latePlugins` once the stage has started.
const handler = (name, effect) => ({ name, ...effect })

const cases = [
    { id: 'plain', text: 'Hello there.' },
    { id: 'names', text: '{{char}} meets {{user}} and <user>.' },
    { id: 'setvar', text: 'before{{setvar::a::1}}after [{{getvar::a}}]' },
    { id: 'tempvar', text: '{{settempvar::t::7}}t={{gettempvar::t}}' },
    { id: 'inlayed', text: 'Look{{inlayed::00000000-0000-4000-8000-00000000abcd}}' },
    { id: 'regex', text: 'my cat and cat', character: { customscript: [script('cat', 'dog')] } },
    { id: 'cbs-flag', text: 'hi {{user}}', character: { customscript: [script('{{user}}', 'someone', { flag: 'g<cbs>' })] } },
    { id: 'order', text: 'a b c', ...ordered },
    { id: 'order-regex-excluded', text: 'a b c', ...ordered, startupExclusions: ['regex'] },
    { id: 'able-flag-off', text: 'Hello hello', character: { customscript: [script('hello', 'bye', { flag: 'i', ableFlag: false })] } },
    { id: 'emo', text: 'I smile', character: emotions },
    { id: 'emo-simple', text: 'I smile', character: { ...emotions, type: 'simple' }, decline: 'character-type' },
    { id: 'directives', text: 'say top inj back', character: { customscript: [
        script('top', '@@move_top moved'), script('inj', '@@inject'), script('back', '@@repeat_back'),
    ] } },
    // A pattern that backtracks past the native work limit: TS finds no match, and the native run skips the rule.
    { id: 'limit-skip', text: `${'a'.repeat(27)}!`, character: { customscript: [script('(?:a+)+$', 'X')] } },
    { id: 'history-option-off', text: historyText, messages: history },
    { id: 'history-option-on', text: historyText, messages: history, preset: { maxContext: 100 }, window: { multiplier: 1 } },
    { id: 'plugin-changes', text: 'Hello there.', plugins: [handler('first', { append: ' [first]' })] },
    { id: 'plugin-nullish', text: 'Hello there.', plugins: [handler('null', { result: 'null' }), handler('undefined', { result: 'undefined' })] },
    { id: 'plugin-throws', text: 'Hello there.', plugins: [handler('thrower', { throws: 'Synthetic handler failure.' }), handler('after', { append: ' [after]' })] },
    // The handler's text goes through CBS and the regex scripts.
    { id: 'plugin-before-regex', text: 'Hello', plugins: [handler('first', { append: ' [plugin {{char}}]' })],
        character: { customscript: [script('plugin', 'regex')] } },
    { id: 'plugin-order', text: 'Hello', plugins: [handler('first', { append: ' [first]' }), handler('second', { append: ' [second]' })] },
    // TS calls a handler registered before `processScript` runs; the native stage calls only those registered at submit.
    { id: 'plugin-late', text: 'Hello', latePlugins: [handler('late', { append: ' [late]' })] },
]

writeFileSync(`${out}/stage.cases.json`, JSON.stringify({ schema: 1, base, cases }, null, 2) + '\n')
