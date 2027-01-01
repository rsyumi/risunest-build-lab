// Writes tests/fixtures/rust-core/reply-edits/send.cases.json, sends whose output trigger changes other messages than
// the reply (`reply-edits.oracle.test.ts`). Each case overrides the Ollama baseline
// (`tests/fixtures/native-generation/ollama-text.json`): `root`, `preset`, `character` and `conversation` are merged into
// it and `messages` replaces its messages. `effects` are the effects of one output trigger, `start` those of one start
// trigger, `lua` the code of one more, and `pressed` the effects of a button that the person presses while the first
// answer is awaited, or with `during: 'wait'` once a trigger of the send stored the variable `waiting` and waits. With
// `during: 'toggle'` the person switches the toggle `go` of the sidebar at that moment instead, and with an object
// `{ chat, character, persona, variables }` edits those fields in the page. `records: true` also records the stored
// lorebooks and character texts.
// `replies` are the synthetic provider's answers in request order: `{ content }` from Ollama, `{ stream }` as Ollama
// content chunks with streaming on, or `{ multiline }` as OpenAI choices. Add cases here, run
// `node benchmarks/rust-core-oracles/reply-edits.cases.mjs`, then regenerate the expected file with RUST_CORE_ORACLE_WRITE=1.
import { writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const cases = []
const add = (id, values) => cases.push({ id, messages: history, ...values })
const history = [
    { role: 'user', data: 'First question.', chatId: 'message-a', time: 100, syntheticField: { kept: [1, 'two'] } },
    { role: 'char', data: 'First answer.', chatId: 'message-b', saying: 'character', time: 200 },
    { role: 'user', data: 'Second question.', chatId: 'message-c', time: 300 },
]
const continued = [...history, { role: 'char', data: 'Unfinished', chatId: 'message-d', saying: 'character', time: 400 }]
const reply = { content: 'Synthetic reply.' }
const value = (key, text) => ({ [key]: text, [`${key}Type`]: 'value' })
const cut = (start, end) => ({ type: 'v2CutChat', ...value('start', start), ...value('end', end), indent: 0 })
const say = (role, text) => ({ type: 'v2Impersonate', role, ...value('value', text), indent: 0 })
const modify = (index, text) => ({ type: 'v2ModifyChat', ...value('index', index), ...value('value', text), indent: 0 })
const note = (text) => ({ type: 'v2SetAuthorNote', ...value('value', text), indent: 0 })
const set = (name, text) => ({ type: 'v2SetVar', var: name, operator: '=', ...value('value', text), indent: 0 })
const command = (text) => ({ type: 'v2Command', ...value('value', text), indent: 0 })
const count = (name) => ({ type: 'v2GetMessageCount', outputVar: name, indent: 0 })
const last = (name) => ({ type: 'v2GetLastMessage', outputVar: name, indent: 0 })
const fail = { type: 'extractRegex', value: 'Synthetic', regex: '^matches nothing$', flags: '', result: '$0', inputVar: 'never' }

add('note', { effects: [note('A note from the reply.'), { type: 'v2GetAuthorNote', outputVar: 'read', indent: 0 }], replies: [reply] })
add('note-twice', { effects: [note('First note.'), note('Second note, {{user}}.')], replies: [reply] })
// The chat holds an old copy of a shared note. Writing the same text still makes it the chat's own.
add('note-linked', { root: { authorNotePresets: [{ id: 'shared', name: 'Synthetic shared', text: 'Shared note.' }] },
    conversation: { note: 'abc', authorNotePreset: { id: 'shared', fingerprint: '3:1a47e90b' } }, effects: [
        { type: 'v2GetAuthorNote', outputVar: 'before', indent: 0 }, set('cbsBefore', '{{authornote}}'), note('abc'),
        { type: 'v2GetAuthorNote', outputVar: 'after', indent: 0 }, set('cbsAfter', '{{authornote}}')], replies: [reply] })
add('note-then-error', { character: { lowLevelAccess: true }, effects: [note('Kept note.'), set('kept', 'yes'), fail], replies: [reply] })
add('cut-before', { effects: [cut('1', '4'), count('rows')], replies: [reply] })
add('cut-before-relative', { effects: [cut('-2', 'null')], replies: [reply] })
add('cut-reply', { effects: [cut('0', '3'), last('seen')], replies: [reply] })
add('cut-everything', { effects: [cut('0', '0')], replies: [reply] })
add('append-user', { effects: [say('user', 'Appended question.')], replies: [reply] })
add('append-char', { effects: [say('char', 'Appended answer.'), last('seen')], replies: [reply] })
add('append-then-cut', { effects: [say('user', 'Appended question.'), cut('2', '5'), set('moved', 'yes'), note('Moved note.')], replies: [reply] })
add('append-twice-cut-reply', { effects: [say('user', 'One.'), say('char', 'Two.'), cut('4', '6')], replies: [reply] })
add('modify-around-cut', { effects: [modify('0', 'Edited first.'), modify('3', 'Edited reply.'), cut('1', '4'), modify('0', 'Edited answer.')], replies: [reply] })
add('v1-cut-impersonate', { character: { triggerscript: [{ comment: '', type: 'output', conditions: [], effect: [
    { type: 'impersonate', role: 'char', value: 'Old effect.' }, { type: 'cutchat', start: '1', end: '5' }] }] }, replies: [reply] })
add('append-then-error', { character: { lowLevelAccess: true }, effects: [say('user', 'Dropped.'), cut('2', '5'), set('kept', 'yes'), fail], replies: [reply] })
add('append-resend', { character: { lowLevelAccess: true }, effects: [
    { type: 'v2If', source: 'asked', condition: '=', targetType: 'value', target: 'null', indent: 0 },
    { ...set('asked', 'yes'), indent: 1 }, { ...say('user', 'Asked by the trigger.'), indent: 1 },
    { type: 'v2SendAIprompt', indent: 1 }, { type: 'v2EndIndent', indent: 1, endOfLoop: false }],
replies: [reply, { content: 'Second reply.' }] })
add('igp-after-append', { root: { igpPrompt: '<|im_start|>user\nSummarize {{lastmessage}}<|im_end|>' }, preset: { subModel: 'ollama-hosted' }, effects: [say('user', 'Appended question.')], replies: [reply, { content: ' <status>' }] })
add('auto-continue-after-append', { root: { autoContinueChat: true }, effects: [
    { type: 'v2If', source: 'asked', condition: '=', targetType: 'value', target: 'null', indent: 0 },
    { ...set('asked', 'yes'), indent: 1 }, { ...say('char', 'Appended answer'), indent: 1 }, { type: 'v2EndIndent', indent: 1, endOfLoop: false }],
replies: [{ content: 'Unfinished reply' }, { content: ' and its end.' }] })
add('auto-continue-after-cut', { root: { autoContinueChat: true }, effects: [
    { type: 'v2If', source: 'asked', condition: '=', targetType: 'value', target: 'null', indent: 0 },
    { ...set('asked', 'yes'), indent: 1 }, { ...cut('1', '4'), indent: 1 }, { type: 'v2EndIndent', indent: 1, endOfLoop: false }],
replies: [{ content: 'Unfinished reply' }, { content: ' and its end.' }] })

// The scripts before each request change the messages, and the second request goes on from the last one.
const started = { root: { autoContinueChat: true }, start: [say('char', 'Begun')], replies: [{ content: 'Unfinished reply' }, { content: ' and its end.' }] }
add('auto-continue-started', started)
add('auto-continue-started-front', { ...started, start: [], lua: `onStart = async(function(id)\ninsertChat(id, 0, 'user', 'Begun.')\nend)` })
add('auto-continue-started-cut', { ...started, start: [cut('1', '9')] })
add('auto-continue-started-request', { ...started, start: [], lua: `listenEdit('editRequest', function(id, value)\naddChat(id, 'char', 'Begun')\nreturn value\nend)` })
add('auto-continue-started-stream', { ...started, replies: [{ stream: ['Unfinished ', 'reply'] }, { stream: [' and its ', 'end.'] }] })

add('continue-cut-before', { continue: true, messages: continued, effects: [cut('2', '4')], replies: [{ content: ' answer.' }] })
add('continue-append', { continue: true, messages: continued, effects: [say('user', 'Appended question.')], replies: [{ content: ' answer.' }] })
add('continue-cut-reply', { continue: true, messages: continued, effects: [cut('0', '3')], replies: [{ content: ' answer.' }] })

add('choices-append-cut', { effects: [say('user', 'Appended question.'), cut('1', '5')], replies: [{ multiline: ['First choice.', 'Second choice.'] }] })

add('stream-append-cut', { effects: [say('user', 'Appended question.'), cut('1', '5')], replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('stream-cut-reply', { effects: [cut('0', '3')], replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('stream-continue-cut', { continue: true, messages: continued, effects: [cut('1', '4')], replies: [{ stream: [' answer', '.'] }] })
add('stream-continue-append', { continue: true, messages: continued, effects: [say('user', 'Appended question.')], replies: [{ stream: [' answer', '.'] }] })

const lua = (body) => `onOutput = async(function(id)\n${body}\nend)`
add('lua-role', { lua: lua("setChatRole(id, 0, 'char') setChatRole(id, -1, 'user')"), replies: [reply] })
add('lua-add-remove', { lua: lua("addChat(id, 'user', 'Added.') removeChat(id, 1)"), replies: [reply] })
add('lua-insert-before', { lua: lua("insertChat(id, 1, 'char', 'Inserted.') setChat(id, 0, 'Edited.')"), replies: [reply] })
add('lua-insert-tail', { lua: lua("insertChat(id, 3, 'user', 'Before the reply.') setChatVar(id, 'length', tostring(getChatLength(id)))"), replies: [reply] })
add('lua-cut', { lua: lua("cutChat(id, 2, 4)"), replies: [reply] })
add('lua-remove-reply', { lua: lua("removeChat(id, 3) setChatVar(id, 'removed', 'yes')"), replies: [reply] })
add('lua-reorder', { lua: lua("local chat = getFullChat(id) setFullChat(id, { chat[4], { role = 'user', data = 'New row.' }, chat[1] })"), replies: [reply] })
add('lua-full-chat-edit', { lua: lua("local chat = getFullChat(id) chat[1].data = 'Edited.' chat[4].data = chat[4].data .. ' More.' setFullChat(id, chat)"), replies: [reply] })
add('lua-full-chat-drops-reply', { lua: lua("local chat = getFullChat(id) setFullChat(id, { chat[1], chat[2] })"), replies: [reply] })
add('lua-append-then-error', { lua: lua("addChat(id, 'user', 'Added.') error('Synthetic failure')"), replies: [reply] })
add('lua-continue-insert', { continue: true, messages: continued, lua: lua("insertChat(id, 0, 'user', 'First row.')"), replies: [{ content: ' answer.' }] })
add('lua-then-effects', { lua: lua("addChat(id, 'user', 'Added.')"), effects: [cut('1', '5'), count('rows')], replies: [reply] })

// A listener runs on the text of a reply that no message holds yet, except a stream's.
const listen = (body) => `listenEdit('editOutput', function(id, value)\n${body}\nreturn value .. ' Heard.'\nend)`
const full = "if value == 'Synthetic reply.' then"
// A slash command writes the stored chat beside the copy the trigger reads.
add('command-send', { effects: [count('before'), command('/send Added by a command.'), count('after'), last('seen')], replies: [reply] })
add('command-send-as', { effects: [command('/sendas Said by a command. | /send Asked by a command.'), last('seen')], replies: [reply] })
add('command-comment', { effects: [command('/comment A remark.'), last('seen')], replies: [reply] })
add('command-cut-before', { effects: [command('/cut 0'), count('rows'), last('seen')], replies: [reply] })
add('command-cut-reply', { effects: [command('/cut 3'), set('ran', 'yes')], replies: [reply] })
add('command-del', { effects: [command('/del 2'), count('rows')], replies: [reply] })
add('command-stream-send', { effects: [command('/send Added by a command.'), count('after')], replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('listen-text', { lua: listen("setChat(id, 0, 'Edited.')"), replies: [reply] })
add('listen-role', { lua: listen("setChatRole(id, 0, 'char')"), replies: [reply] })
add('listen-add', { lua: listen("addChat(id, 'user', 'Added.')"), replies: [reply] })
add('listen-insert-before', { lua: listen("insertChat(id, 0, 'char', 'Inserted.') setChat(id, 1, 'Edited.')"), replies: [reply] })
add('listen-remove', { lua: listen("removeChat(id, 0)"), replies: [reply] })
add('listen-remove-tail', { lua: listen("removeChat(id, -1)"), replies: [reply] })
add('listen-cut', { lua: listen("cutChat(id, 1, 3)"), replies: [reply] })
add('listen-cut-everything', { lua: listen("cutChat(id, 0, 0)"), replies: [reply] })
add('listen-full-chat', { lua: listen("local chat = getFullChat(id) setFullChat(id, { chat[3], { role = 'char', data = 'New row.' } })"), replies: [reply] })
add('listen-add-then-error', { lua: listen("addChat(id, 'user', 'Added.') error('Synthetic failure')"), replies: [reply] })
add('listen-add-then-effects', { lua: listen("addChat(id, 'user', 'Added.')"), effects: [cut('1', '5'), count('rows')], replies: [reply] })
add('listen-add-then-script', { lua: `${listen("addChat(id, 'user', 'Added.')")}\nonOutput = async(function(id)\nsetChatVar(id, 'length', tostring(getChatLength(id))) removeChat(id, 0)\nend)`, replies: [reply] })
add('listen-choices-add', { lua: listen("addChat(id, 'user', 'After ' .. value)"), replies: [{ multiline: ['First choice.', 'Second choice.'] }] })
add('listen-choices-second-cut', { lua: listen("if value == 'Second choice.' then cutChat(id, 1, 9) end"), replies: [{ multiline: ['First choice.', 'Second choice.'] }] })
add('listen-choices-second-removes-reply', { lua: listen("if value == 'Second choice.' then removeChat(id, -1) end"), replies: [{ multiline: ['First choice.', 'Second choice.'] }] })
add('listen-continue-insert', { continue: true, messages: continued, lua: listen("insertChat(id, 0, 'user', 'Inserted.')"), replies: [{ content: ' answer.' }] })
add('listen-continue-add', { continue: true, messages: continued, lua: listen("addChat(id, 'user', 'Added.')"), replies: [{ content: ' answer.' }] })
add('listen-continue-remove-tail', { continue: true, messages: continued, lua: listen("removeChat(id, 3)"), replies: [{ content: ' answer.' }] })
add('listen-stream-add', { lua: listen(`${full} addChat(id, 'user', 'Added.') end`), replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('listen-stream-cut', { lua: listen(`${full} cutChat(id, 1, 9) end`), replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('listen-stream-remove-reply', { lua: listen(`${full} removeChat(id, -1) end`), replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('listen-stream-continue-insert', { continue: true, messages: continued, lua: listen("if value == 'Unfinished answer.' then insertChat(id, 0, 'user', 'Inserted.') end"), replies: [{ stream: [' answer', '.'] }] })

// Another candidate of the last answer holds what the send adds behind its reply, up to the last answer among it.
const candidate = { reroll: true, messages: [...history, { role: 'char', data: 'Original.', chatId: 'message-d' }], replies: [reply] }
const [asked, said] = [say('user', 'Asked.'), say('char', 'Said.')]
const multiline = [{ multiline: ['First choice.', 'Second choice.'] }]
for (const [name, effects, more] of [['char', [said]], ['user', [asked]], ['char-user', [said, asked]], ['user-char', [asked, said]],
    ['remark', [command('/comment A remark.')]], ['edited', [said, modify('-1', 'Edited.'), modify('0', 'Edited first.')]], ['cut', [cut('2', '5'), said]],
    ['char-wait', [said, { type: 'v2Wait', ...value('value', '0.02'), indent: 0 }, say('char', 'Said later.')]], ['stream', [said], { replies: [{ stream: ['Synthetic ', 'reply.'] }] }],
    ['choices', [asked, said, asked], { replies: multiline }]]) {
    add(`output-reroll-${name}`, { ...candidate, effects, ...more })
}
add('output-reroll-chosen', { ...candidate, effects: [said], messages: [...history, { role: 'char', data: 'Original.', chatId: 'message-d', responseVariants: { groupId: 'message-d', selectedId: 'second',
    candidates: ['First.', 'Original.', 'Third.'].map((data, index) => ({ id: ['first', 'second', 'third'][index], messages: [{ role: 'char', data, chatId: `candidate-${index}` }] })) } }] })
// Messages between the question and the reply belong to the candidate when they were there before the reply.
add('output-reroll-before', { ...candidate, lua: lua("insertChat(id, 3, 'char', 'Inserted.') addChat(id, 'char', 'Added.')") })
add('output-reroll-listener', { ...candidate, lua: listen("addChat(id, 'char', 'Added.')"), effects: [said] })
add('output-reroll-listener-before', { ...candidate, lua: `${listen("addChat(id, 'char', 'Added.')")}\n${lua("insertChat(id, 3, 'char', 'Inserted.')")}` })
add('output-reroll-listener-front', { ...candidate, lua: listen("insertChat(id, 0, 'char', 'Added.')"), effects: [said] })
add('output-reroll-listener-stream', { ...candidate, lua: listen(`${full} addChat(id, 'char', 'Added.') end`), replies: [{ stream: ['Synthetic ', 'reply.'] }] })
add('output-reroll-listener-choices', { ...candidate, lua: listen("addChat(id, 'char', 'After ' .. value)"), effects: [said], replies: multiline })
add('output-reroll-begun-moved', { ...candidate, start: [say('char', 'Begun.')], lua: lua('local chat = getFullChat(id) setFullChat(id, { chat[1], chat[2], chat[3], chat[5], chat[4] })') })
const unfinished = { ...candidate, root: { autoContinueChat: true }, replies: [{ content: 'Unfinished reply' }, { content: ' and its end.' }], effects: [
    { type: 'v2If', source: 'asked', condition: '=', targetType: 'value', target: 'null', indent: 0 },
    { ...set('asked', 'yes'), indent: 1 }, { ...say('char', 'Said'), indent: 1 }, { type: 'v2EndIndent', indent: 1, endOfLoop: false }] }
add('output-reroll-continue', unfinished)
add('output-reroll-continue-twice', { ...unfinished, replies: [{ content: 'Unfinished reply' }, { content: ' and its middle' }, { content: ' and its end.' }] })
add('output-reroll-begun-continue', { ...candidate, ...started })
add('output-reroll-begun-continue-request', { ...candidate, ...started, start: [], lua: `listenEdit('editRequest', function(id, value)\naddChat(id, 'char', 'Begun')\nreturn value\nend)` })
add('output-reroll-begun-continue-stream', { ...candidate, ...started, replies: [{ stream: ['Unfinished ', 'reply'] }, { stream: [' and its ', 'end.'] }] })

add('pressed-append', { pressed: [say('user', 'Added by a button.'), set('pressed', 'yes')], effects: [count('rows'), last('seen')], replies: [reply] })
add('pressed-continue-append', { continue: true, messages: continued, pressed: [say('user', 'Added by a button.')], replies: [{ content: ' answer.' }] })
add('pressed-edit-cut', { pressed: [modify('0', 'Edited by a button.'), cut('0', '1')], effects: [count('rows')], replies: [{ stream: ['Synthetic ', 'reply.'] }] })

const waiting = [set('waiting', 'yes'), { type: 'v2Wait', ...value('value', '0.02'), indent: 0 }]
/** Loops until the variable `name` has the value, and gives up after `rounds`. Without a wait in the loop only the pause of a long one lets others go on. */
const until = (name, text, body = [], rounds = '100', wait = [{ type: 'v2Wait', ...value('value', '0.05'), indent: 1 }]) => [
    { type: 'v2LoopNTimes', ...value('value', rounds), indent: 0 }, ...wait, ...body.map((effect) => ({ ...effect, indent: 1 })),
    { type: 'v2IfAdvanced', condition: '=', source: name, sourceType: 'var', ...value('target', text), indent: 1 },
    { type: 'v2BreakLoop', indent: 2 }, { type: 'v2EndIndent', indent: 2 }, { type: 'v2EndIndent', indent: 1, endOfLoop: true },
]
const seen = (name) => set('seen', `{{getvar::${name}}}`)
const pick = [set('picked', 'yes'), set('shared', 'theirs')]
const added = [say('user', 'Added by a button.')]
const once = (entry, body) => `${entry} = async(function(id)
    setChatVar(id, 'waiting', 'yes')
    for i = 1, 100 do
        sleep(id, 50):await()
        ${body}
    end
end)`
for (const [mode, effects, entry] of [['start', 'start', 'onStart'], ['output', 'effects', 'onOutput']]) {
    add(`${mode}-wait-variable`, { during: 'wait', pressed: pick, replies: [reply],
        [effects]: [set('shared', 'mine'), ...waiting, ...until('picked', 'yes'), seen('picked'), set('after', '{{getvar::shared}}')] })
    add(`${mode}-wait-message`, { during: 'wait', pressed: added, replies: [reply],
        [effects]: [...waiting, ...until('last', 'Added by a button.', [last('last')]), seen('last'), count('rows')] })
    add(`${mode}-wait-loop-pause`, { during: 'wait', pressed: pick, replies: [reply],
        [effects]: [...waiting, ...until('picked', 'yes', [], '200000', []), seen('picked')] })
    // The button answers with what the trigger wrote before it waited.
    add(`${mode}-wait-answer`, { during: 'wait', pressed: [set('picked', '{{getvar::asked}}')], replies: [reply],
        [effects]: [set('asked', 'question'), ...waiting, ...until('picked', 'question'), seen('picked')] })
    add(`${mode}-wait-message-edit`, { during: 'wait', pressed: added, replies: [reply],
        [effects]: [...waiting, ...until('last', 'Added by a button.', [last('last')]), modify('1', 'Edited after the wait.'), cut('1', '9'), count('rows')] })
    add(`${mode}-wait-message-pause`, { during: 'wait', pressed: added, replies: [reply],
        [effects]: [...waiting, ...until('last', 'Added by a button.', [last('last')], '200000', []), seen('last')] })
    add(`${mode}-wait-script`, { during: 'wait', pressed: pick, replies: [reply],
        lua: once(entry, `if getChatVar(id, 'picked') == 'yes' then setChatVar(id, 'seen', cbs('{{getvar::shared}}')) break end`) })
    add(`${mode}-wait-script-message`, { during: 'wait', pressed: added, replies: [reply],
        lua: once(entry, `if getChat(id, -1).data == 'Added by a button.' then setChat(id, 0, 'Edited after the wait.') setChatVar(id, 'seen', cbs('{{lastmessage}}')) break end`) })
    add(`${mode}-wait-toggle`, { during: 'toggle', replies: [reply],
        [effects]: [...waiting, ...until('on', '1', [set('on', '{{getglobalvar::toggle_go}}')]), seen('on')] })
}
// Other writers change the fields that scripts and triggers write.
// The store returns the fields of an entry in this order.
const entry = (name, text) => ({ alwaysActive: false, comment: name, content: text, insertorder: 100, key: name.toLowerCase(), mode: 'normal', secondkey: '', selective: false })
const lacking = (owner) => ['key', 'secondkey', 'comment', 'content'].map((text) => {
    const { [text]: _, ...rest } = { alwaysActive: false, bookVersion: 2, comment: text, content: `${owner} ${text}`, insertorder: 100, key: `${owner}-${text}`,
        mode: 'normal', secondkey: 'second', selective: false }
    return rest
})
const texts = { name: 'Their name', desc: 'Their description.', firstMessage: 'Their greeting.', replaceGlobalNote: 'Their global note.', backgroundHTML: 'Their page.' }
const theirs = { chat: { note: 'Their note.', localLore: [entry('Theirs', 'theirs')] }, character: { ...texts, globalLore: [entry('Their shared', 'theirs')] },
    persona: 'Their persona.', variables: { picked: 'yes' } }
const script = (code) => ({ type: 'triggerlua', code, indent: 0 })
const write = (type, text) => ({ type, ...value('value', text), indent: 0 })
const readFields = [{ type: 'v2GetAuthorNote', outputVar: 'note', indent: 0 }, { type: 'v2GetCharacterDesc', outputVar: 'desc', indent: 0 },
    { type: 'v2GetPersonaDesc', outputVar: 'persona', indent: 0 }, { type: 'v2GetReplaceGlobalNote', outputVar: 'global', indent: 0 },
    { type: 'v2GetLorebookCountNew', outputVar: 'count', indent: 0 }]
const writeFields = (text) => [note(text('note')), write('v2SetCharacterDesc', text('desc')), write('v2SetPersonaDesc', text('persona')),
    write('v2SetReplaceGlobalNote', text('global'))]
const extend = (text) => [...readFields, ...writeFields((name) => `{{getvar::${name}}} ${text}`).slice(1),
    { type: 'v2CreateLorebook', ...value('name', text), ...value('key', text), ...value('content', text), ...value('insertOrder', '100'), indent: 0 }]
const local = { conversation: { localLore: [entry('Kept', 'kept')], note: 'Old note.' }, records: true, replies: [reply] }
const presser = (code) => [script(`_G['Synthetic button'] = async(function(id) ${code} setChatVar(id, 'picked', 'yes') end)`)]
const picked = (body) => `if getChatVar(id, 'picked') == 'yes' then ${body} break end`
for (const [mode, effects, entryPoint] of [['start', 'start', 'onStart'], ['output', 'effects', 'onOutput']]) {
    const after = (body) => once(entryPoint, picked(body))
    const before = (first, body) => after(body).replace("setChatVar(id, 'waiting'", () => `${first}\n    setChatVar(id, 'waiting'`)
    // The script puts the greeting after the first message of each role.
    const greeting = mode === 'start' && { character: { customscript: [{ comment: '', in: '(Their|Synthetic) greeting', out: '@@repeat_back end', type: 'editprocess' }] } }
    // A listener of the request reads the character after the start trigger, whose own copy is gone.
    add(`${mode}-wait-fields`, { ...local, during: theirs, ...(mode === 'start' && { lua: `listenEdit('editRequest', function(id, value)
    setChatVar(id, 'later', table.concat({ getDescription(id), getPersonaDescription(id), cbs('{{description}} {{persona}} {{lorebook}}') }, ' '))
    return value
end)` }), ...greeting,
    [effects]: [...waiting, ...until('picked', 'yes'), ...readFields,
        set('cbs', '{{char}} {{description}} {{persona}} {{authornote}} {{previouscharchat}} {{lorebook}}'),
        script(`${entryPoint} = function(id)
    setChatVar(id, 'read', table.concat({ getName(id), getDescription(id), getPersonaDescription(id), getAuthorsNote(id), getCharacterFirstMessage(id),
        getBackgroundEmbedding(id), getLoreBooks(id, 'Theirs')[1].content, getLoreBooks(id, 'Their shared')[1].content }, ' '))
    setChatVar(id, 'macros', cbs('{{char}} {{description}} {{persona}} {{authornote}} {{lorebook}}'))
end`)] })
    add(`${mode}-wait-fields-over`, { ...local, during: theirs, [effects]: [...waiting, ...until('picked', 'yes'), ...readFields,
        ...writeFields((name) => `{{getvar::${name}}} mine`)] })
    add(`${mode}-wait-fields-own`, { ...local, during: theirs, ...greeting, [effects]: [...writeFields((name) => `Mine for ${name}.`), ...waiting, ...until('picked', 'yes'),
        ...readFields] })
    // The button goes on from what the trigger or its script wrote before the wait.
    add(`${mode}-wait-fields-extended`, { ...local, during: 'wait', pressed: [...extend('theirs'), ...pick],
        [effects]: [...extend('mine'), ...waiting, ...until('picked', 'yes'), ...readFields] })
    add(`${mode}-wait-script-extended`, { ...local, during: 'wait', pressed: presser("setDescription(id, getDescription(id) .. ' theirs')"),
        lua: before("setDescription(id, 'mine') setBackgroundEmbedding(id, 'mine')",
            "setChatVar(id, 'read', getDescription(id)) setBackgroundEmbedding(id, getBackgroundEmbedding(id) .. ' again')") })
    // One field changes while the first script waits, and the next one adds to it.
    const follows = (body) => [script(after('')), script(`${entryPoint} = function(id) setChatVar(id, 'read', getDescription(id) .. #getLoreBooks(id, 'Their shared') .. cbs(' {{description}}')) ${body} end`)]
    add(`${mode}-wait-script-desc`, { ...local, during: { character: { desc: 'Their description.' }, variables: { picked: 'yes' } },
        [effects]: follows("setDescription(id, getDescription(id) .. ' Mine.')") })
    add(`${mode}-wait-script-shared`, { ...local, during: { character: { globalLore: [entry('Their shared', 'theirs')] }, variables: { picked: 'yes' } }, [effects]: follows('') })
    // A script that follows reads what the trigger wrote before the wait where nobody wrote it since.
    add(`${mode}-wait-own-script`, { ...local, during: { ...theirs, variables: { picked: 'yes', shared: 'theirs' } },
        [effects]: [set('shared', 'mine'), set('kept', 'mine'), ...writeFields((name) => `Mine for ${name}.`).slice(1), ...waiting, ...until('picked', 'yes'),
            script(`${entryPoint} = function(id)
    setChatVar(id, 'read', table.concat({ getChatVar(id, 'shared'), getChatVar(id, 'kept'), getDescription(id), getPersonaDescription(id) }, ' '))
    setChatVar(id, 'macros', cbs('{{getvar::shared}} {{getvar::kept}} {{description}} {{persona}}'))
end`)] })
    add(`${mode}-wait-script-fields`, { ...local, during: theirs, lua: before("setBackgroundEmbedding(id, 'Mine first.')", `
            setChatVar(id, 'read', table.concat({ getName(id), getDescription(id), getPersonaDescription(id), getAuthorsNote(id), getBackgroundEmbedding(id) }, ' '))
            setName(id, 'Mine') setDescription(id, 'Mine.')
            setChatVar(id, 'written', tostring(setCharacterFirstMessage(id, 'Mine.')) .. tostring(setBackgroundEmbedding(id, 'Mine.')))
            upsertLocalLoreBook(id, 'Mine', 'mine', {})`) })
    add(`${mode}-wait-lore-pressed`, { ...local, during: 'wait', pressed: presser("upsertLocalLoreBook(id, 'Theirs', 'theirs', {})"),
        lua: after("upsertLocalLoreBook(id, 'Mine', 'mine', {}) setChatVar(id, 'seen', tostring(#getLoreBooks(id, 'Theirs')))") })
    add(`${mode}-wait-lore-own`, { ...local, during: 'wait', pressed: presser("upsertLocalLoreBook(id, 'Theirs', 'theirs', {})"),
        lua: before("upsertLocalLoreBook(id, 'First', 'mine', {})", "upsertLocalLoreBook(id, 'Mine', 'mine', {}) setChatVar(id, 'seen', tostring(#getLoreBooks(id, 'Theirs')))") })
    // Nobody else reads the entry of a run before it ends. A failure stores it over the entry of the button.
    const counts = "upsertLocalLoreBook(id, 'Theirs', 'theirs', {}) setChatVar(id, 'counted', tostring(#getLoreBooks(id, 'First')))"
    const firstEntry = "upsertLocalLoreBook(id, 'First', 'mine', {})"
    // A list that begins with a script runs for every button.
    const scripted = [set('after', 'no'), script(`${entryPoint} = function(id) ${firstEntry} end`)]
    add(`${mode}-wait-lore-held`, { ...local, during: 'wait', pressed: presser(counts), lua: before(firstEntry, '') })
    add(`${mode}-wait-lore-held-error`, { ...local, during: 'wait', pressed: presser(counts), lua: before(firstEntry, "error('Synthetic failure')") })
    add(`${mode}-wait-lore-held-trigger`, { ...local, during: 'wait', pressed: presser(counts), [effects]: [...scripted, ...waiting, ...until('picked', 'yes'), set('after', 'yes')] })
    if (mode === 'output') add('output-wait-lore-held-failed', { ...local, character: { lowLevelAccess: true }, during: 'wait', pressed: presser(counts),
        [effects]: [...scripted, ...waiting, ...until('picked', 'yes'), set('after', 'yes'), fail] })
    // Stored entries can lack a text, which a script reads as an empty one.
    add(`${mode}-wait-lore-lacking`, { ...local, conversation: { localLore: lacking('chat') }, character: { globalLore: lacking('character') },
        during: { variables: { picked: 'yes' } }, [effects]: [...waiting, ...until('picked', 'yes'),
            { type: 'v2CreateLorebook', ...value('name', 'Mine'), ...value('key', 'mine'), ...value('content', 'mine'), ...value('insertOrder', '100'), indent: 0 },
            script(`${entryPoint} = function(id)
    local seen = {}
    for _, name in ipairs({ 'key', 'secondkey', 'content', '' }) do
        for _, entry in ipairs(getLoreBooks(id, name)) do
            table.insert(seen, table.concat({ tostring(entry.comment), tostring(entry.key), tostring(entry.secondkey), tostring(entry.content) }, '|'))
        end
    end
    setChatVar(id, 'seen', table.concat(seen, ' '))
    upsertLocalLoreBook(id, 'Mine', 'mine', {})
end`)] })
    // An effect that fails halfway changes the lorebook the trigger holds, which is no longer the stored one.
    add(`${mode}-wait-lore-failed`, { ...local, character: { globalLore: [['number', 5], ['text', 'kept'], entry('Kept', 'kept')] },
        during: { character: { globalLore: [entry('Their shared', 'theirs')] }, variables: { picked: 'yes' } },
        [effects]: [{ type: 'v2ModifyLorebook', ...value('target', 'text'), ...value('value', 'mine'), indent: 0 }, ...waiting, ...until('picked', 'yes'),
            { type: 'v2GetLorebook', ...value('target', 'number'), outputVar: 'number', indent: 0 },
            { type: 'v2ModifyLorebookByIndex', ...value('index', '2'), ...value('name', 'Mine'), ...value('key', 'mine'), ...value('content', 'mine'),
                insertOrder: 'number', insertOrderType: 'var', indent: 0 }] })
    // Not the text that somebody types in the other cases, which a script of the same test process must not have stored.
    add(`${mode}-wait-note-pressed`, { ...local, during: 'wait', pressed: [note('Note of a button.'), ...pick],
        [effects]: [note('My note.'), ...waiting, ...until('picked', 'yes'), { type: 'v2GetAuthorNote', outputVar: 'seen', indent: 0 }] })
    // The trigger edits and adds messages before another writer changes the list, and moves messages afterwards.
    add(`${mode}-wait-moved`, { during: 'wait', pressed: [...added, ...pick], replies: [reply],
        [effects]: [modify('0', 'Mine.'), say('char', 'Added by the trigger.'), ...waiting, ...until('picked', 'yes'), last('last'), count('rows'), cut('1', '9')] })
    add(`${mode}-wait-moved-front`, { during: 'wait', pressed: [cut('1', '9'), ...pick], replies: [reply],
        [effects]: [modify('1', 'Mine.'), say('char', 'Added by the trigger.'), ...waiting, ...until('picked', 'yes'), last('last'), count('rows'), modify('0', 'Mine too.')] })
    // The button inserts a message in front during each of two waits, over the edits of the trigger and of its script.
    add(`${mode}-wait-moved-twice`, { during: 'twice', pressed: presser("insertChat(id, 0, 'user', 'Inserted by a button.')"), replies: [reply],
        [effects]: [modify('0', 'Mine.'), script(`${entryPoint} = async(function(id)
    local rows = getChatLength(id)
    setChat(id, 1, 'Mine too.')
    for round, name in ipairs({ 'yes', 'again' }) do
        setChatVar(id, 'waiting', name)
        for i = 1, 100 do
            sleep(id, 50):await()
            if getChatLength(id) == rows + round then break end
        end
    end
    setChatVar(id, 'seen', table.concat({ getChat(id, 1).data, getChat(id, 2).data, getChat(id, 3).data }, ' '))
end)`), last('last'), count('rows')] })
    add(`${mode}-wait-own-cut`, { during: 'wait', pressed: [...added, ...pick], replies: [reply],
        [effects]: [cut('1', '9'), ...waiting, ...until('picked', 'yes'), last('last'), count('rows')] })
    add(`${mode}-wait-continue`, { during: 'wait', continue: true, messages: continued, pressed: [modify('0', 'Edited by a button.'), ...pick], replies: [{ content: ' answer.' }],
        [effects]: [modify('1', 'Mine.'), ...waiting, ...until('picked', 'yes'), seen('picked'), last('last'), count('rows')] })
}
add('output-wait-reply-edit', { during: 'wait', pressed: [modify('3', 'Edited by a button.')], replies: [reply],
    effects: [...waiting, ...until('last', 'Edited by a button.', [last('last')]), seen('last')] })
add('output-wait-own-edit', { during: 'wait', pressed: pick, replies: [reply],
    effects: [modify('0', 'Edited before the wait.'), ...waiting, ...until('picked', 'yes'), seen('picked')] })
add('output-wait-stream', { during: 'wait', pressed: [...added, ...pick], replies: [{ stream: ['Synthetic ', 'reply.'] }],
    effects: [...waiting, ...until('last', 'Added by a button.', [last('last')]), seen('picked'), cut('2', '9')] })
// An edit listener that waits for the button. Every choice, and both texts of a Continue, run the one of the reply.
const listener = (mode) => ({ during: 'wait', pressed: [set('copied', '{{getvar::before}} {{getvar::count}}'), set('before', 'theirs'), ...pick], replies: [reply],
    character: { customscript: [{ comment: '', in: '(reply|answer|First|Second)', out: '$1 {{getvar::shared}}', type: 'editoutput' }] },
    lua: `listenEdit('${mode}', function(id, value)
    local count = (tonumber(getChatVar(id, 'count')) or 0) + 1
    setChatVar(id, 'count', tostring(count))
    if count == 1 then setChatVar(id, 'shared', 'mine') end
    setChatVar(id, 'waiting', 'yes')
    local ended = 'late'
    for i = 1, 100 do
        sleep(id, 50):await()
        if getChatVar(id, 'picked') == 'yes' then ended = 'ended' break end
    end
    setChatVar(id, 'seen', table.concat({ getChatVar(id, 'seen'), ended, getChatVar(id, 'shared'), cbs('{{getvar::copied}}') }, ' '))
    if type(value) == 'string' then return value .. ' Edited.' end
    value[#value].content = value[#value].content .. ' ' .. getChatVar(id, 'shared')
    return value
end)` })
add('start-wait-listener', { ...listener('editRequest'), start: [set('before', 'start')] })
add('start-wait-listener-fields', { ...local, during: theirs, lua: `listenEdit('editRequest', function(id, value)
    setDescription(id, 'Mine.')
    setChatVar(id, 'waiting', 'yes')
    for i = 1, 100 do
        sleep(id, 50):await()
        ${picked(`setChatVar(id, 'read', table.concat({ getName(id), getDescription(id), getPersonaDescription(id), getAuthorsNote(id),
            getLoreBooks(id, 'Theirs')[1].content, cbs('{{description}}') }, ' '))`)}
    end
    return value
end)` })
// The button changes the description again while the listener waits once more.
add('start-wait-listener-twice', { ...local, during: 'twice', pressed: [script(`_G['Synthetic button'] = async(function(id)
    setDescription(id, getChatVar(id, 'waiting') == 'again' and 'Theirs again.' or 'Theirs.')
    setChatVar(id, 'picked', getChatVar(id, 'waiting'))
end)`)], lua: `listenEdit('editRequest', function(id, value)
    setDescription(id, 'Mine.')
    for _, round in ipairs({ 'yes', 'again' }) do
        setChatVar(id, 'waiting', round)
        for i = 1, 100 do
            sleep(id, 50):await()
            if getChatVar(id, 'picked') == round then break end
        end
        setChatVar(id, 'read', getChatVar(id, 'read') .. ' ' .. getDescription(id))
    end
    return value
end)` })
add('output-wait-listener', listener('editOutput'))
// The listener of the first choice waits, that of the second one and the trigger do not. A script no longer writes a
// field that somebody else changed while it waited.
const during = (body, before = '', second = '') => `listenEdit('editOutput', function(id, value)
    if getChatVar(id, 'waiting') == 'yes' then
        ${second}
        return value .. ' ' .. getDescription(id) .. ' ' .. getPersonaDescription(id) .. cbs(' {{char}} {{description}} {{persona}}')
    end
    ${before}
    setChatVar(id, 'waiting', 'yes')
    for i = 1, 100 do
        sleep(id, 50):await()
        ${picked(body)}
    end
    return value
end)`
const readByListener = (name) => `setChatVar(id, '${name}', table.concat({ getName(id), getDescription(id), getPersonaDescription(id), getAuthorsNote(id), getCharacterFirstMessage(id),
            getBackgroundEmbedding(id), #getLoreBooks(id, 'Theirs'), #getLoreBooks(id, 'Their shared'), cbs('{{char}} {{description}} {{persona}} {{authornote}}') }, ' '))`
const mineFirst = "setDescription(id, 'Mine.') setBackgroundEmbedding(id, 'Mine.')"
const shown = { customscript: [{ comment: '', in: '(reply|Second)', out: '$1 {{description}} {{persona}}', type: 'editoutput' }] }
add('output-wait-listener-fields', { ...local, during: theirs, character: shown, effects: [...readFields, set('cbs', '{{char}} {{description}} {{persona}} {{authornote}}'),
    ...writeFields((name) => `{{getvar::${name}}} mine`)],
    lua: `${during(`${readByListener('read')} setName(id, 'Mine') setCharacterFirstMessage(id, 'Mine.')`, mineFirst)}
onOutput = function(id) ${readByListener('seen')} end` })
add('output-wait-listener-fields-choices', { ...local, during: theirs, character: shown, replies: [{ multiline: ['First.', 'Second.'] }],
    lua: during("upsertLocalLoreBook(id, 'Mine', 'mine', {})", mineFirst, "setName(id, 'Mine') setBackgroundEmbedding(id, 'Mine again.')") })
add('output-wait-listener-lore', { ...local, during: theirs, lua: during("upsertLocalLoreBook(id, 'Mine', 'mine', {}) setChatVar(id, 'seen', tostring(#getLoreBooks(id, 'Theirs')))",
    "upsertLocalLoreBook(id, 'First', 'mine', {})") })
// The fields change while a plugin edits the output, or while a listener of a stream asks.
const readAndWrite = [...readFields, set('seen', '{{getvar::picked}} {{char}} {{description}} {{persona}} {{authornote}}'), ...writeFields((name) => `{{getvar::${name}}} mine`),
    { type: 'v2CreateLorebook', ...value('name', 'Mine'), ...value('key', 'mine'), ...value('content', 'mine'), ...value('insertOrder', '100'), indent: 0 }]
add('output-wait-plugin-fields', { ...local, during: theirs, within: 'plugin', character: shown, effects: readAndWrite,
    lua: `onOutput = function(id) ${readByListener('read')} setName(id, 'Mine') upsertLocalLoreBook(id, 'Mine', 'mine', {}) end` })
add('output-wait-plugin-choices', { ...local, during: theirs, within: 'plugin', character: shown, effects: readAndWrite, replies: [{ multiline: ['First.', 'Second.'] }],
    lua: `listenEdit('editOutput', function(id, value) ${readByListener('read')} return value .. ' ' .. getDescription(id) end)` })
add('output-wait-plugin-stream', { ...local, during: theirs, within: 'plugin', character: shown, effects: readAndWrite, replies: [{ stream: ['Synthetic reply.'] }] })
add('output-wait-dialog-stream', { ...local, during: { ...theirs, variables: { picked: 'yes', shared: 'theirs' } }, within: 'dialog', character: shown, effects: readAndWrite,
    replies: [{ stream: ['Synthetic reply.'] }], lua: `listenEdit('editOutput', function(id, value)
    if getChatVar(id, 'asked') ~= 'yes' then
        setChatVar(id, 'asked', 'yes') setChatVar(id, 'shared', 'mine') ${mineFirst}
        value = value .. ' ' .. alertInput(id, 'Question?'):await()
    end
    return value
end)` })
// The chat reads another persona than the selected one, which the button changes.
add('output-wait-listener-persona', { ...local, during: theirs, character: shown, replies: [{ multiline: ['First.', 'Second.'] }],
    conversation: { ...local.conversation, bindedPersona: 'persona-b' }, effects: [...readFields, set('cbs', '{{persona}}')], lua: during(readByListener('read')) })
add('output-wait-listener-choices', { ...listener('editOutput'), replies: [{ multiline: ['First.', 'Second.'] }] })
add('output-wait-listener-continue', { ...listener('editOutput'), continue: true, messages: continued, replies: [{ content: ' answer.' }] })
// The first run of the listener asks and writes nothing, so the second one finds only what the page stored meanwhile.
add('output-wait-listener-silent', { ...local, during: { character: { desc: 'Theirs.' }, variables: { picked: 'yes', shared: 'theirs' } }, within: 'dialog', continue: true,
    messages: continued, replies: [{ content: ' answer.' }], lua: `listenEdit('editOutput', function(id, value)
    if getChatVar(id, 'picked') == 'yes' then return value .. ' ' .. getChatVar(id, 'shared') .. ' ' .. getDescription(id) end
    alertInput(id, 'Question?'):await()
    return value
end)` })

// A reroll starts from the last answer. What a button adds while its start trigger waits belongs to the new candidate.
// A list that begins with a script runs for every trigger.
const askedAway = [set('pressed', 'yes'), script(`_G['Synthetic button'] = async(function(id) removeChat(id, 2) end)`)]
const rerolled = { reroll: true, messages: [...history, { role: 'char', data: 'Original.', chatId: 'message-d' }], during: 'wait', replies: [reply] }
for (const [name, press, first, last] of [['added', added], ['added-before', added, say('char', 'Said first.')], ['added-after', added, undefined, say('char', 'Said last.')],
    ['added-edit', added, undefined, { type: 'v2ModifyChat', index: '1', indexType: 'value', ...value('value', 'Edited.'), indent: 0 }],
    ['asked-away', askedAway]]) {
    add(`start-reroll-${name}`, { ...rerolled, pressed: [...press, ...pick], start: [first, ...waiting, ...until('picked', 'yes'), last, set('after', 'yes')].filter(Boolean) })
}
// A listener of the request waits instead of the trigger, or after it.
for (const [name, press, start] of [['listener', added], ['listener-after', added, [say('char', 'Said first.')]],
    ['listener-char', [say('char', 'Answered by a button.')]], ['listener-asked-away', askedAway]]) {
    add(`start-reroll-${name}`, { ...rerolled, pressed: [...press, ...pick], ...(start && { start }), lua: `listenEdit('editRequest', function(id, value)
    setChatVar(id, 'waiting', 'yes')
    for i = 1, 100 do
        sleep(id, 50):await()
        if getChatVar(id, 'picked') == 'yes' then break end
    end
    return value
end)` })
}
// The second press takes away what the first one added.
add('start-reroll-taken-back', { ...rerolled, during: 'twice', start: [...waiting, ...until('added', 'yes'), set('waiting', 'again'), ...until('picked', 'yes'), set('after', 'yes')],
    pressed: [script(`_G['Synthetic button'] = async(function(id)
    if getChatVar(id, 'added') == 'yes' then removeChat(id, 3) setChatVar(id, 'picked', 'yes')
    else addChat(id, 'user', 'Added by a button.') setChatVar(id, 'added', 'yes') end
end)`)] })

// A run stores other values with a wait and puts the earlier ones back after it, as a card does with a busy flag.
const back = (values, tail = '', wait = 'sleep(id, 20):await()') => `
    local old = { name = getName(id), desc = getDescription(id), first = getCharacterFirstMessage(id), page = getBackgroundEmbedding(id), text = getChat(id, 0).data }
    setChatVar(id, 'ran', getChatVar(id, 'ran') .. ' ' .. getChatVar(id, 'busy') .. getChatVar(id, 'gone'))
    local function put(value)
        setChatVar(id, 'busy', value or '0')
        setChatVar(id, 'gone', value)
        setChatVar(id, 'told', getChatVar(id, 'told') .. tostring(setStateChanged(id, 'state', value or 'old')))
        setName(id, value or old.name)
        setDescription(id, value or old.desc)
        setCharacterFirstMessage(id, value or old.first)
        setBackgroundEmbedding(id, value or old.page)
        setChat(id, 0, value or old.text)
        upsertLocalLoreBook(id, 'Kept', value or 'kept', { key = 'kept' })
    end
    for _, value in ipairs({ ${values} }) do put(value) ${wait} end
    put(nil)
    ${tail}`
const turn = (text) => [set('busy', text ?? '0'), ...writeFields((name) => text ?? `{{getvar::${name}}}`), modify('0', text ?? 'First question.'),
    { type: 'v2ModifyLorebookByIndex', ...value('index', '0'), ...value('name', '{{slot}}'), ...value('key', '{{slot}}'), ...value('content', text ?? 'shared'),
        ...value('insertOrder', '{{slot}}'), indent: 0 }]
const created = { type: 'v2CreateLorebook', ...value('name', 'Added'), ...value('key', 'added'), ...value('content', 'added'), ...value('insertOrder', '100'), indent: 0 }
const pause = { type: 'v2Wait', ...value('value', '0.02'), indent: 0 }
const turned = (...values) => [...readFields, set('ran', '{{getvar::busy}}'), created, ...values.flatMap((text) => [...turn(text), pause]), ...turn(),
    { type: 'v2DeleteLorebookByIndex', ...value('index', '1'), indent: 0 }]
const flagged = { records: true, replies: [reply], character: { backgroundHTML: 'Page.', globalLore: [{ ...entry('Shared', 'shared'), bookVersion: 2 }] },
    conversation: { note: 'Old note.', localLore: [{ ...entry('Kept', 'kept'), useRegex: false }], scriptstate: { $busy: '0', $__state: '"old"' } } }
for (const [mode, effects, entryPoint, event] of [['start', 'start', 'onStart', 'editRequest'], ['output', 'effects', 'onOutput', 'editOutput']]) {
    const listens = (...body) => `listenEdit('${event}', function(id, value)${back(...body)}    return value\nend)`
    for (const [name, ...body] of [['', "'1'"], ['-twice', "'1', '2'"], ['-again', "'1'", 'sleep(id, 20):await()'], ['-failed', "'1'", "error('Synthetic failure')"]]) {
        add(`${mode}-back-script${name}`, { ...flagged, lua: `${entryPoint} = async(function(id)${back(...body)}end)` })
        add(`${mode}-back-listener${name}`, { ...flagged, lua: listens(...body) })
    }
    // A user Stop ends the send, but not a script that waits.
    const paused = ["'1'", '', `setChatVar(id, 'waiting', 'yes') sleep(id, 400):await()`]
    add(`${mode}-back-script-stopped`, { ...flagged, during: 'stop', lua: `${entryPoint} = async(function(id)${back(...paused)}end)` })
    add(`${mode}-back-listener-stopped`, { ...flagged, during: 'stop', lua: listens(...paused) })
    add(`${mode}-back-trigger-stopped`, { ...flagged, during: 'stop', [effects]: [...readFields, set('ran', '{{getvar::busy}}'),
        script(`${entryPoint} = function(id) upsertLocalLoreBook(id, 'Added', 'added', {}) end`), ...turn('1'), set('waiting', 'yes'),
        { type: 'v2Wait', ...value('value', '0.4'), indent: 0 }, ...turn()] })
    add(`${mode}-back-trigger`, { ...flagged, [effects]: turned('1') })
    add(`${mode}-back-trigger-twice`, { ...flagged, [effects]: turned('1', '2') })
    // The script writes after the wait began, so the button's value is stored first and the script's go over it.
    add(`${mode}-back-late`, { during: 'wait', pressed: pick, replies: [reply], conversation: { scriptstate: { $shared: 'first' } }, lua: `${entryPoint} = async(function(id)
    setChatVar(id, 'waiting', 'yes')
    local wait = sleep(id, 400)
    setChatVar(id, 'shared', 'mine')
    wait:await()
    setChatVar(id, 'seen', getChatVar(id, 'shared') .. ' ' .. getChatVar(id, 'picked'))
    setChatVar(id, 'shared', 'first')
end)` })
    if (mode === 'start') continue
    add('output-back-listener-choices', { ...flagged, replies: [{ multiline: ['First.', 'Second.'] }], lua: listens("'1'") })
    // Stop leaves the open question to be answered.
    add('output-back-dialog-stopped', { ...flagged, during: 'stop', within: 'dialog', lua: listens("'1'", '', `alertInput(id, 'name?'):await()`) })
    add('output-back-choices-stopped', { ...flagged, during: 'stop', replies: [{ multiline: ['First.', 'Second.'] }],
        lua: listens("'1'", '', `setChatVar(id, 'waiting', getChatVar(id, 'waiting') == 'once' and 'yes' or 'once') sleep(id, 400):await()`) })
    add('output-back-continue-stopped', { ...flagged, during: 'stop', continue: true, messages: continued, replies: [{ content: ' answer.' }], lua: listens(...paused) })
    add('output-back-listener-stream', { ...flagged, replies: [{ stream: ['Synthetic reply.'] }], lua: listens("'1'") })
    add('output-back-script-stream', { ...flagged, replies: [{ stream: ['Synthetic reply.'] }], lua: `onOutput = async(function(id)${back("'1'")}end)` })
    add('output-back-script-continue', { ...flagged, continue: true, messages: continued, replies: [{ content: ' answer.' }], lua: `onOutput = async(function(id)${back("'1'")}end)` })
}
// A listener that runs when the user stops the send goes on to its end. The listener of a module behind it does not run.
const next = { enabledModules: ['next'], modules: [{ id: 'next', name: 'Synthetic next', trigger: [{ comment: '', type: 'manual', conditions: [],
    effect: [{ type: 'triggerlua', code: `listenEdit('editOutput', function(id, value) setChatVar(id, 'next', 'ran') return value end)` }] }] }] }
const leaves = (wait) => `listenEdit('editOutput', function(id, value)
    upsertLocalLoreBook(id, 'Added', 'before', {})
    setChat(id, 0, 'Edited before.')
    setChatVar(id, 'own', 'before')
    setDescription(id, 'Before.')
    setChatVar(id, 'waiting', 'yes')
    ${wait}
    upsertLocalLoreBook(id, 'Later', 'after', {})
    setChat(id, 1, 'Edited after.')
    setChatVar(id, 'own', 'after')
    setName(id, 'After.')
    return value
end)`
const stopped = { ...flagged, root: next, during: 'stop' }
add('output-stopped-listeners', { ...stopped, lua: leaves('sleep(id, 400):await()') })
add('output-stopped-listeners-asked', { ...stopped, within: 'dialog', lua: leaves(`setChatVar(id, 'answers', alertInput(id, 'name?'):await() .. alertInput(id, 'again?'):await())`) })
add('output-stopped-listeners-continue', { ...stopped, continue: true, messages: continued, replies: [{ content: ' answer.' }], lua: leaves('sleep(id, 400):await()') })
// The candidate keeps the message that its output trigger adds after it put the values back.
add('output-reroll-back', { ...candidate, ...flagged, lua: `onOutput = async(function(id)${back("'1'", "addChat(id, 'char', 'Added.')")}end)` })
// A button that writes nothing lets the reroll go on.
add('start-reroll-back', { ...rerolled, ...flagged, pressed: [set('picked', 'yes')], lua: `onStart = async(function(id)${back("'1'", '', `
        setChatVar(id, 'waiting', 'yes')
        for i = 1, 100 do
            sleep(id, 50):await()
            if getChatVar(id, 'picked') == 'yes' then break end
        end`)}end)` })

// Every rule of a send reads the CBS that its result holds again, up to five times. A switch and a select that nobody set
// read `0`, a text field reads `null`.
const rule = (type, pattern, out) => ({ comment: '', in: pattern, out, type })
const reads = '{{getglobalvar::toggle_flag}}{{getglobalvar::toggle_name}}{{getglobalvar::toggle_own}}'
const ruled = { effects: [set('seen', reads)], start: [set('begun', reads)], lua: `function onOutput(id)
    setChatVar(id, 'read', getGlobalVar(id, 'toggle_flag') .. getGlobalVar(id, 'toggle_name') .. cbs('{{getglobalvar::toggle_own}}'))
end`, preset: { customPromptTemplateToggle: 'flag=Flag\nname=Name=text' },
conversation: { note: `Note ${reads} {{#when::toggle::flag}}on{{:else}}off{{/when}}.`, scriptstate: { $mood: 'calm', $inner: '{{getvar::mood}}', $outer: '{{getvar::inner}}', $loop: 'x{{getvar::loop}}' } },
character: { customModuleToggle: 'own=Own=select=A,B', customscript: [
    rule('editprocess', 'First', '{{getvar::outer}}'), rule('editprocess', 'calm', 'quiet'), rule('editprocess', 'Second', `${reads} {{getvar::loop}}`),
    rule('editoutput', 'Synthetic', '{{getvar::outer}}'), rule('editoutput', 'calm', 'quiet'), rule('editoutput', 'reply', '@@move_bottom $& {{getvar::loop}}'),
    rule('editoutput', 'absent', 'A'),
] } }
add('rules-read-again', { ...ruled, replies: [reply] })
add('rules-read-again-stream', { ...ruled, replies: [{ stream: ['Synth', 'etic ', 'reply.'] }] })

const file = fileURLToPath(new URL('../../tests/fixtures/rust-core/reply-edits/send.cases.json', import.meta.url))
writeFileSync(file, `{"schema":1,"cases":[\n${cases.map((entry) => JSON.stringify(entry)).join(',\n')}\n]}\n`)
