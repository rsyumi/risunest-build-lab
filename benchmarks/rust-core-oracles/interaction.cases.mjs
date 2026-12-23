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

// `answers` close the dialogs that wait for one, in order. `during` changes the conversation while the first of them is
// open. `replies` answer the model requests.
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
]

writeFileSync(`${out}/run.cases.json`, JSON.stringify({ schema: 1, base, cases }, null, 2) + '\n')
