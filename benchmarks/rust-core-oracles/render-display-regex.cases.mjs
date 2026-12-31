// Writes the synthetic case file of the display regex oracle (tests/fixtures/rust-core/render/display-regex.cases.json):
// what `processScriptFull(…, 'editdisplay', …)` makes of a bounded projection or a live row, with the stored preset, character and module scripts. Add cases here, run
// `node benchmarks/rust-core-oracles/render-display-regex.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
//
// A case is { id, index, text, root?, preset?, character?, conversation?, messages?, transient?, startupExclusions?,
// recovery?, plugins?, random? }. Each record override is merged over the base record field by field;
// `messages` replaces the base messages. `text` becomes the `data` of message `index`, or for `index: -1` the greeting
// the conversation's `fmIndex` selects. With `transient` (a message without `data`) the row is the live reply after
// the stored messages, `index` is their count and `text` is its `data`. `startupExclusions` are the device's startup
// exclusions, `recovery` marks the conversation for display recovery, `plugins` is the number of `editdisplay` plugin
// hooks registered, and `random` holds the `Math.random()` values the pass may draw.
import { mkdirSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const dir = fileURLToPath(new URL('../../tests/fixtures/rust-core/render/', import.meta.url))
mkdirSync(dir, { recursive: true })

const now = Date.UTC(2026, 0, 15, 12, 34, 56, 789)
const minute = 60_000
const message = (role, data, chatId, minutesAgo) => ({ role, data, chatId, time: now - minutesAgo * minute })

const base = {
    root: {
        formatversion: 3, botPresetsId: 0, selectedPersona: 0, username: 'Rin', jailbreakToggle: true, language: 'en',
        returnCSSError: true, presetChain: '', plugins: [], loadouts: [],
        personas: [{ id: 'persona-a', name: 'Rin', personaPrompt: 'Rin persona.', note: '', icon: '' }],
        globalChatVariables: { shared: 'global value' },
        modules: [
            { id: 'module-a', name: 'Alpha', description: '', namespace: 'alpha', lorebook: [], regex: [], trigger: [],
                assets: [['alpha-asset', 'path-alpha', 'png']] },
            { id: 'module-b', name: 'Beta', description: '', namespace: 'beta', lorebook: [], regex: [], trigger: [], assets: [] },
        ],
        enabledModules: ['module-a'],
    },
    preset: {
        id: 'preset-a', name: 'Display preset', aiModel: 'claude-sonnet-4-6', subModel: 'gpt-5.5',
        mainPrompt: 'Main prompt text.', jailbreak: 'Jailbreak text.', globalNote: 'Global note text.', maxContext: 8000,
        maxResponse: 300, promptTemplate: [], templateDefaultVariables: 'tmpl=template value', moduleIntergration: '', regex: [],
    },
    character: {
        type: 'character', chaId: 'character', name: 'Aria', nickname: 'Ari', chatPage: 0, desc: 'Aria description.',
        personality: 'Curious.', scenario: 'A quiet harbor.', exampleMessage: '',
        firstMessage: 'Welcome, {{user}}. Quiet day 1.', alternateGreetings: ['Alt greeting one.', 'Alt greeting two 2.'],
        defaultVariables: 'mood=default mood\ncolor=blue', bias: [], customscript: [], triggerscript: [], newGenData: {},
        emotionImages: [['happy', 'emo-happy'], ['sad', 'emo-sad'], ['calm', 'emo-calm']],
        additionalAssets: [['banner', 'asset-banner', 'png']], globalLore: [], prebuiltAssetCommand: false, prebuiltAssetExclude: [],
    },
    conversation: {
        id: 'conversation', name: 'Harbor chat', note: '', fmIndex: -1, localLore: [],
        scriptstate: { $mood: 'scripted mood', $count: 3 }, GLGlobalVariables: {},
    },
    messages: [
        message('user', 'Hello there 7.', 'm0', 50),
        message('char', 'Hi, traveler. Code 42.', 'm1', 40),
        message('user', 'How is the harbor?', 'm2', 30),
        message('char', 'Quiet today. Code 9.', 'm3', 20),
        message('user', 'Good to hear.', 'm4', 5),
    ],
}

const cases = []
const ids = new Set()
function c(id, index, text, ...parts) {
    if (ids.has(id)) throw new Error(`duplicate ${id}`)
    ids.add(id)
    const entry = { id, index, text, ...merge(...parts) }
    if (entry.transient) entry.index = (entry.messages ?? base.messages).length
    cases.push(entry)
}

// Merges case parts, and the record overrides of two parts field by field.
function merge(...parts) {
    const out = {}
    for (const part of parts) {
        for (const [key, value] of Object.entries(part)) {
            const record = value && typeof value === 'object' && !Array.isArray(value)
            out[key] = record && out[key] ? { ...out[key], ...value } : value
        }
    }
    return out
}

const D = 'editdisplay'
// A stored `customscript` entry; a flag turns `ableFlag` on.
const rule = (input, out, flag, type = D) => flag === undefined
    ? { comment: '', in: input, out, type, ableFlag: false }
    : { comment: '', in: input, out, type, flag, ableFlag: true }
const preset = (...regex) => ({ preset: { regex } })
const character = (...customscript) => ({ character: { customscript } })
const modules = ({ a = [], b = [], aTrigger = [] } = {}) => ({ root: { modules: [
    { ...base.root.modules[0], regex: a, trigger: aTrigger },
    { ...base.root.modules[1], regex: b },
] } })
const luaTrigger = { comment: '', type: 'start', conditions: [], effect: [{ type: 'triggerlua', code: '' }], lowLevelAccess: false }
const displayTrigger = { comment: '', type: 'display', conditions: [], effect: [], lowLevelAccess: false }
const ROW = 1
const TEXT = base.messages[ROW].data
// The live reply; `c` sets the index to the stored message count.
const reply = { transient: { role: 'char', chatId: 'live', time: now } }
const onlyUser = { messages: [message('user', 'Only user 3.', 'u0', 10)] }

// --- where the scripts come from and in which order ---
c('source-preset', ROW, TEXT, preset(rule('traveler', 'friend')))
c('source-character', ROW, TEXT, character(rule('Hi', 'Hello')))
c('source-module', ROW, TEXT, modules({ a: [rule('traveler', 'sailor')] }))
c('source-order', ROW, TEXT, preset(rule('traveler', 'P')), character(rule('P', 'C')), modules({ a: [rule('C', 'M')] }))
c('source-order-preset-first', ROW, TEXT, preset(rule('Hi', 'Yo')), character(rule('Yo', 'Hey')))
c('source-module-chat', ROW, TEXT, modules({ b: [rule('traveler', 'beta')] }), { conversation: { modules: ['module-b'] } })
c('source-module-not-selected', ROW, TEXT, modules({ b: [rule('traveler', 'beta')] }))
c('source-module-character', ROW, TEXT, modules({ b: [rule('traveler', 'beta')] }), { character: { modules: ['module-b'] } })
c('source-modules-none', ROW, TEXT, modules({ a: [rule('traveler', 'alpha')] }), { root: { enabledModules: [] } })
c('source-startup-excluded', ROW, TEXT, preset(rule('Hi', 'P')), character(rule('traveler', 'C')),
    modules({ a: [rule('Code', 'M')] }), { startupExclusions: ['regex'] })
c('source-other-modes', ROW, TEXT, character(rule('Hi', 'I', undefined, 'editinput'), rule('Hi', 'O', undefined, 'editoutput'),
    rule('Hi', 'P', undefined, 'editprocess'), rule('traveler', 'D')))
c('source-no-type', ROW, TEXT, character({ comment: '', in: 'Hi', out: 'none' }, rule('Code', 'kept')))

// --- rules, flags and replacement syntax ---
c('rule-empty-pattern', ROW, TEXT, character(rule('', 'x'), rule('Code', 'C')))
c('rule-syntax-error', ROW, TEXT, character(rule('(', 'x'), rule('Code', 'C')))
c('rule-default-global', ROW, TEXT, character(rule('e', 'E')))
c('rule-flag-first-only', ROW, TEXT, character(rule('e', 'E', 'i')))
c('rule-flag-case', ROW, TEXT, character(rule('hi', 'Yo', 'gi')))
c('rule-ableflag-off', ROW, TEXT, character({ comment: '', in: 'hi', out: 'Yo', type: D, flag: 'gi', ableFlag: false }))
c('rule-groups', ROW, TEXT, character(rule('(\\w+), (\\w+)', '$2 $1')))
c('rule-whole-match', ROW, TEXT, character(rule('\\d+', '[$&]')))
c('rule-named-group', ROW, TEXT, character(rule('(?<word>traveler)', '<$<word>>', 'g<no_end_nl>')))
c('rule-data-placeholder', ROW, TEXT, character(rule('traveler', '({{data}})')))
c('rule-trailing-tag-newline', ROW, TEXT, character(rule('traveler', '<b>$&</b>')))
c('rule-trailing-tag-no-newline', ROW, TEXT, character(rule('traveler', '<b>$&</b>', 'g<no_end_nl>')))
c('rule-order', ROW, TEXT, character(rule('traveler', 'first'), rule('traveler', 'second', 'g<order 5>')))
c('rule-chain', ROW, TEXT, character(rule('traveler', 'sailor'), rule('sailor', 'captain'), rule('captain', 'admiral')))
c('rule-unknown-directive', ROW, TEXT, character(rule('traveler', '@@shout')))
c('rule-unicode', ROW, 'Smile \u{1F600} now \u{1F600}', character(rule('\u{1F600}', '(smile)', 'gu')))
c('rule-multiline', ROW, 'a1\na2', character(rule('^a', 'b', 'gm')))
c('rule-after-main-parse', ROW, '{{user}} waves', character(rule('Rin', 'R.')))

// --- CBS in replacements and patterns ---
c('cbs-replacement-names', ROW, TEXT, character(rule('traveler', '{{user}} and {{char}}')))
c('cbs-replacement-variable', ROW, TEXT, character(rule('traveler', '{{getvar::mood}}|{{getvar::color}}|{{getglobalvar::shared}}')))
c('cbs-replacement-row', 3, 'Quiet today. Code 9.', character(rule('Quiet', '{{chat_index}}|{{role}}|{{isfirstmsg}}')))
c('cbs-replacement-history', 3, 'Quiet today. Code 9.', character(rule('Quiet', '{{lastmessage}}|{{previoususerchat}}')))
c('cbs-replacement-later-rule', ROW, TEXT, character(rule('traveler', '{{getvar::mood}}'), rule('scripted', 'matched')))
c('cbs-replacement-writes-stay-text', ROW, TEXT, character(rule('traveler', '{{setvar::mood::x}}{{getvar::mood}}')))
c('cbs-pattern-variable', ROW, 'Mood: scripted mood.', character(rule('{{getvar::mood}}', 'M', 'g<cbs>')))
c('cbs-pattern-char', ROW, 'Aria and Ari', character(rule('{{char}}', 'C', 'g<cbs>')))
c('cbs-pattern-no-match', ROW, TEXT, character(rule('{{getvar::color}}', 'C', 'g<cbs>')))
c('cbs-pattern-literal-without-flag', ROW, 'x{{user}}y', character(rule('{{user}}', 'U')))
c('cbs-replacement-random', ROW, TEXT, character(rule('traveler', '{{random::a,b,c}}')), { random: [0.5] })
c('cbs-pattern-random', ROW, 'pick x or y', character(rule('{{random::x,y}}', 'R', 'g<cbs>')), { random: [0.1, 0.9] })
c('cbs-main-text-and-rule', ROW, '{{getvar::mood}} / Code 42', character(rule('Code', '{{char}}')))
// An unknown model reports no prefill support in both the replacement and the main text.
c('cbs-decline-in-replacement', ROW, TEXT, { preset: { regex: [rule('traveler', '{{prefillsupported}}')], aiModel: 'synthetic-unknown-model' } })
c('cbs-decline-in-main-text', ROW, '{{prefillsupported}} Code', character(rule('Code', 'C')),
    { preset: { aiModel: 'synthetic-unknown-model' } })

// --- CBS that a result holds is read again, up to five times, before the next rule ---
const nested = { conversation: { scriptstate: { $mood: 'scripted mood', $inner: '{{getvar::mood}}', $outer: '{{getvar::inner}}',
    $loop: 'x{{getvar::loop}}', $rows: '{{lastmessage}}|{{previouschatlog::0}}|{{chat_index}}', $draw: '{{random::a,b,c}}' } } }
c('again-text-without-rules', ROW, '{{getvar::outer}}', nested)
c('again-text-limit', ROW, '{{getvar::loop}} end', nested, character(rule('absent', 'A')))
c('again-replacement', ROW, TEXT, nested, character(rule('traveler', '{{getvar::outer}}'), rule('scripted', 'matched')))
c('again-replacement-limit', ROW, TEXT, nested, character(rule('traveler', '{{getvar::loop}}'), rule('Code', 'C')))
c('again-same-replacement', ROW, '{{getvar::loop}} end', nested, character(rule('end', 'end'), rule('(e)nd', '$1nd')))
c('again-rows', 3, 'Quiet today. Code 9.', nested, character(rule('Quiet', '{{getvar::rows}}')))
c('again-random', ROW, TEXT, nested, { random: [0.5, 0.1] }, character(rule('Hi', '{{getvar::draw}}'), rule('Code', '{{getvar::draw}}')))
c('again-not-for-a-pattern', ROW, 'Now {{getvar::outer}}', nested, character(rule('{{getvar::outer}}', 'M', 'g<cbs>'), rule('{{getvar::mood}}', 'N', 'g<cbs>')))
c('again-move-top', ROW, TEXT, nested, character(rule('traveler', '@@move_top {{getvar::outer}}'), rule('scripted', 'matched')))
c('again-move-bottom', ROW, TEXT, nested, character(rule('traveler', '@@move_bottom <$&> {{getvar::outer}}')))
c('again-move-action', ROW, TEXT, nested, character(rule('traveler', '{{getvar::outer}}', 'g<move_top>')))
c('again-not-after-an-emotion', ROW, '{{getvar::loop}} end', nested, character(rule('end', '@@emo happy')))
c('again-inject', ROW, '{{getvar::loop}} end', nested, character(rule('end', '@@inject')))
c('again-repeat-back', 3, 'Quiet today.', nested, { messages: base.messages.map((row) => row.chatId === 'm1' ? { ...row, data: 'Code {{getvar::outer}}.' } : row) },
    character(rule('Code .+', '@@repeat_back end_nl'), rule('scripted', 'matched')))
c('again-repeat-back-no-match', 3, '{{getvar::loop}} today.', nested, character(rule('Absent', '@@repeat_back end')))
c('again-transient', 0, 'Live reply 5.', reply, nested, character(rule('Live', '{{getvar::outer}}'), rule('reply', '@@inject')))

// --- @@emo ---
c('emo-match', ROW, TEXT, character(rule('traveler', '@@emo happy')))
c('emo-unknown', ROW, TEXT, character(rule('traveler', '@@emo angry')))
c('emo-no-match', ROW, TEXT, character(rule('absent', '@@emo happy')))
c('emo-two', ROW, TEXT, character(rule('traveler', '@@emo sad'), rule('Code', '@@emo calm')))
c('emo-many', ROW, TEXT, character(...['happy', 'sad', 'calm', 'happy', 'sad', 'calm'].map((name) => rule('Hi', `@@emo ${name}`))))
c('emo-no-images', ROW, TEXT, character(rule('traveler', '@@emo happy')), { character: { emotionImages: [] } })
c('emo-keeps-text', ROW, TEXT, character(rule('traveler', '@@emo happy'), rule('Code', 'C')))
c('emo-group', ROW, TEXT, character(rule('traveler', '@@emo sad')), { character: { type: 'group' } })

// --- @@move_top and @@move_bottom ---
c('move-top', ROW, TEXT, character(rule('Code \\d+', '@@move_top [$&]')))
c('move-bottom', ROW, TEXT, character(rule('Hi', '@@move_bottom <$&>')))
c('move-top-groups', ROW, TEXT, character(rule('Code (\\d+)', '@@move_top n=$1 all=$&')))
c('move-bottom-global', ROW, 'a1 b2 c3', character(rule('[a-z]\\d', '@@move_bottom ($&)')))
c('move-top-first-only', ROW, 'a1 b2 c3', character(rule('[a-z]\\d', '@@move_top ($&)', 'i')))
c('move-action-flag', ROW, TEXT, character(rule('traveler', '{$&}', 'g<move_top>')))
c('move-no-match', ROW, TEXT, character(rule('absent', '@@move_top x')))

// --- display recovery ---
c('recovery-skips-scripts', ROW, 'Hi {{user}}, traveler.', character(rule('traveler', 'X')), preset(rule('Hi', 'Y')), { recovery: true })
c('recovery-no-scripts', ROW, '{{getvar::mood}}', { recovery: true })
c('recovery-greeting', -1, 'Welcome {{user}} 1', character(rule('Welcome', 'W')), { recovery: true })

// --- the greeting ---
c('greeting-replace', -1, 'Welcome, {{user}}. Quiet day 1.', character(rule('Quiet', 'Calm')))
c('greeting-alternate', -1, 'Alt greeting two 2.', character(rule('two', '2')), { conversation: { fmIndex: 1 } })
c('greeting-cbs-replacement', -1, 'Welcome.', character(rule('Welcome', '{{isfirstmsg}}|{{role}}|{{chat_index}}')))
c('greeting-emo', -1, 'Welcome.', character(rule('Welcome', '@@emo calm')))
c('greeting-empty-history', -1, 'Welcome.', character(rule('Welcome', '[{{lastmessage}}]')), { messages: [] })

// --- dynamic assets that leave the editdisplay pass alone ---
c('dynamic-assets-display-off', ROW, TEXT, character(rule('traveler', 'x')), { root: { dynamicAssets: true } })
c('dynamic-assets-no-assets', ROW, TEXT, character(rule('traveler', 'x')),
    { root: { dynamicAssets: true, dynamicAssetsEditDisplay: true }, character: { additionalAssets: [] } })

// --- what the static check sends to the live branch: stored rows and the greeting ---
c('live-lua-trigger', ROW, TEXT, character(rule('traveler', 'x')), { character: { triggerscript: [luaTrigger] } })
c('live-module-lua-trigger', ROW, TEXT, character(rule('traveler', 'x')), modules({ aTrigger: [luaTrigger] }))
c('live-display-trigger', ROW, TEXT, { character: { triggerscript: [displayTrigger] } })
c('live-plugin-hook', ROW, TEXT, character(rule('traveler', 'x')), { plugins: 1 })
c('live-inject', ROW, TEXT, character(rule('traveler', '@@inject')))
c('live-inject-action', ROW, TEXT, preset(rule('traveler', '', 'g<inject>')))
c('live-repeat-back', ROW, TEXT, modules({ a: [rule('Code \\d+', '@@repeat_back end')] }))
c('live-all', ROW, TEXT, character(rule('traveler', '@@inject'), rule('Code', '@@repeat_back')),
    { character: { triggerscript: [luaTrigger, displayTrigger] }, plugins: 2 })
c('live-recovery', ROW, TEXT, character(rule('traveler', '@@inject')), { recovery: true })
c('live-startup-excluded', ROW, TEXT, preset(rule('traveler', '@@inject')), { startupExclusions: ['regex'] })
c('live-greeting', -1, 'Welcome.', character(rule('Welcome', '@@repeat_back start')))
c('live-not-display-inject', ROW, TEXT, character(rule('traveler', '@@inject', undefined, 'editoutput'), rule('Code', 'C')))
c('live-not-display-trigger', ROW, TEXT, character(rule('traveler', 'x')), { character: { triggerscript: [{ ...displayTrigger, type: 'output' }] } })

// The live pass sees Lua's text and writes before the declarative display trigger. Each plugin appends its index.
const setDisplay = (value, valueType = 'value') => ({ type: 'v2SetDisplayState', valueType, value, indent: 0 })
const display = (...effect) => ({ ...displayTrigger, effect })
const append = (suffix) => display(
    { type: 'v2GetDisplayState', outputVar: 'cur', indent: 0 },
    { type: 'v2ConcatString', source1: 'cur', source1Type: 'var', source2: suffix, source2Type: 'value', outputVar: 'cur', indent: 0 },
    setDisplay('cur', 'var'))
c('live-trigger-order', 3, 'start', { plugins: 2, previousTriggerId: 'earlier',
    lua: { value: 'from Lua', setChat: [4, 'new tail'], setVar: ['mood', 'bright'] },
    character: { triggerscript: [luaTrigger, { ...append('|{{trigger_id}}|{{getvar::mood}}|{{lastmessage}}'),
        conditions: [{ type: 'chatindex', operator: '=', value: '5' }] }] } },
    modules({ aTrigger: [append('|module')] }),
    character(rule('plugin1', '{{getvar::mood}}/{{lastmessage}}/{{trigger_id}}/{{chat_index}}/{{role}}')))
c('live-trigger-any-mode', ROW, TEXT, { character: {
    triggerscript: [{ ...luaTrigger, effect: [...luaTrigger.effect, setDisplay('after Lua')] }],
} }, modules({ aTrigger: [{ ...luaTrigger, effect: [{ type: 'triggercode', code: '' }, ...append('|from code').effect] }] }))
c('live-trigger-empty', ROW, TEXT, { character: { triggerscript: [display(setDisplay(''))] }, plugins: 1 })
c('live-trigger-error', ROW, TEXT, { live: true, character: { triggerscript: [display(setDisplay('discard'), setDisplay('bad', 'var'))] },
    conversation: { scriptstate: { $bad: { toString: 'x' } } }, plugins: 1 })
c('live-trigger-greeting', -1, 'Welcome', { character: { triggerscript: [append('|{{getvar::tmpl}}')] }, plugins: 1 },
    character(rule('Welcome', '{{isfirstmsg}}|{{chat_index}}|{{role}}')))
c('live-recovery-all', ROW, '{{user}}|{{role}}|{{chat_index}}', { recovery: true, plugins: 1,
    character: { triggerscript: [luaTrigger, append('skip')] } }, character(rule('Rin', 'skip')))
c('live-inject-cbs', 4, 'Keep secret.', character(rule('Keep', 'KEPT'), rule('secret', '@@inject'), rule('KEPT', '[{{lastmessage}}]')))
c('live-lua-repeat', 3, 'No number', character(rule('Code [0-9]+', '@@repeat_back end')),
    { character: { triggerscript: [luaTrigger] }, lua: { setChat: [1, 'Code 88'] } })
c('live-cache', 3, 'Show', { plugins: 1, repeat: true, character: { triggerscript: [luaTrigger, append('!')] } },
    character(rule('Show', '@@emo happy'), rule('Show', '{{random::red,blue}}')), { random: [0.75] })
c('live-no-unsafe-dependencies', 3, '{{chat_index}}|{{role}}|{{previoususerchat}}', { live: true })

c('live-model-flags', 3, '{{prefillsupported}}', { live: true, preset: { enableCustomFlags: true, customFlags: [4] } })
c('live-model-format', 3, '{{metadata::modelformat}}', { live: true, preset: { aiModel: 'reverse_proxy', customAPIFormat: 2 } })
c('live-trigger-random', ROW, TEXT, { random: [0.1, 0.8], character: { triggerscript: [display(
    { type: 'v2Random', min: '1', minType: 'value', max: '10', maxType: 'value', outputVar: 'r', indent: 0 }, setDisplay('r', 'var'))] } },
    character(rule('[0-9]+', '$&|{{random::red,blue}}')))
c('live-mixed-writes', ROW, TEXT, { lua: { value: 'post-Lua secret', append: 'appended once', setVar: ['mood', 'new mood'] },
    character: { triggerscript: [luaTrigger] } }, character(rule('secret', '@@inject'), rule('post-Lua', '{{getvar::mood}}')))

c('live-plugin-failure', ROW, TEXT, { lua: { value: 'changed', append: 'kept on failure' }, plugins: 1, pluginError: 'hook failed',
    character: { triggerscript: [luaTrigger, append('!')] } }, character(rule('changed', '@@inject')))

// --- the transient reply after the stored messages ---
c('transient-replace', 0, 'Live reply 5.', reply, character(rule('Live', 'Streamed')))
c('transient-history', 0, 'Live reply 5.', reply, character(rule('Live', '{{lastmessage}}|{{chat_index}}|{{previoususerchat}}')))
// `@@inject` removes its match. Its write goes through the state proxy of the forked context, so the later rules' CBS
// still reads the reply as it came.
c('transient-inject', 0, 'Live secret reply.', reply, character(rule('Live', 'LIVE'), rule('secret ', '@@inject'), rule('reply', '[{{lastmessage}}]')))
c('transient-inject-action', 0, 'Live secret reply.', reply, character(rule('Live', 'LIVE'), rule('secret', '', 'g<inject>'),
    rule('reply', '[{{lastmessage}}]')))
c('transient-inject-twice', 0, 'Keep A and B.', reply, character(rule('A', '@@inject'), rule('B', '@@inject'), rule('Keep', '{{lastmessage}}')))
c('transient-inject-no-match', 0, 'Live reply.', reply, character(rule('absent', '@@inject'), rule('Live', '{{lastmessage}}')))
c('transient-module-inject', 0, 'Live secret.', reply, modules({ a: [rule('Live', 'Now'), rule(' secret', '@@inject'), rule('Now', '{{lastmessage}}|')] }))
c('transient-repeat-back', 0, 'Live reply.', reply, character(rule('Code \\d+', '@@repeat_back')))
c('transient-repeat-back-end', 0, 'Live reply.', reply, character(rule('Code \\d+', '@@repeat_back end')))
c('transient-repeat-back-start', 0, 'Live reply.', reply, character(rule('Code \\d+', '@@repeat_back start')))
c('transient-repeat-back-end-nl', 0, 'Live reply.', reply, character(rule('Code \\d+', '@@repeat_back end_nl')))
c('transient-repeat-back-start-nl', 0, 'Live reply.', reply, character(rule('Code \\d+', '@@repeat_back start_nl')))
c('transient-repeat-back-unknown-position', 0, 'Live reply.', reply, character(rule('Code \\d+', '@@repeat_back middle')))
c('transient-repeat-back-action', 0, 'Live reply.', reply, character(rule('Code \\d+', '', 'g<repeat_back>')))
c('transient-repeat-back-present', 0, 'Live Code 7.', reply, character(rule('Code \\d+', '@@repeat_back end')))
c('transient-repeat-back-no-match', 0, 'Live reply.', reply, character(rule('Absent \\d+', '@@repeat_back end'), rule('Live', 'L')))
c('transient-repeat-back-user', 0, 'Live reply.', reply, { transient: { role: 'user' } }, character(rule('Good', '@@repeat_back end')))
c('transient-repeat-back-greeting', 0, 'Live reply.', reply, onlyUser, character(rule('\\d+', '@@repeat_back end')))
c('transient-repeat-back-alternate', 0, 'Live reply.', reply, onlyUser, character(rule('\\d+', '@@repeat_back start')),
    { conversation: { fmIndex: 1 } })
c('transient-repeat-back-missing-greeting', 0, 'Live reply.', reply, onlyUser,
    character(rule('\\d+', '@@repeat_back end'), rule('Live', 'L')), { conversation: { fmIndex: 5 } })
// A text `fmIndex` is a property key of `alternateGreetings`: only its canonical index form reads an element.
c('transient-repeat-back-text-index', 0, 'Live reply.', reply, onlyUser, character(rule('\\d+', '@@repeat_back start')),
    { conversation: { fmIndex: '1' } })
c('transient-repeat-back-text-key', 0, 'Live reply.', reply, onlyUser,
    character(rule('\\d+', '@@repeat_back start'), rule('Live', 'L')), { conversation: { fmIndex: '01' } })
c('transient-emo', 0, 'Live happy reply.', reply, character(rule('happy', '@@emo happy')))
c('transient-move-top', 0, 'Live reply 12.', reply, character(rule('\\d+', '@@move_top #$&')))
c('transient-plugin-hook', 0, 'Live reply.', reply, character(rule('Live', 'L')), { plugins: 1 })
c('transient-recovery', 0, 'Live {{user}} secret.', reply, character(rule('secret', '@@inject')), { recovery: true })
c('transient-startup-excluded', 0, 'Live reply.', reply, preset(rule('Live', 'P')), character(rule('reply', 'C')),
    { startupExclusions: ['regex'] })
c('transient-cbs-pattern', 0, 'Live scripted mood.', reply, character(rule('{{getvar::mood}}', 'M', 'g<cbs>')))

writeFileSync(`${dir}display-regex.cases.json`, `{"schema":1,"defaults":${JSON.stringify({ now, timeZone: 'UTC', viewport: [1024, 768] })},"base":${JSON.stringify(base)},"cases":[\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`)
console.log(`${cases.length} cases`)
