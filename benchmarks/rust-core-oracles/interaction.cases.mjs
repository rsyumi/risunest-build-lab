// Writes tests/fixtures/rust-core/interaction/run.cases.json, the synthetic trigger buttons, Lua buttons, Lua forms and
// composer sends of the interaction oracle (`interaction.oracle.test.ts`). Add cases here, run
// `node benchmarks/rust-core-oracles/interaction.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/interaction')
mkdirSync(out, { recursive: true })

const msg = (role, data, chatId) => ({ role, data, ...(chatId === undefined ? {} : { chatId }) })

const base = {
    root: {
        formatversion: 3, botPresetsId: 0, selectedPersona: 0,
        personas: [{ id: 'persona-a', name: 'Synthetic user', personaPrompt: 'Synthetic persona.', note: '', icon: '' }],
        plugins: [], modules: [], enabledModules: [], googleClaudeTokenizing: true,
    },
    preset: {
        id: 'preset-a', name: 'Synthetic preset', aiModel: 'ollama-hosted', mainPrompt: '', jailbreak: '', globalNote: '',
        maxContext: 4000, maxResponse: 64, regex: [],
    },
    character: {
        type: 'character', chaId: 'character', name: 'Synthetic character', chatPage: 0, desc: 'Stored description.',
        firstMessage: 'Synthetic greeting.', alternateGreetings: [], bias: [], globalLore: [], customscript: [], triggerscript: [],
        emotionImages: [], lowLevelAccess: false, replaceGlobalNote: '', backgroundHTML: '',
    },
    conversation: { id: 'conversation', name: 'Synthetic conversation', note: '', fmIndex: -1, localLore: [], scriptstate: { $kept: 'stored' } },
    messages: [msg('user', 'First question.', 'message-a'), msg('char', 'First answer.', 'message-b'), msg('user', 'Second question.', 'message-c')],
}

const trigger = (comment, effect, type = 'manual') => ({ comment, type, conditions: [], effect })
const setvar = (name, value, operator = '=') => ({ type: 'setvar', operator, var: name, value })
const lua = (code, comment = '') => trigger(comment, [{ type: 'triggerlua', code }], 'start')
const module = (id, triggers, values = {}) => ({ name: `Synthetic ${id}`, description: '', id, regex: [], lorebook: [], trigger: triggers, ...values })
const run = (name, id) => ({ kind: 'trigger', name, ...(id === undefined ? {} : { id }) })
const button = data => ({ kind: 'button', data })
const form = (data, values) => ({ kind: 'form', data, meta: { data: values } })
const input = text => ({ kind: 'input', text })
const card = (...triggerscript) => ({ triggerscript })
const low = (...triggerscript) => ({ triggerscript, lowLevelAccess: true })

// A dialog between two edits, during which another writer changes the conversation.
const follow = (edits, during) => ({
    action: run('press'), answers: ['answer'], during,
    character: low(trigger('press', [...edits, setvar('before', '1'),
        { type: 'showAlert', alertType: 'input', value: 'Question?', inputVar: 'typed' }, setvar('after', '{{getvar::typed}}!')])),
})
const editSecond = [{ type: 'modifychat', index: '1', value: 'Edited answer.' }]

const waiting = setvar('waiting', '1')
const pause = (value = '0.4', indent = 0) => ({ type: 'v2Wait', value, valueType: 'value', indent })
/** Loops until the variable has the value. Without `steps`, only the pause of a long loop lets others go on. */
const until = (target, source, steps = [pause('0.05', 1)]) => [
    { type: 'v2Loop', indent: 0 }, ...steps,
    { type: 'v2IfAdvanced', condition: '=', targetType: 'var', target, sourceType: 'value', source, indent: 1 },
    { type: 'v2BreakLoop', indent: 2 }, { type: 'v2EndIndent', indent: 2 }, { type: 'v2EndIndent', indent: 1, endOfLoop: true },
]
/** `until`, which gives up after so many rounds. */
const within = (rounds, ...condition) => [{ type: 'v2LoopNTimes', value: rounds, valueType: 'value', indent: 0 }, ...until(...condition).slice(1)]
// The store returns the fields of an entry in this order.
const entry = (comment, content) => ({ alwaysActive: false, comment, content, insertorder: 100, key: comment.toLowerCase(), mode: 'normal', secondkey: '',
    selective: false })
const theirs = { name: 'Theirs', desc: 'Theirs.', firstMessage: 'Hi.', backgroundHTML: 'theirs', replaceGlobalNote: 'Theirs.', globalLore: [entry('Theirs', 'theirs')] }
const dialogWrite = entry => `${entry} = async(function(id)
    local answer = alertInput(id, 'Question?')
    setDescription(id, 'Mine.')
    answer:await()
    sleep(id, 1):await()
    setChatVar(id, 'read', getDescription(id))
end)`
// A run stores other values with a wait and puts the earlier ones back after it.
const back = (values, tail = '', wait = 'sleep(id, 10):await()') => `
    local old = { name = getName(id), desc = getDescription(id), first = getCharacterFirstMessage(id), page = getBackgroundEmbedding(id), text = getChat(id, 0).data }
    setChatVar(id, 'ran', getChatVar(id, 'busy') .. getChatVar(id, 'gone'))
    local function put(value)
        setChatVar(id, 'busy', value or '0')
        setChatVar(id, 'gone', value)
        setChatVar(id, 'told', getChatVar(id, 'told') .. tostring(setStateChanged(id, 'state', value or 'old')))
        setName(id, value or old.name)
        setDescription(id, value or old.desc)
        setCharacterFirstMessage(id, value or old.first)
        setBackgroundEmbedding(id, value or old.page)
        setChat(id, 0, value or old.text)
        upsertLocalLoreBook(id, 'Kept', value or 'kept', {})
    end
    for _, value in ipairs({ ${values} }) do put(value) ${wait} end
    put(nil)
    ${tail}`
const direct = value => ({ value, valueType: 'value', indent: 0 })
const turn = text => [setvar('busy', text ?? '0'), { type: 'v2SetAuthorNote', ...direct(text ?? 'Old note.') }, { type: 'v2SetCharacterDesc', ...direct(text ?? 'Stored description.') },
    { type: 'v2SetPersonaDesc', ...direct(text ?? 'Synthetic persona.') }, { type: 'v2SetReplaceGlobalNote', ...direct(text ?? 'Old global note.') },
    { type: 'modifychat', index: '0', value: text ?? 'First question.' },
    { type: 'v2ModifyLorebookByIndex', index: '0', indexType: 'value', name: '{{slot}}', nameType: 'value', key: '{{slot}}', keyType: 'value', content: text ?? 'shared',
        contentType: 'value', insertOrder: '{{slot}}', insertOrderType: 'value', indent: 0 }]
const turned = (...values) => [
    { type: 'v2CreateLorebook', name: 'Added', nameType: 'value', key: 'added', keyType: 'value', content: 'added', contentType: 'value', insertOrder: '100', insertOrderType: 'value', indent: 0 },
    ...values.flatMap(text => [...turn(text), pause('0.01')]), ...turn(), { type: 'v2DeleteLorebookByIndex', index: '1', indexType: 'value', indent: 0 }]
const flagged = (...triggerscript) => ({ character: { ...card(...triggerscript), backgroundHTML: 'Page.', replaceGlobalNote: 'Old global note.', globalLore: [entry('Shared', 'shared')] },
    conversation: { note: 'Old note.', localLore: [{ ...entry('Kept', 'kept'), key: '', useRegex: false }], scriptstate: { $kept: 'stored', $busy: '0', $__state: '"old"' } } })
const lore = (length, content) => Array.from({ length }, (_, index) => ({ key: `key ${index}`, comment: `Entry ${index}`, content, mode: 'normal',
    insertorder: 100, alwaysActive: false, secondkey: '', selective: false }))
const lackingLore = owner => ['key', 'secondkey', 'comment', 'content'].map(text => {
    const { [text]: _, ...rest } = { alwaysActive: false, comment: text, content: `${owner} ${text}`, insertorder: 100, key: `${owner}-${text}`,
        mode: 'normal', secondkey: 'second', selective: false }
    return rest
})
const lacking = { stored: true, character: { globalLore: lackingLore('character') }, conversation: { localLore: lackingLore('chat') },
    root: { modules: [module('module-a', [], { lorebook: lackingLore('module') })], enabledModules: ['module-a'] } }

// `answers` close the dialogs that wait for one, in order. `during` changes the conversation while the first of them is
// open, or with `later` a moment after the run stored the variable `waiting`. `variable-twice` changes the variable again
// a moment later, and `toggle` switches the sidebar toggle `go` on. `replies` answer the model requests.
const cases = [
    { id: 'trigger-variables', action: run('press'), character: card(
        trigger('other', [setvar('wrong', '1')]),
        trigger('press', [setvar('a', '1'), setvar('b', '{{getvar::a}}2'), setvar('kept', 'x', '+='), setvar('n', '2'), setvar('n', '3', '*=')]),
    ) },
    { id: 'trigger-id', action: run('press', 'row-7'), character: card(trigger('press', [setvar('id', '[{{trigger_id}}]')])) },
    { id: 'trigger-no-id', action: run('press'), character: card(trigger('press', [setvar('id', '[{{trigger_id}}]')])) },
    { id: 'trigger-no-match', action: run('missing'), character: card(trigger('press', [setvar('a', '1')])) },
    { id: 'trigger-none', action: run('press') },
    { id: 'trigger-chat-edits', action: run('press'), character: card(trigger('press', [
        { type: 'impersonate', role: 'char', value: 'Impersonated.' },
        { type: 'cutchat', start: '1', end: '4' },
        { type: 'modifychat', index: '0', value: 'Edited {{char}}.' },
        { type: 'v2SetAuthorNote', value: 'Trigger note.', valueType: 'value', indent: 0 },
    ])) },
    // The chat holds an old copy of a shared note. Writing the same text still makes it the chat's own.
    { id: 'trigger-note-linked', action: run('press'), root: { authorNotePresets: [{ id: 'shared', name: 'Synthetic shared', text: 'Shared note.' }] },
        conversation: { note: 'abc', authorNotePreset: { id: 'shared', fingerprint: '3:1a47e90b' } }, character: card(trigger('press', [
            { type: 'v2GetAuthorNote', outputVar: 'before', indent: 0 },
            { type: 'v2SetAuthorNote', value: 'abc', valueType: 'value', indent: 0 },
        ])) },
    // A trigger whose type is not `manual` runs by its name, and one led by `triggercode` always runs.
    { id: 'trigger-by-name', action: run('press'), character: card(
        trigger('press', [setvar('order', 'start')], 'start'),
        trigger('unnamed', [{ type: 'triggercode', code: '' }, setvar('order', '{{getvar::order}}-code')], 'output'),
        trigger('press', [setvar('order', '{{getvar::order}}-manual')]),
    ) },
    { id: 'trigger-nested', action: run('press'), character: card(
        trigger('press', [setvar('path', 'outer'), { type: 'runtrigger', value: 'inner' }, setvar('path', '{{getvar::path}}-end'),
            { type: 'v2RunTrigger', target: 'inner', indent: 0 }]),
        trigger('inner', [setvar('path', '{{getvar::path}}-inner'), { type: 'impersonate', role: 'user', value: 'Nested {{getvar::path}}.' }]),
    ) },
    { id: 'trigger-stop-and-prompts', action: run('press'), character: low(trigger('press', [
        { type: 'systemprompt', location: 'start', value: 'Discarded.' }, { type: 'sendAIprompt' }, { type: 'stop' }, setvar('later', 'too'),
    ])) },
    { id: 'trigger-records', action: run('press'), character: card(trigger('press', [
        { type: 'v2SetCharacterDesc', value: 'Written.', valueType: 'value', indent: 0 },
        { type: 'v2SetReplaceGlobalNote', value: 'Note.', valueType: 'value', indent: 0 },
        { type: 'v2SetPersonaDesc', value: 'Visitor.', valueType: 'value', indent: 0 },
        { type: 'v2CreateLorebook', name: 'Port', nameType: 'value', key: 'port', keyType: 'value', content: 'Quiet docks.',
            contentType: 'value', insertOrder: '80', insertOrderType: 'value', indent: 0 },
        { type: 'v2GetLorebookCount', outputVar: 'count', indent: 0 },
    ])) },
    { id: 'trigger-module', action: run('press'), character: card(trigger('press', [setvar('order', 'card')])), root: {
        modules: [module('module-a', [trigger('press', [setvar('order', '{{getvar::order}}-module')])]), module('module-b', [trigger('press', [setvar('off', '1')])])],
        enabledModules: ['module-a'],
    } },
    // A pattern that does not compile throws: the variables stay and the message edits are dropped.
    { id: 'trigger-throws', action: run('press'), character: low(trigger('press', [
        setvar('a', '1'), { type: 'impersonate', role: 'char', value: 'Dropped.' },
        { type: 'extractRegex', value: 'text', regex: '(', flags: '', result: '$1', inputVar: 'x' }, setvar('b', '2'),
    ])) },
    // Every trigger led by `triggerlua` runs and calls the pressed name.
    { id: 'trigger-lua', action: run('press'), character: card(
        lua(`function press(id) setChatVar(id, 'a', (getChatVar(id, 'kept') or '') .. ':lua') addChat(id, 'char', 'From Lua.') end`, 'named otherwise'),
        trigger('press', [setvar('b', '{{getvar::a}}:trigger')]),
    ) },
    { id: 'trigger-lua-error', action: run('press'), character: card(
        lua(`function press(id) setChatVar(id, 'a', 'before') addChat(id, 'char', 'Kept.') error('press boom') end`),
        trigger('press', [setvar('b', '{{getvar::a}}:after')]),
    ) },
    { id: 'button-data', action: button('open "door" {{char}}'), character: card(lua(`function onButtonClick(id, data)
    setChatVar(id, 'data', data)
    return false
end`)) },
    { id: 'button-chat-edits', action: button('go'), character: card(lua(`function onButtonClick(id, data)
    addChat(id, 'user', 'Added ' .. data)
    insertChat(id, 1, 'char', 'Inserted')
    setChat(id, 0, 'Replaced')
    setChatRole(id, 0, 'char')
    removeChat(id, 2)
    setChatVar(id, 'length', tostring(getChatLength(id)))
end`)) },
    { id: 'button-full-chat', action: button('go'), character: card(lua(`function onButtonClick(id)
    local rows = getFullChat(id)
    setFullChat(id, { rows[3], { role = 'char', data = 'Rebuilt' } })
end`)) },
    { id: 'button-records', action: button('go'), character: card(lua(`function onButtonClick(id)
    setName(id, 'Renamed')
    setDescription(id, getDescription(id) .. ':button')
    setCharacterFirstMessage(id, 'New greeting.')
    setBackgroundEmbedding(id, '<p>back</p>')
    upsertLocalLoreBook(id, 'topic', 'content', { key = 'topic', alwaysActive = true })
end`)) },
    // Card scripts run before module scripts, each with its own low-level setting, and scripts without the handler do nothing.
    { id: 'button-order', action: button('x'), character: low(
        lua(`function onButtonClick(id, data) setChatVar(id, 'order', 'card' .. data) end`),
        trigger('x', [setvar('trigger', '1')]),
        lua(`function onOutput(id) setChatVar(id, 'order', 'wrong') end`),
        lua(`function onButtonClick(id, data) setChatVar(id, 'order', getChatVar(id, 'order') .. '-second') addChat(id, 'char', 'Second') end`),
    ), root: { modules: [module('module-a', [lua(`function onButtonClick(id, data)
    setChatVar(id, 'order', getChatVar(id, 'order') .. '-module' .. getChatLength(id))
end`)])], enabledModules: ['module-a'] } },
    { id: 'button-no-lua', action: button('go'), character: card(trigger('press', [setvar('a', '1')])) },
    { id: 'button-second-effect', action: button('go'), character: card(
        trigger('press', [setvar('a', '1'), { type: 'triggerlua', code: `function onButtonClick(id) setChatVar(id, 'b', '2') end` }]),
    ) },
    // A handler error is shown, its writes stay, and the next script still runs.
    { id: 'button-handler-error', action: button('go'), character: card(
        lua(`function onButtonClick(id)
    setChatVar(id, 'a', 'before')
    addChat(id, 'char', 'Kept.')
    error('button boom')
end`),
        lua(`function onButtonClick(id) setChatVar(id, 'b', getChatVar(id, 'a') .. ':after') end`),
    ) },
    // A script that does not load ends the press; what the scripts before it wrote stays.
    { id: 'button-init-error', action: button('go'), character: card(
        lua(`function onButtonClick(id) setChatVar(id, 'a', 'first') addChat(id, 'char', 'Kept.') end`),
        lua(`error('init boom')`),
        lua(`function onButtonClick(id) setChatVar(id, 'b', 'never') end`),
    ) },
    { id: 'button-syntax-error', action: button('go'), character: card(
        lua(`function onButtonClick(id) setChatVar(id, 'a', 'first') end`),
        lua(`function onButtonClick(id)
    if id then
        setChatVar(id, 'b', 'never')
end`),
    ) },
    { id: 'form-data', action: form('order', { item: 'tea', count: '2', extra: ['milk', 'sugar'], 'a "b"': '' }), character: card(
        lua(`function onFormSubmit(id, name, meta)
    local json = require 'json'
    local data = json.decode(meta).data
    setChatVar(id, 'form', name .. ':' .. data.item .. ':' .. data.count .. ':' .. table.concat(data.extra, '+') .. ':' .. data['a "b"'])
    setChatVar(id, 'raw', meta)
end
function onButtonClick(id) setChatVar(id, 'wrong', '1') end`),
    ) },
    { id: 'form-empty', action: form('order', {}), character: card(
        lua(`function onFormSubmit(id, name, meta) setChatVar(id, 'raw', meta) end`),
    ) },
    { id: 'trigger-dialogs', action: run('press'), answers: ['typed text', '1', 'more', '0'], character: low(trigger('press', [
        setvar('step', 'one'), { type: 'impersonate', role: 'char', value: 'Not stored yet.' },
        { type: 'showAlert', alertType: 'normal', value: 'Hello {{user}}', inputVar: 'none' },
        { type: 'showAlert', alertType: 'input', value: 'Name?', inputVar: 'name' },
        setvar('step', 'two'),
        { type: 'showAlert', alertType: 'select', value: 'red§blue', inputVar: 'color' },
        { type: 'v2ShowAlert', value: 'name', valueType: 'var', indent: 0 },
        { type: 'v2GetAlertInput', display: 'More?', displayType: 'value', outputVar: 'more', indent: 0 },
        { type: 'v2GetAlertSelect', display: 'Pick', displayType: 'value', value: 'x|y', valueType: 'value', outputVar: 'pick', indent: 0 },
        setvar('step', 'three'),
    ])) },
    { id: 'trigger-wait', action: run('press'), character: card(trigger('press', [
        setvar('a', '1'), { type: 'v2Wait', value: '0.01', valueType: 'value', indent: 0 }, setvar('b', '{{getvar::a}}2'),
    ])) },
    // The variables written before a dialog stay, and the message edits are dropped, when the trigger fails after it.
    { id: 'trigger-throws-after-dialog', action: run('press'), answers: ['typed'], character: low(trigger('press', [
        setvar('a', '1'), { type: 'impersonate', role: 'char', value: 'Dropped.' },
        { type: 'showAlert', alertType: 'input', value: 'Name?', inputVar: 'name' }, setvar('b', '2'),
        { type: 'extractRegex', value: 'text', regex: '(', flags: '', result: '$1', inputVar: 'x' },
    ])) },
    { id: 'trigger-model', action: run('press'), replies: ['First reply.', null], character: low(trigger('press', [
        setvar('topic', 'tea'), { type: 'v2RunLLM', value: 'About {{getvar::topic}}.', valueType: 'value', model: 'model', outputVar: 'reply', indent: 0 },
        { type: 'v2RunLLM', value: 'Again.', valueType: 'value', model: 'submodel', outputVar: 'second', indent: 0 },
    ])) },
    { id: 'button-dialogs', action: button('ask'), answers: ['typed text', '1', 'yes', 'no'], character: card(lua(`onButtonClick = async(function(id, data)
    setChatVar(id, 'step', 'one')
    addChat(id, 'char', 'Not stored yet.')
    alertNormal(id, 'Hello ' .. data)
    setChatVar(id, 'name', alertInput(id, 'Name?'):await())
    setChatVar(id, 'step', 'two')
    setChatVar(id, 'color', alertSelect(id, { 'red', 'blue' }):await())
    setChatVar(id, 'sure', tostring(alertConfirm(id, 'Sure?'):await()))
    setChatVar(id, 'again', tostring(alertConfirm(id, 'Again?'):await()))
    alertError(id, 'Done')
end)`)) },
    { id: 'button-model', action: button('tea'), replies: ['First reply.', null], character: low(lua(`onButtonClick = async(function(id, data)
    setChatVar(id, 'topic', data)
    local first = LLM(id, { { role = 'system', content = 'Be brief.' }, { role = 'user', content = 'About ' .. data .. '.' } })
    setChatVar(id, 'first', tostring(first.success) .. ':' .. first.result)
    addChat(id, 'char', first.result)
    setChatVar(id, 'second', tostring(pcall(function() return simpleLLM(id, 'Again.'):await() end)))
    setChatVar(id, 'after', 'yes')
end)`)) },
    // A helper of the card passes the reply on as a table.
    { id: 'button-model-helper', action: button('Tea?'), replies: ['First reply.', 'Second reply.'], character: low(lua(`local ask = async(function(id, words)
    local reply = LLM(id, { { role = 'user', content = words } })
    return reply
end)
onButtonClick = async(function(id, data)
    setChatVar(id, 'asked', '1')
    local reply = ask(id, data):await()
    setChatVar(id, 'reply', reply.result)
    addChat(id, 'char', reply.result)
end)`), lua(`function onButtonClick(id, data)
    setChatVar(id, 'plain', LLM(id, { { role = 'user', content = data } }).result)
end`)) },
    { id: 'button-helper-values', action: button('go'), character: card(lua(`local load_state = async(function(id) return getState(id, 'rpg') or { bag = { 'rope', 'lamp' } } end)
local bad = async(function() error({ code = 7 }) end)
local add = async(function(a, b) return a + b end)
onButtonClick = async(function(id)
    local state = load_state(id):await()
    state.bag[1] = 'torch'
    setState(id, 'rpg', state)
    setChatVar(id, 'bag', #state.bag .. state.bag[2])
    setChatVar(id, 'code', tostring(bad():catch(function(reason) return reason.code end):await()))
    setChatVar(id, 'sum', add(1, 2):next(function(sum) return add(sum, 4):await() end):await())
    local all = Promise.all({ add(1, 1), add(2, 2) }):await()
    setChatVar(id, 'all', all[1] .. all[2])
end)`)) },
    { id: 'button-top-level-await', action: button('go'), character: card(lua(`local load = async(function() return { name = 'up' } end)
local ready = load():await()
local later, begun = 'no', 'no'
Promise.resolve('later'):next(function(value) later = value end)
async(function() begun = 'begun' end)()
function onButtonClick(id) setChatVar(id, 'ready', ready.name .. ':' .. later .. ':' .. begun) end`)) },
    { id: 'button-loose-indexes', action: button('go'), character: card(lua(`function onButtonClick(id)
    setChatVar(id, 'at', '1')
    removeChat(id, nil)
    insertChat(id, nil, 'char', 'Never.')
    insertChat(id, getChatVar(id, 'at'), 'char', 'Inserted.')
    removeChat(id, '2')
    addChat(id, 'char', 'Added.')
    addChat(id, 'user', 'Last.')
    cutChat(id, '0', '4')
    cutChat(id)
    removeChat(id)
    setChatVar(id, 'read', type(getChat(id)) .. type(getChatData(id)) .. type(getChatData(id, {})))
end`)) },
    { id: 'button-lore-options', action: button('go'), character: card(lua(`function onButtonClick(id)
    upsertLocalLoreBook(id, 'text', 'About.', { key = 'a, b', alwaysActive = 'true', insertOrder = '5' })
    upsertLocalLoreBook(id, 'number', 'About.', { key = 'a', alwaysActive = 1, comment = { 1 } })
    upsertLocalLoreBook(id, 'none', 'About.')
end`)) },
    { id: 'button-select-nothing', action: button('go'), character: card(lua(`onButtonClick = async(function(id)
    local ok, reason = pcall(function() return alertSelect(id, {}):await() end)
    setChatVar(id, 'shown', tostring(ok) .. tostring(reason))
end)`)) },
    // Text cut inside a character.
    { id: 'button-cut-text', action: button('go'), character: { name: '가나다', ...card(lua(`onButtonClick = async(function(id)
    local first = async(function() return getName(id):sub(1, 4) end)
    setChatVar(id, 'first', first():await())
    -- What the cut character becomes depends on the bytes behind it.
    setChatVar(id, 'first', 'read')
    addChat(id, 'char', ('가나다라마바사'):rep(20):sub(1, 100))
end)`)) } },
    { id: 'button-library', action: button('go'), character: card(lua(`function onButtonClick(id)
    local file = io.open('a.txt', 'r')
    setChatVar(id, 'types', type(file) .. type(os.getenv('HOME')) .. type(os.time()) .. type(debug.traceback()))
end`)) },
    { id: 'button-sleep', action: button('go'), character: card(lua(`onButtonClick = async(function(id)
    setChatVar(id, 'a', '1')
    sleep(id, 10):await()
    setChatVar(id, 'b', getChatVar(id, 'a') .. '2')
end)`)) },
    { id: 'button-error-after-dialog', action: button('go'), answers: ['typed'], character: card(
        lua(`onButtonClick = async(function(id)
    addChat(id, 'char', 'Kept.')
    setChatVar(id, 'name', alertInput(id, 'Name?'):await())
    error('late boom')
end)`),
        lua(`function onButtonClick(id) setChatVar(id, 'b', getChatVar(id, 'name') .. ':after') end`),
    ) },
    { id: 'during-append', ...follow([{ type: 'impersonate', role: 'char', value: 'Added.' }, ...editSecond], 'append') },
    { id: 'during-edit-other', ...follow(editSecond, 'edit-other') },
    { id: 'during-edit-same', ...follow(editSecond, 'edit-same') },
    { id: 'during-insert-before', ...follow(editSecond, 'insert-before') },
    { id: 'during-remove-edited', ...follow(editSecond, 'remove-edited') },
    { id: 'during-variable', ...follow([setvar('shared', 'mine')], 'variable') },
    { id: 'during-append-cut', ...follow([{ type: 'cutchat', start: '0', end: '2' }], 'append') },
    { id: 'during-leave', ...follow(editSecond, 'leave') },
    { id: 'button-during-append', action: button('go'), answers: ['answer'], during: 'append', character: card(lua(`onButtonClick = async(function(id)
    setChat(id, 1, 'Edited answer.')
    addChat(id, 'char', 'Added.')
    setChatVar(id, 'typed', alertInput(id, 'Question?'):await())
end)`)) },
    { id: 'button-reload-display', action: button('go'), character: card(lua(`function onButtonClick(id)
    setChatVar(id, 'a', '1')
    reloadDisplay(id)
end`)) },
    { id: 'button-reload-chat', action: button('go'), character: card(lua(`function onButtonClick(id)
    reloadChat(id, 1)
    reloadChat(id, '2')
    reloadChat('another key', 0)
end`)) },
    { id: 'trigger-reload', action: run('press'), character: card(trigger('press', [
        setvar('a', '1'), { type: 'v2UpdateGUI', indent: 0 }, { type: 'v2UpdateChatAt', index: 1, indent: 0 },
    ])) },
    // Stop during the dialog of a `/trigger` command ends the run after the effect that waited, and it keeps what it did.
    { id: 'command-stop', action: { kind: 'command', name: 'press' }, answers: ['typed'], during: 'stop', character: low(
        trigger('press', [
            setvar('a', '1'), { type: 'impersonate', role: 'char', value: 'Kept.' },
            { type: 'v2RunTrigger', target: 'inner', indent: 0 }, setvar('b', 'never'),
        ]),
        trigger('inner', [{ type: 'v2GetAlertInput', display: 'Name?', displayType: 'value', outputVar: 'name', indent: 0 }, setvar('c', 'never')]),
        trigger('press', [setvar('d', 'never')]),
    ) },
    // The input trigger of a send asks, and the sent text reads the answers.
    { id: 'input-dialogs', action: input('Hello {{getvar::name}} [{{getvar::color}}]'), answers: ['Ada', '1'], character: low(
        trigger('', [
            setvar('step', 'one'), { type: 'impersonate', role: 'char', value: 'Asked.' },
            { type: 'showAlert', alertType: 'input', value: 'Name?', inputVar: 'name' },
            { type: 'v2GetAlertSelect', display: 'Pick', displayType: 'value', value: 'red|blue', valueType: 'value', outputVar: 'color', indent: 0 },
            { type: 'v2ShowAlert', value: 'name', valueType: 'var', indent: 0 }, setvar('step', 'two'),
        ], 'input'),
        trigger('', [{ type: 'showAlert', alertType: 'normal', value: 'Never.', inputVar: 'none' }], 'output'),
    ) },
    // `onInput` waits first, then each listener does, over what the ones before it wrote.
    { id: 'input-lua', action: input('Hello'), answers: ['Ada', 'yes', 'no'], character: card(
        trigger('', [setvar('a', 'start')], 'input'),
        lua(`onInput = async(function(id)
    setChatVar(id, 'a', getChatVar(id, 'a') .. ':input')
    setChatVar(id, 'name', alertInput(id, 'Name?'):await())
    setDescription(id, 'Written by input.')
end)
listenEdit('editInput', function(id, text, meta)
    setChatVar(id, 'sure', tostring(alertConfirm(id, 'Sure?'):await()))
    return text .. ' ' .. getChatVar(id, 'name') .. ':' .. meta.index
end)`),
        lua(`listenEdit('editInput', function(id, text)
    setChatVar(id, 'a', getChatVar(id, 'a') .. ':second')
    setDescription(id, getDescription(id) .. ' Again.')
    setChatVar(id, 'again', tostring(alertConfirm(id, 'Again?'):await()))
    return text .. ' ' .. getChatVar(id, 'sure') .. ' ' .. getDescription(id)
end)`),
    ), root: { modules: [module('module-a', [lua(`listenEdit('editInput', function(id, text)
    return text .. ' ' .. getChatVar(id, 'again')
end)`)])], enabledModules: ['module-a'] } },
    { id: 'input-helper-table', action: input('Hello'), character: card(lua(`local pair = async(function(value) return { value = value } end)
onInput = async(function(id)
    setChatVar(id, 'seen', pair('input'):await().value)
    pair('forgotten'):next(function() end)
end)
listenEdit('editInput', function(id, text) return text .. ' ' .. pair('table'):await().value end)`)) },
    // The page shows the error of `onInput`, and the listeners still run.
    { id: 'input-lua-error', action: input('Hello'), answers: ['Ada'], character: card(lua(`onInput = async(function(id)
    setChatVar(id, 'name', alertInput(id, 'Name?'):await())
    error('input boom')
end)
listenEdit('editInput', function(id, text) return text .. ' ' .. getChatVar(id, 'name') end)`)) },
    { id: 'input-model', action: input('About [{{getvar::reply}}]'), replies: ['Model reply.'], character: low(trigger('', [
        { type: 'v2RunLLM', value: 'Classify.', valueType: 'value', model: 'model', outputVar: 'reply', indent: 0 },
        { type: 'v2Tokenize', value: 'Synthetic tokens to count.', valueType: 'value', outputVar: 'tokens', indent: 0 },
    ], 'input')) },
    // A trigger that throws ends the send without its user row.
    { id: 'input-throws', action: input('Hello'), answers: ['Ada'], character: low(trigger('', [
        { type: 'showAlert', alertType: 'input', value: 'Name?', inputVar: 'name' },
        { type: 'extractRegex', value: 'text', regex: '(', flags: '', result: '$1', inputVar: 'x' },
    ], 'input')) },
    // Stop during the dialog keeps what the trigger did. The listeners do not run and nothing is sent.
    { id: 'input-stop', action: input('Hello'), answers: ['Ada'], during: 'stop', character: low(
        trigger('', [setvar('a', '1'), { type: 'impersonate', role: 'char', value: 'Kept.' },
            { type: 'showAlert', alertType: 'input', value: 'Name?', inputVar: 'name' }, setvar('b', 'never')], 'input'),
        lua(`listenEdit('editInput', function(id, text) setChatVar(id, 'c', 'never') return text end)`),
    ) },
    { id: 'input-during-append', action: input('Hello'), answers: ['Ada'], during: 'append', character: low(trigger('', [
        ...editSecond, { type: 'showAlert', alertType: 'input', value: 'Name?', inputVar: 'name' },
    ], 'input')) },
    // Stop during a wait of the input trigger ends the send, and so does Stop in a loop that never ends.
    { id: 'input-stop-wait', action: input('Hello'), during: 'stop', later: true, character: card(
        trigger('', [waiting, { type: 'impersonate', role: 'char', value: 'Kept.' }, pause(), setvar('after', 'never')], 'input'),
        lua(`listenEdit('editInput', function(id, text) setChatVar(id, 'c', 'never') return text end)`),
    ) },
    { id: 'input-stop-wait-loop', action: input('Hello'), during: 'stop', later: true,
        character: card(trigger('', [waiting, ...until('picked', '1')], 'input')) },
    // A button may write what the input trigger waits for, change what it wrote, or change the messages it reads.
    { id: 'input-variable-wait-loop', action: input('Hello {{getvar::seen}}'), during: 'variable', later: true,
        character: card(trigger('', [waiting, ...until('shared', 'theirs'), setvar('seen', '{{getvar::other}}')], 'input')) },
    { id: 'input-variable-wait-write', action: input('Hello'), during: 'variable', later: true, character: card(trigger('', [
        setvar('shared', 'mine'), setvar('other', 'mine'), waiting, pause(), setvar('first', '{{getvar::shared}}'), setvar('shared', '{{getvar::shared}} mine'),
    ], 'input')) },
    { id: 'input-edit-wait', action: input('Hello'), during: 'edit-other', later: true, character: card(trigger('', [
        waiting, pause(), { type: 'v2GetMessageAtIndex', index: '0', indexType: 'value', outputVar: 'first', indent: 0 }, ...editSecond,
    ], 'input')) },
    { id: 'input-append-wait', action: input('Hello'), during: 'append', later: true, character: card(trigger('', [
        waiting, pause(), { type: 'v2GetLastMessage', outputVar: 'last', indent: 0 }, { type: 'impersonate', role: 'char', value: 'Added.' },
        { type: 'v2GetMessageCount', outputVar: 'count', indent: 0 },
    ], 'input')) },
    // A long loop lets the page go on without a wait of its own, and keeps what it wrote to itself.
    { id: 'input-stop-loop', action: input('Hello'), during: 'stop', later: true,
        character: card(trigger('', [waiting, pause('0.01'), ...until('picked', '1', [])], 'input')) },
    { id: 'input-variable-loop', action: input('Hello {{getvar::seen}}'), during: 'variable', later: true,
        character: card(trigger('', [waiting, pause('0.01'), ...until('shared', 'theirs', []), setvar('seen', '{{getvar::other}}')], 'input')) },
    { id: 'input-variable-loop-write', action: input('Hello'), during: 'variable', later: true, character: card(trigger('', [
        waiting, pause('0.01'), setvar('shared', 'mine'), ...until('other', '1', []), setvar('first', '{{getvar::shared}}'),
    ], 'input')) },
    // A variable may change again after the loop took over the first change.
    { id: 'input-variable-loop-twice', action: input('Hello {{getvar::seen}}'), during: 'variable-twice', later: true,
        character: card(trigger('', [waiting, pause('0.01'), ...until('shared', 'again', []), setvar('seen', '{{getvar::other}}')], 'input')) },
    { id: 'trigger-append-loop', action: run('press'), during: 'append', later: true, character: card(trigger('press', [
        waiting, pause('0.01'), ...until('last', 'Added meanwhile.', [{ type: 'v2GetLastMessage', outputVar: 'last', indent: 1 }]),
        { type: 'v2GetMessageCount', outputVar: 'count', indent: 0 },
    ])) },
    { id: 'input-lua-stop-sleep', action: input('Hello'), during: 'stop', later: true, character: card(
        lua(`onInput = async(function(id)
    setChatVar(id, 'waiting', '1')
    sleep(id, 200):await()
    setChatVar(id, 'second', '1')
    sleep(id, 200):await()
    setChatVar(id, 'third', '1')
end)
listenEdit('editInput', function(id, text) setChatVar(id, 'c', 'never') return text end)`),
    ) },
    { id: 'input-lua-variable-sleep-loop', action: input('Hello'), during: 'variable', later: true, character: card(lua(`onInput = async(function(id)
    setChatVar(id, 'waiting', '1')
    while getChatVar(id, 'shared') ~= 'theirs' do sleep(id, 50):await() end
    setChatVar(id, 'seen', getChatVar(id, 'other'))
end)`)) },
    // The trigger that ran the script reads the button's value too.
    { id: 'input-lua-variable-sleep-write', action: input('Hello'), during: 'variable', later: true, character: card(trigger('', [
        { type: 'triggerlua', code: `onInput = async(function(id)
    setChatVar(id, 'shared', 'mine')
    setChatVar(id, 'other', 'mine')
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'first', getChatVar(id, 'shared'))
    setChatVar(id, 'other', getChatVar(id, 'other') .. ' mine')
end)` }, setvar('second', '{{getvar::shared}} {{getvar::other}}'),
    ], 'input')) },
    { id: 'input-lua-edit-sleep', action: input('Hello'), during: 'edit-other', later: true, character: card(lua(`onInput = async(function(id)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'first', getChat(id, 0).data)
    setChat(id, 1, 'Edited answer.')
end)`)) },
    { id: 'input-lua-append-sleep', action: input('Hello'), during: 'append', later: true, character: card(lua(`onInput = async(function(id)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'last', getChat(id, -1).data)
    addChat(id, 'char', 'Added.')
    setChatVar(id, 'count', tostring(getChatLength(id)))
end)`)) },
    { id: 'trigger-variable-wait-loop', action: run('press'), during: 'variable', later: true,
        character: card(trigger('press', [waiting, ...until('shared', 'theirs'), setvar('seen', '{{getvar::other}}')])) },
    { id: 'button-variable-sleep-loop', action: button('go'), during: 'variable', later: true, character: card(lua(`onButtonClick = async(function(id)
    setChatVar(id, 'waiting', '1')
    while getChatVar(id, 'shared') ~= 'theirs' do sleep(id, 50):await() end
    setChatVar(id, 'seen', getChatVar(id, 'other'))
end)`)) },
    // A switch and a select that nobody set read `0` in every script, a text field reads `null`.
    { id: 'trigger-toggles-unset', action: run('press'), preset: { customPromptTemplateToggle: 'flag=Flag\nname=Name=text' },
        character: { ...card(trigger('press', [setvar('seen', '{{getglobalvar::toggle_flag}}{{getglobalvar::toggle_name}}{{getglobalvar::toggle_own}}'),
            { type: 'triggerlua', code: `function press(id) setChatVar(id, 'read', getGlobalVar(id, 'toggle_flag') .. getGlobalVar(id, 'toggle_name') .. cbs('{{getglobalvar::toggle_own}}')) end` }])),
            customModuleToggle: 'own=Own=select=A,B' } },
    // A toggle of the sidebar is a global variable, or one of the chat's own while the chat keeps its toggles to itself.
    { id: 'input-toggle-wait-loop', action: input('Hello {{getvar::seen}}'), during: 'toggle', later: true, root: { globalChatVariables: { toggle_go: '0' } },
        character: card(trigger('', [setvar('on', '1'), waiting, ...within('100', 'on', '{{getglobalvar::toggle_go}}'),
            { type: 'triggerlua', code: `onInput = async(function(id)
    setChatVar(id, 'seen', getGlobalVar(id, 'toggle_go') .. cbs('{{getglobalvar::toggle_go}}'))
end)` }], 'input')) },
    { id: 'trigger-toggle-own-loop', action: run('press'), during: 'toggle', later: true,
        root: { globalChatVariables: { toggle_go: 'shared' } }, conversation: { useLocallySetGlobalVariables: true, GLGlobalVariables: { toggle_go: '0' } },
        character: card(trigger('press', [setvar('on', '1'), waiting, pause('0.01'), ...within('200000', 'on', '{{getglobalvar::toggle_go}}', []),
            setvar('seen', '{{getglobalvar::toggle_go}}')])) },
    { id: 'button-toggle-sleep-loop', action: button('go'), during: 'toggle', later: true, root: { globalChatVariables: { toggle_go: '0' } },
        character: card(lua(`onButtonClick = async(function(id)
    setChatVar(id, 'waiting', '1')
    for _ = 1, 100 do
        if getGlobalVar(id, 'toggle_go') == '1' then break end
        sleep(id, 50):await()
    end
    setChatVar(id, 'seen', getGlobalVar(id, 'toggle_go') .. cbs('{{getglobalvar::toggle_go}}'))
end)`), lua(`onButtonClick = async(function(id)
    setChatVar(id, 'again', getGlobalVar(id, 'toggle_go') .. cbs('{{getglobalvar::toggle_go}}'))
end)`)) },
    // The script after the wait reads the new message through a macro too.
    { id: 'input-append-wait-script', action: input('Hello'), during: 'append', later: true, character: card(trigger('', [
        waiting, pause(), { type: 'triggerlua', code: `onInput = async(function(id)
    setChatVar(id, 'last', getChat(id, -1).data .. ' ' .. cbs('{{lastmessage}}'))
end)` },
    ], 'input')) },
    // Another writer changes a field that the scripts write, such as an editor of the page or a button.
    { id: 'others-lore-sleep', action: input('Hello'), later: true, during: { chat: { localLore: [entry('Theirs', 'theirs')] } },
        character: card(lua(`onInput = async(function(id)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', cbs('{{lorebook}}') .. getLoreBooks(id, 'Theirs')[1].content)
    upsertLocalLoreBook(id, 'Mine', 'mine', {})
end)`)) },
    { id: 'others-lore-dialog', action: button('go'), answers: ['answer'], conversation: { localLore: [entry('Kept', 'kept'), entry('Changed', 'old')] },
        during: { chat: { localLore: [entry('Added', 'added'), entry('Changed', 'theirs')] } },
        character: card(lua(`onButtonClick = async(function(id)
    setChatVar(id, 'typed', alertInput(id, 'Question?'):await())
    upsertLocalLoreBook(id, 'Mine', 'mine', {})
end)`)) },
    { id: 'others-lore-own', action: button('go'), answers: ['answer'], conversation: { localLore: [entry('Kept', 'kept')] },
        during: { chat: { localLore: [entry('Kept', 'theirs'), entry('Theirs', 'theirs')] } },
        character: card(lua(`onButtonClick = async(function(id)
    upsertLocalLoreBook(id, 'First', 'mine', {})
    setChatVar(id, 'typed', alertInput(id, 'Question?'):await())
    upsertLocalLoreBook(id, 'Second', 'mine', {})
end)`), lua(`function onButtonClick(id)
    setChatVar(id, 'seen', tostring(#getLoreBooks(id, 'Theirs')))
end`)) },
    { id: 'others-note-wait', action: input('Hello'), later: true, during: { chat: { note: 'theirs' } }, character: card(trigger('', [
        waiting, pause(), { type: 'v2GetAuthorNote', outputVar: 'n', indent: 0 }, setvar('seen', '{{authornote}}'),
        { type: 'v2SetAuthorNote', value: '{{getvar::n}} mine', valueType: 'value', indent: 0 },
    ], 'input'), lua(`onInput = function(id) setChatVar(id, 'read', getAuthorsNote(id)) end`)) },
    { id: 'others-note-linked', action: run('press'), later: true, during: { chat: { note: 'theirs', authorNotePreset: null } },
        root: { authorNotePresets: [{ id: 'shared', name: 'Synthetic shared', text: 'Shared note.' }] },
        conversation: { note: 'abc', authorNotePreset: { id: 'shared', fingerprint: '3:1a47e90b' } }, character: card(trigger('press', [
            { type: 'v2GetAuthorNote', outputVar: 'before', indent: 0 }, waiting, pause(), { type: 'v2GetAuthorNote', outputVar: 'after', indent: 0 },
            { type: 'triggerlua', code: `press = function(id) setChatVar(id, 'read', getAuthorsNote(id)) end` },
        ])) },
    { id: 'others-note-own', action: run('press'), later: true, during: { chat: { note: 'theirs' } }, character: card(trigger('press', [
        { type: 'v2SetAuthorNote', value: 'mine', valueType: 'value', indent: 0 }, waiting, pause(),
        { type: 'v2GetAuthorNote', outputVar: 'after', indent: 0 },
    ])) },
    { id: 'others-note-same', action: run('press'), later: true, during: { chat: { note: 'theirs' } }, conversation: { note: 'same' }, character: card(
        trigger('press', [{ type: 'v2SetAuthorNote', value: 'same', valueType: 'value', indent: 0 }, waiting, pause()])) },
    // The other writer is a script itself.
    ...['', "upsertLocalLoreBook(id, 'First', 'mine', {})"].map(first => ({ id: `others-lore-pressed${first && '-own'}`, action: input('Hello'), later: true,
        during: { press: button('theirs') }, conversation: { localLore: [entry('Kept', 'kept')] }, character: card(lua(`onInput = async(function(id)
    ${first}
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    upsertLocalLoreBook(id, 'Mine', 'mine', {})
end)
function onButtonClick(id)
    upsertLocalLoreBook(id, 'Theirs', 'theirs', {})
end`)) })),
    ...['', 'first', 'same'].map(first => ({ id: `others-note-pressed${first && `-${first}`}`, action: input('Hello'), later: true,
        during: { press: run('theirs') }, conversation: { note: 'same' }, character: card(trigger('', [
            ...first ? [{ type: 'v2SetAuthorNote', value: first, valueType: 'value', indent: 0 }] : [],
            waiting, pause(), { type: 'v2GetAuthorNote', outputVar: 'n', indent: 0 },
            ...first ? [] : [{ type: 'v2SetAuthorNote', value: '{{getvar::n}} mine', valueType: 'value', indent: 0 }],
        ], 'input'), trigger('theirs', [{ type: 'v2SetAuthorNote', value: 'theirs', valueType: 'value', indent: 0 }])) })),
    // A script writes a field of the character only while it is the one the script started with.
    { id: 'others-character-button', action: button('go'), answers: ['answer'], during: { character: theirs }, character: card(lua(`onButtonClick = async(function(id)
    setBackgroundEmbedding(id, 'Mine first.')
    setChatVar(id, 'typed', alertInput(id, 'Question?'):await())
    setChatVar(id, 'read', getName(id) .. getDescription(id) .. getCharacterFirstMessage(id) .. getBackgroundEmbedding(id))
    setChatVar(id, 'cbs', cbs('{{char}} {{description}} {{previouscharchat}} {{lorebook}}'))
    setChatVar(id, 'lore', getLoreBooks(id, 'Theirs')[1].content)
    setName(id, 'Mine')
    setDescription(id, 'Mine.')
    setChatVar(id, 'written', tostring(setCharacterFirstMessage(id, 'Mine.')) .. tostring(setBackgroundEmbedding(id, 'Mine.')))
end)`), lua(`function onButtonClick(id)
    setChatVar(id, 'again', getBackgroundEmbedding(id))
    setDescription(id, getDescription(id) .. ' mine')
end`)) },
    // The user changes the fields that the script wrote, and changes them again during its next wait.
    { id: 'others-character-again', action: button('go'), later: true, during: { character: theirs, then: { character: Object.fromEntries(
        Object.entries(theirs).filter(([, value]) => typeof value === 'string').map(([field]) => [field, 'Theirs again.'])) } },
        character: card(lua(`onButtonClick = async(function(id)
    setName(id, 'Mine')
    setDescription(id, 'Mine.')
    setCharacterFirstMessage(id, 'Mine.')
    setBackgroundEmbedding(id, 'Mine.')
    setChatVar(id, 'waiting', '1')
    for round = 1, 2 do
        local first = getDescription(id)
        for i = 1, 200 do
            sleep(id, 10):await()
            if getDescription(id) ~= first then break end
        end
        setChatVar(id, 'read', getChatVar(id, 'read') .. ' ' .. getName(id) .. getDescription(id))
    end
end)`)) },
    // The script writes a field while a dialog waits, and stores it with its next wait.
    ...['button', 'trigger'].map(kind => ({ id: `others-character-dialog-${kind}`, action: kind === 'button' ? button('go') : run('press'), answers: ['answer'],
        during: { character: theirs }, character: card(kind === 'button' ? lua(dialogWrite('onButtonClick'))
            : trigger('press', [{ type: 'triggerlua', code: dialogWrite('press') }])) })),
    // A trigger goes on with its own copy of the character and writes it over the other writer's.
    { id: 'others-character-trigger', action: run('press'), later: true, during: { character: theirs }, character: card(trigger('press', [
        waiting, pause(), setvar('cbs', '{{char}} {{description}} {{previouscharchat}} {{lorebook}}'),
        { type: 'v2GetCharacterDesc', outputVar: 'desc', indent: 0 }, { type: 'v2GetReplaceGlobalNote', outputVar: 'note', indent: 0 },
        { type: 'v2GetLorebookCountNew', outputVar: 'count', indent: 0 },
        { type: 'triggerlua', code: `press = function(id)
    setChatVar(id, 'read', getName(id) .. getDescription(id) .. getCharacterFirstMessage(id) .. getBackgroundEmbedding(id))
    setChatVar(id, 'luacbs', cbs('{{char}} {{description}} {{previouscharchat}} {{lorebook}}'))
    setChatVar(id, 'lore', getLoreBooks(id, 'Theirs')[1].content)
end` },
        { type: 'v2SetReplaceGlobalNote', value: '{{getvar::note}} mine', valueType: 'value', indent: 0 },
    ])) },
    { id: 'others-character-over', action: run('press'), later: true, during: { character: theirs }, character: card(trigger('press', [
        waiting, pause(), { type: 'v2GetCharacterDesc', outputVar: 'desc', indent: 0 },
        { type: 'v2SetCharacterDesc', value: '{{getvar::desc}} mine', valueType: 'value', indent: 0 },
        { type: 'v2CreateLorebook', name: 'Mine', nameType: 'value', key: 'mine', keyType: 'value', content: 'mine', contentType: 'value',
            insertOrder: '100', insertOrderType: 'value', indent: 0 },
        setvar('cbs', '{{description}} {{lorebook}}'),
    ])) },
    // What the trigger wrote before the wait is stored by then, and the other writer's value stays over it.
    { id: 'others-character-before', action: run('press'), later: true, during: { character: theirs, persona: 'Theirs.' }, character: card(trigger('press', [
        { type: 'v2SetCharacterDesc', value: 'Mine.', valueType: 'value', indent: 0 }, { type: 'v2SetPersonaDesc', value: 'Mine.', valueType: 'value', indent: 0 },
        waiting, pause(), { type: 'v2GetCharacterDesc', outputVar: 'desc', indent: 0 }, { type: 'v2GetPersonaDesc', outputVar: 'persona', indent: 0 },
        { type: 'triggerlua', code: `press = function(id) setChatVar(id, 'read', getDescription(id) .. getPersonaDescription(id)) end` },
    ])) },
    { id: 'others-character-script', action: run('press'), later: true, during: { character: theirs }, character: card(trigger('press', [
        { type: 'triggerlua', code: `press = async(function(id)
    setDescription(id, 'Mine.')
    setName(id, 'Mine')
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'read', getName(id) .. getDescription(id))
end)` },
        { type: 'v2GetCharacterDesc', outputVar: 'desc', indent: 0 }, setvar('cbs', '{{char}} {{description}}'),
        { type: 'triggerlua', code: `press = function(id) setChatVar(id, 'again', getName(id) .. getDescription(id)) end` },
    ])) },
    { id: 'others-persona-wait', action: run('press'), later: true, during: { persona: 'Theirs.' }, character: card(trigger('press', [
        waiting, pause(), { type: 'v2GetPersonaDesc', outputVar: 'persona', indent: 0 }, setvar('cbs', '{{persona}}'),
        { type: 'triggerlua', code: `press = function(id) setChatVar(id, 'read', getPersonaDescription(id)) end` },
        { type: 'v2SetPersonaDesc', value: '{{getvar::persona}} mine', valueType: 'value', indent: 0 },
    ])) },
    // The other writer changes the field after the loop's trigger wrote it.
    { id: 'others-character-loop', action: run('press'), later: true, during: { character: theirs, persona: 'Theirs.', variables: { shared: 'theirs' } },
        character: card(trigger('press', [
            waiting, pause('0.01'), { type: 'v2SetCharacterDesc', value: 'Mine.', valueType: 'value', indent: 0 },
            { type: 'v2SetPersonaDesc', value: 'Mine.', valueType: 'value', indent: 0 }, ...until('shared', 'theirs', []),
        ])) },
    // The run's edits and new messages move onto the messages another writer leaves, so that it can go on editing them.
    { id: 'own-add-sleep-remove', action: input('Hello'), later: true, during: 'insert-before', character: card(lua(`onInput = async(function(id)
    setChat(id, 1, 'Mine.')
    addChat(id, 'char', 'Added.')
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, 0).data .. getChat(id, 2).data .. getChat(id, -1).data .. cbs('{{lastmessage}}'))
    setChat(id, 2, getChat(id, 2).data .. ' Again.')
    removeChat(id, 1)
end)`)) },
    { id: 'own-add-sleep-insert', action: input('Hello'), later: true, during: 'append', character: card(lua(`onInput = async(function(id)
    addChat(id, 'char', 'Loading.')
    setChatRole(id, 0, 'char')
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChat(id, -1, 'Added.')
    insertChat(id, 0, 'char', 'First.')
    sleep(id, 10):await()
    setChatVar(id, 'count', tostring(getChatLength(id)))
end)`)) },
    { id: 'own-edit-wait-cut', action: input('Hello'), later: true, during: 'append', character: card(trigger('', [
        ...editSecond, { type: 'impersonate', role: 'char', value: 'Added.' }, waiting, pause(),
        { type: 'v2GetMessageCount', outputVar: 'count', indent: 0 }, { type: 'v2GetLastMessage', outputVar: 'last', indent: 0 },
        setvar('cbs', '{{lastmessage}}'), { type: 'cutchat', start: '1', end: '9' },
    ], 'input')) },
    { id: 'own-add-edit-wait', action: input('Hello'), later: true, during: 'append', character: card(trigger('', [
        { type: 'impersonate', role: 'char', value: 'Loading.' }, { type: 'modifychat', index: '3', value: 'Added.' }, waiting, pause(),
        { type: 'v2GetLastMessage', outputVar: 'last', indent: 0 }, { type: 'cutchat', start: '1', end: '9' },
    ], 'input')) },
    // The button leaves every message in its place, so the typed one is still added.
    { id: 'own-edit-sleep-pressed', action: input('Hello'), later: true, during: { press: button('theirs') }, character: card(trigger('', [
        { type: 'modifychat', index: '2', value: 'Mine.' }, { type: 'triggerlua', code: `onInput = async(function(id)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    removeChat(id, 0)
    sleep(id, 1):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, -1).data)
end)` },
    ], 'input'), lua(`function onButtonClick(id)
    setChatRole(id, 0, 'user')
    setChatRole(id, -1, 'char')
end`)) },
    { id: 'own-edit-wait-gone', action: input('Hello'), later: true, during: 'remove-edited', character: card(trigger('', [
        ...editSecond, waiting, pause(), { type: 'v2GetMessageAtIndex', index: '1', indexType: 'value', outputVar: 'second', indent: 0 },
        { type: 'modifychat', index: '1', value: 'Mine.' }, { type: 'cutchat', start: '1', end: '9' },
    ], 'input')) },
    // An edit that left a message as it was is none.
    { id: 'own-same-sleep-remove', action: button('go'), later: true, during: 'edit-other', character: card(lua(`onButtonClick = async(function(id)
    setChat(id, 0, getChat(id, 0).data)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChat(id, 0).data)
    removeChat(id, 1)
end)`)) },
    // The next script and the rest of the trigger go on with them too.
    { id: 'own-trigger-script-sleep', action: run('press'), later: true, during: 'insert-before', character: card(trigger('press', [
        ...editSecond, { type: 'triggerlua', code: `press = async(function(id)
    addChat(id, 'char', 'Script.')
    setChat(id, 2, 'Script third.')
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, 2).data .. getChat(id, 3).data .. getChat(id, -1).data)
    setChat(id, 2, 'Script second.')
end)` }, { type: 'v2GetMessageCount', outputVar: 'count', indent: 0 }, { type: 'v2GetLastMessage', outputVar: 'last', indent: 0 },
        { type: 'modifychat', index: '4', value: '{{lastmessage}} Trigger.' }, { type: 'cutchat', start: '0', end: '4' },
    ])) },
    { id: 'own-button-scripts-sleep', action: button('go'), later: true, during: 'insert-before', character: card(lua(`onButtonClick = async(function(id)
    addChat(id, 'char', 'First script.')
    setChat(id, 1, 'First script second.')
end)`), lua(`onButtonClick = async(function(id)
    addChat(id, 'char', 'Second script.')
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, 2).data .. getChat(id, -2).data)
    setChat(id, 2, getChat(id, 2).data .. ' Again.')
end)`), lua(`function onButtonClick(id)
    setChatVar(id, 'last', getChatLength(id) .. getChat(id, 2).data .. getChat(id, -1).data)
    removeChat(id, 0)
end`)) },
    // A listener reads the messages the input trigger left, and what others change of them.
    { id: 'own-listener-sleep', action: input('Hello'), later: true, during: 'insert-before', character: card(
        trigger('', [...editSecond, { type: 'impersonate', role: 'char', value: 'Trigger.' }], 'input'),
        lua(`listenEdit('editInput', function(id, text)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, 0).data .. getChat(id, 2).data .. getChat(id, -1).data)
    return text .. '!'
end)`),
    ) },
    { id: 'own-listener-cut', action: input('Hello'), later: true, during: 'append', character: card(
        trigger('', [{ type: 'cutchat', start: '1', end: '9' }], 'input'),
        lua(`listenEdit('editInput', function(id, text)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, -1).data)
    return text .. '!'
end)`),
    ) },
    // Nobody else writes. The rows that the trigger left are the ones the listener's edits are over.
    { id: 'own-listener-remove', action: input('Hello'), character: card(
        trigger('', [{ type: 'cutchat', start: '0', end: '2' }], 'input'),
        lua(`listenEdit('editInput', function(id, text)
    removeChat(id, 0)
    sleep(id, 1):await()
    setChat(id, -1, 'Mine.')
    return text .. '!'
end)`),
    ) },
    { id: 'own-listener-full', action: input('Hello'), character: card(
        trigger('', [{ type: 'cutchat', start: '1', end: '9' }, { type: 'impersonate', role: 'char', value: 'Trigger.' }], 'input'),
        lua(`listenEdit('editInput', function(id, text)
    local all = getFullChat(id)
    table.insert(all, 1, { role = 'user', data = 'Listener.' })
    setFullChat(id, all)
    sleep(id, 1):await()
    setChat(id, -1, getChat(id, -1).data .. ' Mine.')
    return text .. '!'
end)`),
    ) },
    // Stored entries can lack a text, which a script reads as an empty one.
    ...[
        ['read', ''],
        ['local', `upsertLocalLoreBook(id, 'Mine', 'mine', {})`],
        ['local-unnamed', `upsertLocalLoreBook(id, '', 'mine', {})`],
    ].map(([name, write]) => ({ id: `lacking-lore-${name}`, action: button('go'), later: true, during: 'variable', ...lacking,
        character: { ...lacking.character, ...card(lua(`onButtonClick = async(function(id)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    local seen = {}
    for _, name in ipairs({ 'key', 'secondkey', 'content', '' }) do
        for _, entry in ipairs(getLoreBooks(id, name)) do
            table.insert(seen, table.concat({ tostring(entry.comment), tostring(entry.key), tostring(entry.secondkey), tostring(entry.content) }, '|'))
        end
    end
    setChatVar(id, 'seen', table.concat(seen, ' '))
    ${write}
end)`)) } })),
    { id: 'lacking-lore-global', action: run('press'), later: true, during: 'variable', ...lacking, character: { ...lacking.character, ...card(
        trigger('press', [waiting, pause(), { type: 'v2CreateLorebook', name: 'Mine', nameType: 'value', key: 'mine', keyType: 'value', content: 'mine',
            contentType: 'value', insertOrder: '100', insertOrderType: 'value', indent: 0 }])) } },
    // Once a script wrote the note or the lorebook, it counts messages in the list it had then.
    { id: 'own-note-wait-edit', action: input('Hello'), later: true, during: 'insert-before', character: card(trigger('', [
        { type: 'v2SetAuthorNote', value: 'My note.', valueType: 'value', indent: 0 }, waiting, pause(),
        { type: 'v2GetMessageCount', outputVar: 'count', indent: 0 }, { type: 'modifychat', index: '0', value: 'Mine.' },
    ], 'input')) },
    { id: 'own-listener-note', action: input('Hello'), later: true, during: 'insert-before', character: card(
        trigger('', [{ type: 'v2SetAuthorNote', value: 'My note.', valueType: 'value', indent: 0 }], 'input'),
        lua(`listenEdit('editInput', function(id, text)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, 0).data)
    setChat(id, 0, 'Mine.')
    return text .. '!'
end)`),
    ) },
    { id: 'own-lore-sleep-edit', action: button('go'), later: true, during: 'remove-edited', character: card(lua(`onButtonClick = async(function(id)
    upsertLocalLoreBook(id, 'Mine', 'mine', {})
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, 1).data)
    setChat(id, 2, 'Mine.')
end)`)) },
    // An edit that moves messages keeps the run at the ones it knew, and is refused.
    { id: 'own-remove-sleep', action: button('go'), later: true, during: 'append', character: card(lua(`onButtonClick = async(function(id)
    removeChat(id, 0)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, -1).data)
    addChat(id, 'char', 'Added.')
end)`)) },
    { id: 'own-full-sleep', action: button('go'), later: true, during: 'append', character: card(lua(`onButtonClick = async(function(id)
    local all = getFullChat(id)
    all[1].data = 'Mine.'
    setFullChat(id, all)
    setChatVar(id, 'waiting', '1')
    sleep(id, 400):await()
    setChatVar(id, 'seen', getChatLength(id) .. getChat(id, -1).data)
    all[2].data = 'Mine too.'
    setFullChat(id, all)
end)`)) },
    // Each field keeps the last of its writes, also where a wait or another message edit lies between them.
    { id: 'trigger-lore-loop', action: run('press'), character: { ...card(trigger('press', [
        { type: 'v2SetVar', operator: '=', var: 'i', valueType: 'value', value: '0', indent: 0 },
        { type: 'v2LoopNTimes', value: '12', valueType: 'value', indent: 0 },
        { type: 'v2SetLorebookAlwaysActive', index: 'i', indexType: 'var', value: true, indent: 1 },
        { type: 'v2SetVar', operator: '+=', var: 'i', valueType: 'value', value: '1', indent: 1 },
        { type: 'v2EndIndent', indent: 1, endOfLoop: true },
    ])), globalLore: lore(12, 'Quiet docks.') } },
    { id: 'trigger-repeated-writes', action: run('press'), character: card(trigger('press', [
        setvar('a', '1'), setvar('b', '1'), setvar('a', '2'),
        { type: 'v2SetCharacterDesc', value: 'First.', valueType: 'value', indent: 0 },
        { type: 'v2SetReplaceGlobalNote', value: 'First.', valueType: 'value', indent: 0 },
        { type: 'v2SetPersonaDesc', value: 'First.', valueType: 'value', indent: 0 },
        { type: 'v2SetAuthorNote', value: 'First.', valueType: 'value', indent: 0 },
        { type: 'modifychat', index: '0', value: 'First.' }, { type: 'modifychat', index: '2', value: 'First.' },
        { type: 'cutchat', start: '1', end: '3' },
        { type: 'modifychat', index: '0', value: 'Second.' }, { type: 'modifychat', index: '1', value: 'Second.' },
        { type: 'modifychat', index: '1', value: 'Third.' },
        { type: 'v2SetCharacterDesc', value: 'Second.', valueType: 'value', indent: 0 },
        { type: 'v2SetReplaceGlobalNote', value: 'Second.', valueType: 'value', indent: 0 },
        pause('0.01'), setvar('a', '3'),
        { type: 'v2SetPersonaDesc', value: 'Second.', valueType: 'value', indent: 0 },
        { type: 'v2SetAuthorNote', value: 'Second.', valueType: 'value', indent: 0 },
        { type: 'v2SetCharacterDesc', value: 'Third.', valueType: 'value', indent: 0 }, setvar('a', '4'),
    ])) },
    ...[['', "'1'"], ['-twice', "'1', '2'"], ['-again', "'1'", 'sleep(id, 10):await()'], ['-failed', "'1'", "error('Synthetic failure')"]].flatMap(([name, ...body]) => [
        { id: `back-button${name}`, action: button('go'), ...flagged(lua(`onButtonClick = async(function(id)${back(...body)}end)`)) },
        { id: `back-form${name}`, action: form('order', {}), ...flagged(lua(`onFormSubmit = async(function(id)${back(...body)}end)`)) },
        { id: `back-press-script${name}`, action: run('press'), ...flagged(trigger('press', [{ type: 'triggerlua', code: `press = async(function(id)${back(...body)}end)` }])) },
        { id: `back-input-script${name}`, action: input('Hello'), ...flagged(lua(`onInput = async(function(id)${back(...body)}end)`)) },
        { id: `back-input-listener${name}`, action: input('Hello'), ...flagged(lua(`listenEdit('editInput', function(id, text)${back(...body)}    return text\nend)`)) },
    ]),
    ...[['press', 'manual', run('press')], ['', 'input', input('Hello')]].flatMap(([name, type, action]) => [['1'], ['1', '2']].map(values => (
        { id: `back-${name || 'input'}-trigger${values.length === 1 ? '' : '-twice'}`, action, ...flagged(trigger(name, turned(...values), type)) }))),
    ...['', 'sleep(id, 200):await()'].map(tail => ({ id: `back-input-stop${tail && '-again'}`, action: input('Hello'), during: 'stop', later: true,
        ...flagged(lua(`onInput = async(function(id)${back("'1'", tail, "setChatVar(id, 'waiting', '1') sleep(id, 200):await()")}end)`)) })),
    { id: 'button-repeated-writes', action: button('go'), character: card(lua(`onButtonClick = async(function(id)
    setChatVar(id, 'a', '1')
    setChatVar(id, 'b', '1')
    setChatVar(id, 'a', '2')
    setDescription(id, 'First.')
    setName(id, 'First')
    upsertLocalLoreBook(id, 'topic', 'first', {})
    setChat(id, 0, 'First.')
    setChat(id, 0, 'Second.')
    insertChat(id, 0, 'char', 'Inserted.')
    setChat(id, 0, 'Inserted second.')
    setChat(id, 1, 'Third.')
    upsertLocalLoreBook(id, 'topic', 'second', {})
    setDescription(id, 'Second.')
    sleep(id, 10):await()
    setChatVar(id, 'a', getChatVar(id, 'a') .. '3')
    setChatVar(id, 'a', getChatVar(id, 'a') .. '4')
    setDescription(id, getDescription(id) .. ' Third.')
    upsertLocalLoreBook(id, 'other', 'third', {})
    setChat(id, 1, getChat(id, 1).data .. ' Fourth.')
end)`), lua(`function onButtonClick(id)
    setChatVar(id, 'a', getChatVar(id, 'a') .. ':second')
    setChat(id, 1, getChat(id, 1).data .. ' Fifth.')
    setDescription(id, getDescription(id) .. ' Fourth.')
end`)) },
]

writeFileSync(`${out}/run.cases.json`, JSON.stringify({ schema: 1, base, cases }, null, 2) + '\n')
