// Writes the synthetic case file of the display listener oracle (tests/fixtures/rust-core/render/display-listeners.cases.json):
// what `processScriptFull(…, 'editdisplay', …)` makes of a live row whose card has Lua `editDisplay` listeners beside its
// display triggers, plugin hooks and regex scripts. Add cases here, run
// `node benchmarks/rust-core-oracles/render-display-listeners.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
//
// A case is { id, index, text, lua?, moduleLua?, root?, character?, conversation?, messages?, stored?, recovery?,
// plugins?, repeat?, stream?, continues? }. `lua` and `moduleLua` are the codes of the character's and the enabled module's listeners. Each
// record override is merged over the base record field by field, and `messages` replaces the base messages, whose row
// `index` gets `text`. `stored` are the messages a store still holds, for a chat with unsaved changes; the TypeScript
// reads its live chat and does not use them. `plugins` is the number of `editdisplay` plugin hooks and `repeat` the
// times the row is displayed. `stream` is a list of [milliseconds, text]: the texts a reply has as it streams into the
// last message, which the display scheduler shows at its interval in place of `text`. `continues` marks a reply that
// extends a stored message; any other one is not in `stored`.
import { mkdirSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const dir = fileURLToPath(new URL('../../tests/fixtures/rust-core/render/', import.meta.url))
mkdirSync(dir, { recursive: true })

const now = Date.UTC(2026, 0, 15, 12, 34, 56, 789)
const message = (role, data, chatId) => ({ role, data, chatId })

const base = {
    root: {
        formatversion: 3, botPresetsId: 0, selectedPersona: 0, username: 'Rin', jailbreakToggle: true, language: 'en',
        returnCSSError: true, presetChain: '', plugins: [], loadouts: [],
        personas: [{ id: 'persona-a', name: 'Rin', personaPrompt: 'Rin persona.', note: '', icon: '' }],
        globalChatVariables: { shared: 'global value' }, enabledModules: ['module-a'],
        modules: [{ id: 'module-a', name: 'Alpha', description: '', namespace: 'alpha', lorebook: [], regex: [], trigger: [], assets: [] }],
    },
    preset: {
        id: 'preset-a', name: 'Display preset', aiModel: 'claude-sonnet-4-6', subModel: 'gpt-5.5',
        mainPrompt: 'Main prompt text.', jailbreak: 'Jailbreak text.', globalNote: 'Global note text.', maxContext: 8000,
        maxResponse: 300, promptTemplate: [], templateDefaultVariables: 'tmpl=template value', moduleIntergration: '', regex: [],
    },
    character: {
        type: 'character', chaId: 'character', name: 'Aria', nickname: 'Ari', chatPage: 0, desc: 'Aria description.',
        personality: 'Curious.', scenario: 'A quiet harbor.', exampleMessage: '', firstMessage: 'Welcome aboard.',
        alternateGreetings: ['Alt greeting one.'], defaultVariables: 'mood=default mood\ncolor=blue', bias: [], customscript: [],
        triggerscript: [], newGenData: {}, emotionImages: [['happy', 'emo-happy']], additionalAssets: [], globalLore: [],
        prebuiltAssetCommand: false, prebuiltAssetExclude: [],
    },
    conversation: {
        id: 'conversation', name: 'Harbor chat', note: 'Author note.', fmIndex: -1, localLore: [],
        scriptstate: { $mood: 'scripted mood', $count: '3' },
    },
    messages: [
        message('user', 'Hello there 7.', 'm0'), message('char', 'Hi, traveler. Code 42.', 'm1'),
        message('user', 'How is the harbor?', 'm2'), message('char', 'Quiet today. Code 9.', 'm3'), message('user', 'Good to hear.', 'm4'),
    ],
}

const cases = []
const c = (id, index, text, ...parts) => {
    if (cases.some(entry => entry.id === id)) throw new Error(`duplicate ${id}`)
    cases.push(Object.assign({ id, index, text }, ...parts))
}
const listen = (body) => `listenEdit('editDisplay', function(id, value, meta)\n${body}\nend)`
const append = (mark) => listen(`return value .. '${mark}'`)
const lua = (...codes) => ({ lua: codes })
const rule = (pattern, out, flag) => ({ comment: '', in: pattern, out, type: 'editdisplay', ...(flag ? { ableFlag: true, flag } : { ableFlag: false }) })
const display = (value, conditions = []) => ({ comment: 'display', type: 'display', conditions, lowLevelAccess: false,
    effect: [{ type: 'v2SetDisplayState', value, valueType: 'value', indent: 0 }] })
// More rows than the first loads of a display hold.
const long = (count) => Array.from({ length: count }, (_, index) => message(index % 2 ? 'char' : 'user', `Row ${index}.`, `long-${index}`))

// Chains.
c('single', 1, 'Hi.', lua(append('|a')))
c('no-listener-for-display', 1, 'Hi.', lua(`listenEdit('editOutput', function(id, value) return value .. '|out' end)`))
c('chain-character-then-module', 1, 'Hi.', lua(append('|a'), append('|b')), { moduleLua: [append('|m')] })
c('two-callbacks-in-one-code', 1, 'Hi.', lua(append('|1') + '\n' + append('|2')))
c('returns-nothing', 1, 'Hi.', lua(listen('return nil'), append('|b')))
c('returns-empty', 1, 'Hi.', lua(listen(`return ''`), append('|b')))
c('index-of-the-row', 3, 'Hi.', lua(listen(`return value .. '|' .. tostring(meta and meta.index)`)))
c('greeting', -1, 'Welcome aboard.', lua(listen(`return value .. '|' .. tostring(meta and meta.index) .. '|' .. getChatLength(id)`)))
c('globals-stay-in-the-engine', 1, 'Hi.', lua(`count = 0\n` + listen(`count = count + 1\nreturn value .. '|' .. count`)), { repeat: 3 })
c('unicode', 1, '안녕 😀', lua(append('|é😀')))

// Variables.
c('variable-write', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'calm')\nreturn value .. '|' .. getChatVar(id, 'mood')`)))
c('variable-write-is-read-later', 1, 'Hi {{getvar::mood}}.', lua(listen(`setChatVar(id, 'mood', 'calm')\nreturn value`), listen(`return value .. getChatVar(id, 'mood')`)),
    { character: { triggerscript: [display('{{getvar::mood}} seen', [{ type: 'var', var: 'mood', value: 'calm', operator: '=' }])], customscript: [rule('seen', 'read {{getvar::mood}}')] } })
c('variable-written-twice', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'one')\nreturn value`), listen(`setChatVar(id, 'mood', 'two')\nsetChatVar(id, 'fresh', 'x')\nreturn value`)))
c('variable-unchanged', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'scripted mood')\nlocal changed = setChatVarChanged(id, 'count', '3')\nreturn value .. '|' .. tostring(changed) .. '|' .. tostring(setChatVarChanged(id, 'count', '4'))`)))
c('variable-back-to-its-value', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'other')\nsetChatVar(id, 'mood', 'scripted mood')\nreturn value`)))
c('variable-defaults', 1, 'Hi.', lua(listen(`return value .. '|' .. getChatVar(id, 'color') .. '|' .. getChatVar(id, 'tmpl') .. '|' .. getChatVar(id, 'none') .. '|' .. getGlobalVar(id, 'shared')`)))
c('toggles-without-a-value', 1, 'Hi.', lua(listen(`return table.concat({ value, getGlobalVar(id, 'toggle_flag'), getGlobalVar(id, 'toggle_mode'), getGlobalVar(id, 'toggle_name'), getGlobalVar(id, 'toggle_own'), getGlobalVar(id, 'toggle_absent'), cbs('{{getglobalvar::toggle_flag}}') }, '|')`)),
    { preset: { customPromptTemplateToggle: 'flag=Flag\nmode=Mode=select=Low,High\nname=Name=text' }, character: { customModuleToggle: 'own=Own' } })
c('state-counts-rows', 1, 'Hi.', lua(listen(`local seen = getState(id, 'seen') or { rows = 0 }\nseen.rows = seen.rows + 1\nsetState(id, 'seen', seen)\nreturn value .. '|' .. seen.rows`)), { repeat: 2 })

// Errors.
c('handler-error-keeps-the-chain', 1, 'Hi.', lua(append('|a'), listen(`error('broken')`), append('|c')))
c('handler-error-keeps-its-writes', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'written')\nerror('broken')`), append('|b')))
c('load-error-restores-the-text', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'written')\nreturn value .. '|a'`), `error('no start')`, append('|c')))
c('syntax-error-restores-the-text', 1, 'Hi.', lua(append('|a'), `listenEdit('editDisplay', function(`, append('|c')))
c('load-error-keeps-the-rest-of-the-display', 1, 'Hi 5.', lua(`error('no start')`), { character: { customscript: [rule('\\d', 'N')] }, plugins: 1 })

// A display listener holds no permission past variables.
c('other-writes-are-refused', 1, 'Hi.', lua(listen(`setChat(id, 0, 'changed')\nsetChatRole(id, 0, 'char')\nremoveChat(id, 0)\naddChat(id, 'user', 'added')\ninsertChat(id, 0, 'user', 'added')
cutChat(id, 1, 2)\nsetFullChat(id, {})\nsetName(id, 'Other')\nsetDescription(id, 'Other')\nstopChat(id)\nalertNormal(id, 'note')\nreloadDisplay(id)\nreturn value .. '|' .. getChatLength(id) .. '|' .. getName(id)`)))

// History.
c('reads-rows', 3, 'Hi.', lua(listen(`local full = getFullChat(id)
return table.concat({ value, getChatLength(id), #full, full[1].data, getChatData(id, 0), getChatRole(id, 0), getChat(id, -1).data, tostring(getChatData(id, 9)), #getRecentChats(id, 2), getRecentChats(id, 2)[1].data }, '|')`)))
c('reads-its-own-row', 1, 'Hi.', lua(listen(`return value .. '|' .. getChat(id, meta.index).data`)))
c('last-messages', 1, 'Hi.', lua(listen(`return value .. '|' .. getCharacterLastMessage(id) .. '|' .. getUserLastMessage(id)`)))
c('records', 1, 'Hi.', lua(listen(`for _, read in ipairs({ getName, getDescription, getCharacterFirstMessage, getPersonaName, getPersonaDescription, getAuthorsNote, getBackgroundEmbedding }) do
    local found = read(id)
    value = value .. '|' .. tostring(found)
end
return value`)))
c('avatars-without-an-image', 1, 'Hi.', lua(listen(`return value .. '|' .. getCharacterImage(id) .. '|' .. getPersonaImage(id)`)), { character: { image: '' } })
c('listener-cbs', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'calm')\nreturn value .. '|' .. cbs('{{getvar::mood}}|{{lastmessage}}|{{user}}|{{char}}|{{lastmessageid}}')`)))
c('listener-cbs-writes-stay-text', 1, 'Hi.', lua(listen(`return value .. '|' .. cbs('{{setvar::mood::x}}{{getvar::mood}}')`)))
c('long-history-reads', 300, 'Hi.', { messages: long(600) }, lua(listen(`return table.concat({ value, getChatLength(id), getChatData(id, 0), getChatData(id, 599), getChat(id, -300).data, getUserLastMessage(id) }, '|')`)))

// The steps after the listeners.
c('trigger-replaces-the-text', 1, 'Hi.', lua(append('|a')), { character: { triggerscript: [display('trigger')] } })
c('trigger-reads-recent-rows', 1, 'Hi.', lua(append('|a')), { character: { triggerscript: [display('recent', [{ type: 'exists', value: 'Good', type2: 'loose', depth: 1 }])] } })
c('trigger-misses-old-rows', 1, 'Hi.', lua(append('|a')), { character: { triggerscript: [display('recent', [{ type: 'exists', value: 'Hello', type2: 'loose', depth: 2 }])] } })
c('trigger-without-listener-reads-far', 500, 'Hi.', { messages: long(600), character: { triggerscript: [display('far', [{ type: 'exists', value: 'Row 4.', type2: 'loose', depth: 598 }])] } })
c('trigger-chat-index', 1, 'Hi.', { character: { triggerscript: [display('indexed', [{ type: 'chatindex', value: '5', operator: '=' }])] } })
c('plugins-get-the-listener-text', 1, 'Hi.', lua(listen(`setChatVar(id, 'mood', 'calm')\nreturn value .. '|a'`)), { character: { triggerscript: [display('trigger {{getvar::mood}}')] }, plugins: 2 })
c('inject-after-a-listener', 1, 'Hi secret.', lua(append('|a')), { character: { customscript: [rule('secret', '@@inject'), rule('Hi', 'Hey')] } })
c('inject-twice-over-rows', 1, 'Hi secret 5.', lua(append('|a')), { character: { customscript: [rule('secret', '@@inject'), rule('\\d', '@@inject')] }, repeat: 2 })
c('repeat-back', 3, 'Hi.', lua(append('|a')), { character: { customscript: [rule('\\d+', '@@repeat_back end')] } })
c('repeat-back-to-the-greeting', 0, 'Hi.', { messages: [message('char', 'Hi.', 'm0'), message('user', 'Yes 1.', 'm1')] }, lua(append('|a')),
    { character: { firstMessage: 'Greeting 8.', customscript: [rule('\\d+', '@@repeat_back start')] } })
c('repeat-back-past-other-roles', 580, 'Hi.', { messages: [message('char', 'Far 12.', 'far'), ...long(580).map(row => ({ ...row, role: 'user' })), message('user', 'End.', 'end')]
    .map((row, index) => index === 580 ? { ...row, role: 'char' } : row) }, lua(append('|a')), { character: { customscript: [rule('\\d+', '@@repeat_back end')] } })
c('emotion-after-a-listener', 1, 'Hi happy.', lua(append('|a')), { character: { customscript: [rule('happy', '@@emo happy')] } })
c('listener-text-meets-the-rules', 1, 'Hi.', lua(append(' 42')), { character: { customscript: [rule('\\d+', '[$&]')] } })
c('recovery-runs-no-step', 1, 'Hi 5.', lua(listen(`setChatVar(id, 'mood', 'x')\nreturn value .. '|a'`)), { character: { triggerscript: [display('trigger')], customscript: [rule('\\d', 'N')] }, plugins: 1, recovery: true })

// CBS of the regex pass over the history.
const historyCbs = '{{chat_index}}|{{lastmessageid}}|{{lastmessage}}|{{previouscharchat}}|{{previoususerchat}}|{{lastcharmessage}}|{{previous_chat_log::0}}'
c('regex-cbs-reads-rows', 3, 'Mark', { character: { customscript: [rule('Mark', historyCbs)] } })
c('regex-cbs-reads-rows-of-a-long-chat', 300, 'Mark', { messages: long(600), character: { customscript: [rule('Mark', historyCbs)] } })
c('regex-cbs-reads-a-far-row', 599, 'Mark', { messages: long(600), character: { customscript: [rule('Mark', '{{previous_chat_log::120}}')] } })
c('regex-cbs-read-again-reads-a-far-row', 599, 'Mark', { messages: long(600), conversation: { scriptstate: { $far: '{{getvar::next}}', $next: '{{previous_chat_log::120}}' } },
    character: { customscript: [rule('Mark', '{{getvar::far}}'), rule('Row', 'Line')] } })
c('regex-cbs-counts-every-row', 599, 'Mark', { messages: long(400).map((row, index) => index === 0 ? { ...row, data: 'First 77.' } : row).concat(long(200)),
    character: { customscript: [rule('Mark', '{{arraylength::{{history}}}}')] } })
c('regex-cbs-search-past-the-window', 598, 'Mark', { messages: long(600).map((row, index) => index > 2 && index < 598 ? { ...row, role: 'user' } : row),
    character: { customscript: [rule('Mark', '{{previouscharchat}}')] } })

// Unsaved changes.
c('unsaved-edit', 1, 'Hi.', lua(listen(`return value .. '|' .. getChatData(id, 0) .. '|' .. getChatLength(id)`)),
    { messages: [message('user', 'Edited.', 'm0'), ...base.messages.slice(1)], stored: base.messages, character: { customscript: [rule('$', '{{lastmessage}}')] } })
c('unsaved-append', 5, 'New row.', lua(listen(`return value .. '|' .. getChatLength(id) .. '|' .. getChat(id, -1).data`)),
    { messages: [...base.messages, message('char', 'New row.', 'm5')], stored: base.messages, character: { customscript: [rule('$', '{{previouscharchat}}')] } })
c('unsaved-truncation', 1, 'Hi.', lua(listen(`return value .. '|' .. getChatLength(id) .. '|' .. getUserLastMessage(id)`)),
    { messages: base.messages.slice(0, 2), stored: base.messages, character: { customscript: [rule('$', '{{lastmessage}}')] } })

// A reply that streams into the last message. Each text is shown at the display interval, and the first one at once.
const stream = (id, chunks, ...parts) => c(id, base.messages.length, chunks.at(-1)[1], { messages: [...base.messages, message('char', '', 'live')], stored: base.messages, stream: chunks }, ...parts)
const chunks = [[0, 'The'], [40, 'The har'], [90, 'The harbor'], [130, 'The harbor is'], [400, 'The harbor is quiet'], [410, 'The harbor is quiet 7.']]
const remembers = listen(`local passes = tonumber(getChatVar(id, 'passes')) or 0
setChatVar(id, 'passes', tostring(passes + 1))
local before = getChatVar(id, 'before')
setChatVar(id, 'before', value)
return table.concat({ value, passes, before, meta.index, getChatLength(id), getChat(id, -1).data, getChat(id, -1).role, getCharacterLastMessage(id) }, '|')`)
stream('stream-each-partial-text', chunks, lua(remembers), { moduleLua: [append('|m')], plugins: 1,
    character: { customscript: [rule('$', '|{{chat_index}}|{{lastmessageid}}|{{lastmessage}}|{{previouscharchat}}|{{getvar::passes}}')] } })
stream('stream-reaches-the-display-trigger', chunks, lua(append('|a')), { character: { triggerscript: [display('harbor of {{lastmessage}}', [{ type: 'exists', value: 'harbor', type2: 'loose', depth: 1 }])] } })
stream('stream-keeps-a-failed-listeners-text', chunks, lua(listen(`setChatVar(id, 'mood', value)\nif value == 'The harbor' then error('broken') end\nreturn value .. '|a'`), append('|b')))
stream('stream-inject-meets-the-next-text', chunks, lua(append('|a')), { character: { customscript: [rule('harbor', '@@inject')] } })
c('stream-continues-the-last-message', 3, 'Quiet today. Code 9. Then rain.', lua(remembers), { messages: base.messages.slice(0, 4), stored: base.messages.slice(0, 4), continues: true,
    stream: [[0, 'Quiet today. Code 9.'], [60, 'Quiet today. Code 9. Then'], [300, 'Quiet today. Code 9. Then rain.']],
    character: { customscript: [rule('$', '|{{lastmessageid}}|{{lastmessage}}|{{previouscharchat}}')] } })

// Timeouts.
c('handler-timeout', 1, 'Hi.', lua(append('|a'), listen(`setChatVar(id, 'mood', 'late')\nwhile true do end`), append('|c')), { repeat: 2 })
c('load-timeout', 1, 'Hi.', lua(append('|a'), `while true do end`, append('|c')), { repeat: 2 })

writeFileSync(`${dir}display-listeners.cases.json`, `{"schema":1,"now":${now},"base":${JSON.stringify(base)},"cases":[\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`)
console.log(`${cases.length} cases`)
