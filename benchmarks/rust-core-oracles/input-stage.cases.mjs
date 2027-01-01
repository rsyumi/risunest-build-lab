// Writes tests/fixtures/rust-core/input/stage.cases.json, the synthetic submits of the input stage oracle
// (`input-stage.oracle.test.ts`). Add cases here, run `node benchmarks/rust-core-oracles/input-stage.cases.mjs`, then
// regenerate the expected file with RUST_CORE_ORACLE_WRITE=1. A case's `decline` names the error of `native_script_input`;
// the oracle still records what TS does with it.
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
const trigger = (type, effect) => ({ comment: '', type, conditions: [], effect })
const setvar = (name, value) => ({ type: 'setvar', operator: '=', var: name, value })
const historyTrigger = [trigger('input', [
    { type: 'v2GetMessageCount', outputVar: 'count', indent: 0 },
    { type: 'v2GetMessageAtIndex', index: '0', indexType: 'value', outputVar: 'first', indent: 0 },
    { type: 'v2GetLastMessage', outputVar: 'last', indent: 0 },
    { type: 'modifychat', index: '5', value: 'Edited recent answer.' },
])]
const historyTriggerText = '[{{getvar::count}}] [{{getvar::first}}] [{{getvar::last}}]'
const pluginTrigger = { triggerscript: [trigger('input', [
    setvar('a', '1'), { type: 'modifychat', index: '5', value: 'Edited.' },
])] }
const afterTrigger = {
    text: 'Hello', messages: history, character: pluginTrigger,
    plugins: [{ name: 'first', replaceA: 'h', append: ' [{{getvar::a}}]' }],
}
// `plugins` are registered before the submit, `latePlugins` once the stage has started.
const handler = (name, effect) => ({ name, ...effect })

const lua = code => trigger('start', [{ type: 'triggerlua', code }])
const listener = body => `listenEdit('editInput', function(id, text, meta) ${body} end)`
const cases = [
    { id: 'plain', text: 'Hello there.' },
    { id: 'names', text: '{{char}} meets {{user}} and <user>.' },
    { id: 'setvar', text: 'before{{setvar::a::1}}after [{{getvar::a}}]' },
    { id: 'tempvar', text: '{{settempvar::t::7}}t={{gettempvar::t}}' },
    { id: 'inlayed', text: 'Look{{inlayed::00000000-0000-4000-8000-00000000abcd}}' },
    { id: 'regex', text: 'my cat and cat', character: { customscript: [script('cat', 'dog')] } },
    { id: 'cbs-flag', text: 'hi {{user}}', character: { customscript: [script('{{user}}', 'someone', { flag: 'g<cbs>' })] } },
    // CBS that a result holds is read again, up to five times, before the next rule.
    { id: 'cbs-again', text: 'first {{getvar::outer}} end', character: { customscript: [
        script('first', '{{getvar::outer}}'), script('calm', 'quiet'), script('absent', 'A'), script('end', '{{getvar::loop}}'), script('quiet', '@@move_top {{getvar::outer}}'),
    ] }, conversation: { scriptstate: { $mood: 'calm', $inner: '{{getvar::mood}}', $outer: '{{getvar::inner}}', $loop: 'x{{getvar::loop}}' } } },
    // A switch and a select that nobody set read `0`, a text field reads `null`.
    { id: 'toggles-unset', text: '{{getglobalvar::toggle_flag}}|{{getglobalvar::toggle_name}}|{{getglobalvar::toggle_m}}|{{getglobalvar::toggle_own}} rule',
        preset: { customPromptTemplateToggle: 'flag=Flag\nname=Name=text' }, root: { modules: [{ ...module('module-t', []), customModuleToggle: 'm=M=select=A,B' }], enabledModules: ['module-t'] },
        character: { customModuleToggle: 'own=Own', customscript: [script('rule', '{{#when::toggle::flag}}on{{:else}}off{{/when}}')],
            triggerscript: [trigger('input', [setvar('seen', '{{getglobalvar::toggle_flag}}{{getglobalvar::toggle_name}}')]),
                lua(listener("return text .. getGlobalVar(id, 'toggle_m') .. getGlobalVar(id, 'toggle_name')"))] } },
    { id: 'order', text: 'a b c', ...ordered },
    { id: 'order-regex-excluded', text: 'a b c', ...ordered, startupExclusions: ['regex'] },
    { id: 'able-flag-off', text: 'Hello hello', character: { customscript: [script('hello', 'bye', { flag: 'i', ableFlag: false })] } },
    { id: 'emo', text: 'I smile', character: emotions },
    { id: 'emo-simple', text: 'I smile', character: { ...emotions, type: 'simple' }, decline: 'character-type' },
    { id: 'directives', text: 'say top inj back', character: { customscript: [
        script('top', '@@move_top moved'), script('inj', '@@inject'), script('back', '@@repeat_back'),
    ] } },
    // A search past the native memory limit, on any machine: TS finds no match, and the native run skips the rule.
    { id: 'limit-skip', text: `${'a'.repeat(3000)}!`, character: { customscript: [script(`^(?:${'()'.repeat(2000)}a)*[b-z]`, 'X')] } },
    { id: 'history-option-off', text: historyText, messages: history },
    { id: 'history-option-on', text: historyText, messages: history, preset: { maxContext: 100 }, window: { multiplier: 1 } },
    // The `input` trigger runs before the script step, which reads its writes; its note is stored with them.
    { id: 'trigger-variables', text: '[{{getvar::a}}] [{{getvar::b}}]', character: { triggerscript: [trigger('input', [
        setvar('a', '1'), setvar('b', '{{getvar::a}}2'),
        { type: 'v2SetAuthorNote', value: 'Trigger note.', valueType: 'value', indent: 0 },
    ])] } },
    // Row edits land before the user row.
    { id: 'trigger-chat-edits', text: 'After edits.', character: { triggerscript: [trigger('input', [
        { type: 'impersonate', role: 'char', value: 'Impersonated.' },
        { type: 'cutchat', start: '1', end: '3' },
        { type: 'modifychat', index: '0', value: 'Edited.' },
    ])] } },
    // A `start` trigger does not run for input.
    { id: 'trigger-start-not-run', text: '[{{getvar::s}}] [{{getvar::i}}]', character: { triggerscript: [
        trigger('start', [setvar('s', 'start')]), trigger('input', [setvar('i', 'input')]),
    ] } },
    // A `triggercode`-first trigger runs for input whatever its type.
    { id: 'trigger-code-first', text: '[{{getvar::c}}]', character: { triggerscript: [
        trigger('output', [{ type: 'triggercode', code: '' }, setvar('c', 'code')]),
    ] } },
    // Stopping the prompt does not stop the input stage or the trigger's later effects.
    { id: 'trigger-stop-sending', text: '[{{getvar::after}}]', character: { triggerscript: [trigger('input', [
        { type: 'v2StopPromptSending', indent: 0 }, setvar('after', 'yes'), { type: 'stop' }, setvar('later', 'too'),
    ])] } },
    { id: 'trigger-module', text: '[{{getvar::m}}]', root: {
        modules: [{ ...module('module-b', []), trigger: [trigger('input', [setvar('m', 'module')])] }], enabledModules: ['module-b'],
    } },
    // Without low-level access the model calls do nothing.
    { id: 'trigger-model-calls-noop', text: '[{{getvar::out}}] [{{getvar::after}}]', character: { triggerscript: [trigger('input', [
        { type: 'runLLM', value: 'Prompt.', inputVar: 'out' },
        { type: 'v2RunLLM', value: 'Prompt.', valueType: 'value', model: 'model', outputVar: 'out', indent: 0 },
        { type: 'checkSimilarity', source: 'a', value: 'b', inputVar: 'out' },
        { type: 'systemprompt', location: 'start', value: 'Discarded.' },
        setvar('after', 'continued'),
    ])] } },
    { id: 'trigger-record-write', text: 'Hello.', character: { triggerscript: [trigger('input', [
        { type: 'v2SetCharacterDesc', value: 'Written.', valueType: 'value', indent: 0 },
    ])] } },
    // The trigger reads the complete conversation with the option off and the history window with it on.
    { id: 'trigger-history-option-off', text: historyTriggerText, messages: history, character: { triggerscript: historyTrigger } },
    { id: 'trigger-history-option-on', text: historyTriggerText, messages: history, character: { triggerscript: historyTrigger },
        preset: { maxContext: 100 }, window: { multiplier: 1 } },
    { id: 'plugin-changes', text: 'Hello there.', plugins: [handler('first', { append: ' [first]' })] },
    { id: 'plugin-nullish', text: 'Hello there.', plugins: [handler('null', { result: 'null' }), handler('undefined', { result: 'undefined' })] },
    { id: 'plugin-throws', text: 'Hello there.', plugins: [handler('thrower', { throws: 'Synthetic handler failure.' }), handler('after', { append: ' [after]' })] },
    // The handler's text goes through CBS and the regex scripts.
    { id: 'plugin-before-regex', text: 'Hello', plugins: [handler('first', { append: ' [plugin {{char}}]' })],
        character: { customscript: [script('plugin', 'regex')] } },
    { id: 'plugin-order', text: 'Hello', plugins: [handler('first', { append: ' [first]' }), handler('second', { append: ' [second]' })] },
    // TS calls a handler registered before `processScript` runs; the native stage calls only those registered at submit.
    { id: 'plugin-late', text: 'Hello', latePlugins: [handler('late', { append: ' [late]' })] },
    // The plugin reads the trigger's writes and changes the variable before CBS reads it.
    { id: 'plugin-after-trigger', ...afterTrigger },
    { id: 'plugin-after-trigger-window', ...afterTrigger, preset: { maxContext: 100 }, window: { multiplier: 1 } },
    { id: 'plugin-after-trigger-throws', ...afterTrigger, plugins: [handler('thrower', { throws: 'Synthetic handler failure.' })] },
    // The declarative trigger, onInput and the listener share one sequence of writes.
    { id: 'lua-writes', text: 'Hello', character: { triggerscript: [
        trigger('input', [setvar('a', 'start'), { type: 'modifychat', index: '1', value: 'edited' }]),
        lua(`function onInput(id)
    setChatVar(id, 'a', getChatVar(id, 'a') .. ':input')
    setDescription(id, getChatData(id, 1) .. ':input')
    return false
end
${listener(`setChatVar(id, 'b', getChatVar(id, 'a') .. ':edit')
    setChat(id, 0, getDescription(id))
    upsertLocalLoreBook(id, 'topic', 'listener', { key = 'topic' })
    return text .. ':' .. getChatVar(id, 'b') .. ':' .. getDescription(id)`)}`),
    ] } },
    { id: 'lua-text-only', text: 'Hello', character: { triggerscript: [
        lua(listener("return text .. ':' .. meta.index")),
    ] } },
    { id: 'lua-empty', text: 'Hello', character: { triggerscript: [lua(listener("return ''"))] } },
    { id: 'lua-nil', text: 'Keep', character: { triggerscript: [lua(listener('return nil'))] } },
    { id: 'lua-chain', text: 'Hello', character: { triggerscript: [
        lua(`${listener("return text .. ':first'")}\n${listener("return text .. ':second'")}`),
        lua(listener('return nil')),
        lua(listener("return text .. ':last'")),
    ] } },
    { id: 'lua-false', text: 'Hello', character: { triggerscript: [
        lua(`${listener('return false')}\n${listener("return type(text) .. ':' .. tostring(text)")}`),
    ] } },
    { id: 'lua-handler-errors', text: 'Keep', character: { triggerscript: [
        lua(`function onInput(id)
    setChatVar(id, 'a', 'before')
    error('input boom')
end
${listener("setChatVar(id, 'b', getChatVar(id, 'a') .. ':edit') error('edit boom')")}`),
        lua(listener("return text .. ':after'")),
    ] } },
    { id: 'lua-module', text: 'Hello', character: { triggerscript: [
        lua(`function onInput(id) setChatVar(id, 'order', 'card') end
${listener("return text .. ':card:' .. getPersonaDescription(id)")}`),
    ] }, root: {
        personas: [{ ...base.root.personas[0], personaPrompt: 'Visiting {{char}}.' }],
        enabledModules: ['module-lua', 'module-lore'],
        modules: [
            { ...module('module-lua', []), trigger: [
                lua(`function onInput(id) setChatVar(id, 'order', getChatVar(id, 'order') .. ':module') end
${listener(`local topic = getLoreBooks(id, 'topic')[1]
    return text .. ':module:' .. getChatVar(id, 'order') .. ':' .. cbs('{{getvar::order}}') .. ':' .. topic.content`)}`),
            ] },
            { ...module('module-lore', []), lorebook: [
                { comment: 'topic', key: 'unused', content: 'Order {{getvar::order}}.', insertorder: 10, alwaysActive: false },
            ] },
        ],
    } },
    { id: 'lua-plugin-window', text: 'Hello', messages: history, window: { multiplier: 1 }, preset: { maxContext: 100 },
        plugins: [handler('first', { append: ':plugin' })],
        character: { triggerscript: [
            ...pluginTrigger.triggerscript,
            lua(listener("return text .. ':' .. getChatData(id, 5) .. ':lua'")),
        ], customscript: [script('lua:plugin', 'regex')] } },
    { id: 'prebuilt-assets-input', text: 'Show list', character: {
        customscript: [script('list', '{{chardisplayasset}}')], prebuiltAssetCommand: true,
        additionalAssets: [['Hidden', 'assets/hidden.png', 'png'], ['Dawn', 'assets/dawn.png', 'png']],
        prebuiltAssetExclude: ['assets/hidden.png'],
    } },
    { id: 'record-v1-v2', text: '[{{getvar::note}}] [{{getvar::count}}]', character: { triggerscript: [trigger('input', [
        setvar('location', 'Harbor'),
        { type: 'v2SetReplaceGlobalNote', value: 'location', valueType: 'var', indent: 0 },
        { type: 'v2GetReplaceGlobalNote', outputVar: 'note', indent: 0 },
        { type: 'v2CreateLorebook', name: 'Port', nameType: 'value', key: 'note', keyType: 'var',
            content: 'Quiet docks.', contentType: 'value', insertOrder: '80', insertOrderType: 'value', indent: 0 },
        { type: 'v2GetLorebookCount', outputVar: 'count', indent: 0 },
    ])] } },
    { id: 'record-v2-plugin-window', text: 'Hello', messages: history, window: { multiplier: 1 }, preset: { maxContext: 100 },
        plugins: [handler('reader', { readDescription: true, append: ' [{{getvar::persona}}]' })],
        character: { triggerscript: [trigger('input', [
            { type: 'v2SetCharacterDesc', value: 'Guide.', valueType: 'value', indent: 0 },
            { type: 'v2SetPersonaDesc', value: 'Visitor.', valueType: 'value', indent: 0 },
            { type: 'v2GetPersonaDesc', outputVar: 'persona', indent: 0 },
        ])] } },
]

writeFileSync(`${out}/stage.cases.json`, JSON.stringify({ schema: 1, base, cases }, null, 2) + '\n')
