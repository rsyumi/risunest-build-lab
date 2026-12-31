// Writes the synthetic case file of the display CBS oracle (tests/fixtures/rust-core/render/display-cbs.cases.json):
// what the chat screen's CBS pass makes of one message through the bounded live parser projection, the main
// `processScriptFull(…, 'editdisplay', …)` pass and the CBS pass on each `<risu-style>` of its result. Add cases here,
// run `node benchmarks/rust-core-oracles/render-display-cbs.cases.mjs`, then regenerate the expected file with
// RUST_CORE_ORACLE_WRITE=1.
//
// A case is { id, index, text, root?, preset?, character?, conversation?, messages?, viewport?, now?, timeZone?,
// random? }. Each record override is merged over the base record field by field; `messages` replaces
// the base messages. `text` becomes the `data` of message `index`, or for `index: -1` the greeting the conversation's
// `fmIndex` selects. `viewport` is `[innerWidth, innerHeight]`, `now` the clock, `timeZone` the zone of `Date` and
// `Intl`, each defaulting to the file's `defaults`; `random` holds the `Math.random()` values the parse may draw.
import { mkdirSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const dir = fileURLToPath(new URL('../../tests/fixtures/rust-core/render/', import.meta.url))
mkdirSync(dir, { recursive: true })

const now = Date.UTC(2026, 0, 15, 12, 34, 56, 789)
const minute = 60_000
const message = (role, data, chatId, minutesAgo) => ({ role, data, chatId, time: now - minutesAgo * minute })
const lore = (key, content) => ({ key, comment: key, content, mode: 'normal', insertorder: 100, alwaysActive: false, secondkey: '',
    selective: false })

// The records as the app stores them once loaded: loading changes none of the fields the parse reads, which the Rust
// replay reads from a store holding these records as they are.
const base = {
    root: {
        formatversion: 3, botPresetsId: 0, selectedPersona: 0, username: 'Rin', jailbreakToggle: true, language: 'en',
        returnCSSError: true, presetChain: '', plugins: [], loadouts: [],
        personas: [
            { id: 'persona-a', name: 'Rin', personaPrompt: 'Rin persona.', note: '', icon: '' },
            { id: 'persona-b', name: 'Mika', personaPrompt: 'Mika persona.', note: '', icon: '' },
        ],
        globalChatVariables: { shared: 'global value', mood: 'global mood', toggle_flavor: '1' },
        modules: [
            { id: 'module-a', name: 'Alpha', description: '', namespace: 'alpha', lorebook: [{ ...lore('alpha', 'Alpha lore.'), bookVersion: 2 }],
                assets: [['alpha-asset', 'path-alpha', 'png']], customModuleToggle: 'flavor=Flavor' },
            { id: 'module-b', name: 'Beta', description: '', namespace: 'beta', lorebook: [{ ...lore('beta', 'Beta lore.'), bookVersion: 2 }],
                assets: [['beta-asset', 'path-beta', 'webp']] },
        ],
        enabledModules: ['module-a'],
    },
    preset: {
        id: 'preset-a', name: 'Display preset', aiModel: 'claude-sonnet-4-6', subModel: 'gpt-5.5',
        mainPrompt: 'Main prompt text.', jailbreak: 'Jailbreak text.', globalNote: 'Global note text.', maxContext: 8000,
        maxResponse: 300, promptTemplate: [{ type: 'authornote', defaultText: 'Template author note.' }],
        templateDefaultVariables: 'tmpl=template value\nmood=template mood', moduleIntergration: '',
    },
    character: {
        type: 'character', chaId: 'character', name: 'Aria', nickname: 'Ari', chatPage: 0, desc: 'Aria description.',
        personality: 'Curious.', scenario: 'A quiet harbor.', exampleMessage: '<START>\n{{char}}: Hello.',
        firstMessage: 'Welcome, {{user}}.', alternateGreetings: ['Alt greeting one.', 'Alt greeting two.'],
        defaultVariables: 'mood=default mood\ncolor=blue\nsize=12', bias: [], customscript: [], triggerscript: [], newGenData: {},
        emotionImages: [['happy', 'emo-happy'], ['sad', 'emo-sad']],
        additionalAssets: [['banner', 'asset-banner', 'png'], ['theme', 'asset-theme', 'mp3']],
        globalLore: [{ ...lore('harbor', 'Harbor lore.'), bookVersion: 2 }], prebuiltAssetCommand: false, prebuiltAssetExclude: [],
    },
    conversation: {
        id: 'conversation', name: 'Harbor chat', note: 'Conversation note.', fmIndex: -1, localLore: [lore('dock', 'Dock lore.')],
        scriptstate: { $mood: 'scripted mood', $count: 3, $flag: true, $nothing: null, $$double: 'two', plain: 'no dollar' },
        GLGlobalVariables: { local: 'local global', empty: '', nullish: 'null' },
    },
    messages: [
        message('user', 'Hello there.', 'm0', 50),
        message('char', 'Hi, traveler.', 'm1', 40),
        message('user', 'How is the harbor?', 'm2', 30),
        message('char', 'Quiet today.', 'm3', 20),
        message('user', 'Good to hear.', 'm4', 5),
    ],
}

const cases = []
const ids = new Set()
function c(id, index, text, options = {}) {
    if (ids.has(id)) throw new Error(`duplicate ${id}`)
    ids.add(id)
    cases.push({ id, index, text, ...options })
}
// Each pass over the text takes one wrapper off, so the CSS keeps its CBS for the pass of the style element.
const pure = (css, wrappers = 5) => `<style>${'{{#pure}}'.repeat(wrappers)}${css}${'{{/pure}}'.repeat(wrappers)}</style>`

// --- identity, persona and character fields ---
c('names-char-row', 1, '{{user}}|{{char}}|{{bot}}|<user>|<char>')
c('names-user-row', 0, '{{user}}|{{char}}|{{role}}')
c('names-without-nickname', 1, '{{char}}|{{bot}}', { character: { nickname: '' } })
c('persona-selected', 1, '{{user}}|{{persona}}')
c('persona-second-selected', 1, '{{user}}|{{persona}}', { root: { selectedPersona: 1 } })
c('persona-bound', 1, '{{user}}|{{persona}}', { conversation: { bindedPersona: 'persona-b' } })
c('character-fields', 1, '{{personality}}|{{description}}|{{scenario}}|{{exampledialogue}}|{{example_dialogue}}')
c('character-fields-empty', 1, '[{{personality}}]|[{{description}}]|[{{scenario}}]', { character: { personality: '', desc: '', scenario: '' } })
c('prompts', 1, '{{mainprompt}}|{{jb}}|{{jailbreak}}|{{globalnote}}|{{systemnote}}')
c('author-note-conversation', 1, '{{authornote}}')
c('author-note-template', 1, '{{authornote}}', { conversation: { note: '' } })
c('author-note-none', 1, '[{{authornote}}]', { conversation: { note: '' }, preset: { promptTemplate: [] } })

// --- model and settings ---
c('model-fields', 1, '{{model}}|{{axmodel}}|{{jbtoggled}}|{{maxcontext}}')
c('model-jailbreak-off', 1, '{{jbtoggled}}', { root: { jailbreakToggle: false } })
c('metadata-model', 1, '{{metadata::modelname}}|{{metadata::modelshortname}}|{{metadata::modelinternalid}}|{{metadata::modelformat}}|{{metadata::modelprovider}}|{{metadata::modeltokenizer}}')
c('metadata-platform', 1, '{{metadata::version}}|{{metadata::major}}|{{metadata::local}}|{{metadata::node}}|{{metadata::mobile}}|{{metadata::risutype}}|{{metadata::language}}|{{metadata::browserlanguage}}|{{metadata::imateapot}}')
c('metadata-language-unset', 1, '[{{metadata::lang}}]', { root: { language: '' } })
c('model-ollama-hosted', 1, '{{metadata::modelname}}|{{prefill_supported}}', { preset: { aiModel: 'ollama-hosted' } })
c('model-gpt', 1, '{{prefillsupported}}|{{metadata::modelshortname}}|{{model}}', { preset: { aiModel: 'gpt-5.5' } })
c('model-unknown-read', 1, '{{prefillsupported}}', { preset: { aiModel: 'synthetic-unknown-model' } })
c('model-unknown-unread', 1, '{{model}}|{{axmodel}}', { preset: { aiModel: 'synthetic-unknown-model' } })

// --- variables ---
c('variables-captured', 1, '{{getvar::mood}}|{{getvar::color}}|{{getvar::size}}|{{getvar::tmpl}}|{{getvar::count}}|{{getvar::flag}}|{{getvar::nothing}}|{{getvar::plain}}|{{getvar::$double}}|{{getvar::missing}}')
c('variables-dollar-key', 1, '{{getvar::$mood}}|{{getvar::double}}')
c('variables-default-lines', 1, '{{getvar::x}}|{{getvar::empty}}|{{getvar::mood}}|{{getvar::tmpl}}', {
    character: { defaultVariables: 'x=1=2\n=bad\nempty=\nmood=char line one\nmood=char line two' },
    conversation: { scriptstate: {} },
})
c('variables-template-only', 1, '{{getvar::mood}}|{{getvar::tmpl}}', { character: { defaultVariables: '' }, conversation: { scriptstate: {} } })
c('variables-globals', 1, '{{getglobalvar::shared}}|{{getglobalvar::mood}}|{{getglobalvar::local}}|{{getglobalvar::empty}}|{{getglobalvar::nullish}}|{{getglobalvar::missing}}')
c('variables-globals-local-override', 1, '{{getglobalvar::shared}}', { conversation: { GLGlobalVariables: { shared: 'chat override' } } })
c('variables-temp', 1, '{{settempvar::t::temp value}}[{{tempvar::t}}]|[{{gettempvar::t}}]')
c('variables-writes-stay-text', 1, '{{setvar::mood::changed}}|{{getvar::mood}}|{{addvar::count::2}}|{{getvar::count}}|{{setdefaultvar::fresh::v}}|{{getvar::fresh}}')
c('variables-declare', 1, '{{declare::x}}after|{{getvar::x}}')
c('variables-calc', 1, '{{calc::1+2*3}}|{{? {{getvar::count}}+1}}|{{? {{getvar::size}}*2}}')

// --- message index and role ---
const indexText = '{{chatindex}}|{{chat_index}}|{{firstmsgindex}}|{{isfirstmsg}}|{{role}}|{{lastmessageid}}|{{lastmessage}}'
for (const index of [0, 2, 3, 4]) c(`index-${index}`, index, indexText)
c('index-alternate-greeting', 2, '{{firstmsgindex}}', { conversation: { fmIndex: 1 } })
c('previous-rows', 3, '{{previouscharchat}}|{{previoususerchat}}|{{lastcharmessage}}|{{lastusermessage}}')
c('previous-rows-first', 0, '[{{previouscharchat}}]|[{{previoususerchat}}]')
c('previous-chat-log', 3, '{{previouschatlog::1}}|{{previouschatlog::0}}|{{previouschatlog::9}}')
c('previous-chat-log-edges', 4, '{{previouschatlog::3}}|{{previouschatlog::-1}}|{{previouschatlog::5}}|{{previouschatlog::1.5}}|{{previouschatlog::}}|{{previouschatlog::x}}')
c('previous-rows-unmatched-user', 3, '[{{previoususerchat}}]|{{previouscharchat}}', {
    messages: base.messages.map((row) => ({ ...row, role: 'char' })),
})
c('previous-rows-unmatched-char', 4, '[{{previouscharchat}}]|{{previoususerchat}}|{{messageidleduration}}', {
    messages: base.messages.map((row) => ({ ...row, role: 'user' })),
})
// The rows it names are pages apart.
c('previous-rows-far', 69, '{{previouscharchat}}|{{previouschatlog::40}}|{{previouschatlog::0}}|{{messageidleduration}}|{{lastmessageid}}', {
    messages: Array.from({ length: 70 }, (_, row) => message(row === 2 ? 'char' : row === 1 || row === 69 ? 'user' : 'system',
        `Row ${row}.`, `far${row}`, 100 - row)),
})
c('idle-durations', 4, '{{idleduration}}|{{messageidleduration}}')
c('idle-without-times', 4, '{{idleduration}}|{{messageidleduration}}', {
    messages: base.messages.map(({ time: _time, ...row }) => row),
})
c('pick-and-rollp', 2, '{{pick::a,b,c}}|{{rollp::d20}}|{{rollp::3d6}}')
c('random-tape', 2, '{{random::a,b,c}}|{{roll::6}}|{{random}}', { random: [0.1, 0.5, 0.9] })
c('random-pure-names', 2, '{{hash::abc}}|{{upper::abc}}|{{blank}}|{{lower::ABC}}')

// --- the greeting ---
c('greeting-fields', -1, 'Welcome {{user}}|{{chatindex}}|{{isfirstmsg}}|{{role}}|{{lastmessageid}}|{{firstmsgindex}}')
c('greeting-alternate', -1, 'Alternate {{char}}|{{firstmsgindex}}', { conversation: { fmIndex: 1 } })
c('greeting-empty-history', -1, '[{{lastmessage}}]|{{lastmessageid}}|[{{previouscharchat}}]', { messages: [] })
c('greeting-message-time', -1, '{{messagetime}}|{{messagedate}}|{{messageidleduration}}')

// --- clock and time zone ---
const clock = '{{unixtime}}|{{time}}|{{date}}|{{isotime}}|{{isodate}}'
c('clock-utc', 1, clock, { timeZone: 'UTC' })
c('clock-seoul', 1, clock, { timeZone: 'Asia/Seoul' })
c('clock-new-york', 1, clock, { timeZone: 'America/New_York' })
c('clock-new-year-seoul', 1, clock, { timeZone: 'Asia/Seoul', now: Date.UTC(2025, 11, 31, 15, 30, 0, 0) })
c('clock-formats', 1, '{{date::YYYY-MM-DD HH:mm:ss}}|{{time::hh:mm A}}|{{date::dddd MMMM Do}}', { timeZone: 'Asia/Seoul' })
// An instant outside the zone the request captures around `now` and one inside it.
c('clock-format-argument', 1, '{{date::YYYY/MM/DD HH:mm::1700000000000}}', { timeZone: 'America/New_York' })
c('clock-format-argument-in-zone', 1, '{{date::YYYY/MM/DD HH:mm::1768000000000000}}', { timeZone: 'America/New_York' })

// --- WebView state ---
c('screen-desktop', 1, '{{screenwidth}}|{{screenheight}}', { viewport: [1280, 800] })
c('screen-mobile', 1, '{{screenwidth}}|{{screenheight}}', { viewport: [390, 844] })
c('trigger-id', 1, '{{trigger_id}}|{{triggerid}}')

// --- assets, modules and lore ---
c('asset-lists', 1, '{{emotionlist}}|{{assetlist}}')
c('asset-lists-empty', 1, '[{{emotionlist}}]|[{{assetlist}}]', { character: { emotionImages: [], additionalAssets: [] } })
c('asset-display', 1, '{{chardisplayasset}}')
c('asset-display-prebuilt', 1, '{{chardisplayasset}}', { character: { prebuiltAssetCommand: true, prebuiltAssetExclude: ['theme'] } })
c('asset-tags-pass-through', 1, '{{asset::banner}}|{{image::banner}}|{{emotion::happy}}|{{raw::banner}}|{{inlay::abc}}|{{inlayed::abc}}')
c('modules-enabled', 1, '{{module_enabled::alpha}}|{{module_enabled::beta}}|{{module_assetlist::alpha}}|{{module_assetlist::beta}}')
c('modules-chat', 1, '{{module_enabled::alpha}}|{{module_enabled::beta}}', { conversation: { modules: ['module-b'] } })
c('modules-none', 1, '{{module_enabled::alpha}}', { root: { enabledModules: [] } })
c('modules-toggle-variable', 1, '{{getglobalvar::toggle_flavor}}|{{module_enabled::alpha}}')
// A switch and a select that nobody set read `0`, wherever they are defined. A text field reads `null`.
const toggles = 'flag=Flag\nmode=Mode=select=Low,High\nname=Name=text\narea=Area=textarea\nhead=Head=group\n=Line=divider\n=End=groupEnd'
const readToggles = (...names) => names.map((name) => `{{getglobalvar::toggle_${name}}}`).join('|')
c('toggle-unset-of-preset', 1, `${readToggles('flag', 'mode', 'name', 'area', 'head', 'absent')}|{{getglobalvar::flag}}`,
    { preset: { customPromptTemplateToggle: toggles } })
c('toggle-unset-of-module', 1, readToggles('flavor', 'depth', 'scent'), { root: { globalChatVariables: {}, modules: [
    base.root.modules[0], { ...base.root.modules[1], customModuleToggle: 'depth=Depth=select=A,B' },
    { id: 'module-c', name: 'Gamma', description: '', customModuleToggle: 'scent=Scent' }] }, conversation: { modules: ['module-b'] } })
c('toggle-unset-of-character', 1, readToggles('own', 'kind', 'title'), { character: { customModuleToggle: 'own=Own\nkind=Kind=select=A,B\ntitle=Title=text' } })
c('toggle-value-order', 1, readToggles('kept', 'empty', 'nulled', 'shared', 'blank'), {
    preset: { customPromptTemplateToggle: 'kept=Kept\nempty=Empty\nnulled=Nulled\nshared=Shared\nblank=Blank' },
    root: { globalChatVariables: { toggle_kept: '1', toggle_empty: '1', toggle_shared: '1', toggle_blank: '' } },
    conversation: { GLGlobalVariables: { toggle_kept: '2', toggle_empty: '', toggle_nulled: 'null' } } })
c('toggle-unset-conditions', 1, '{{#when::toggle::flag}}on{{:else}}off{{/when}}|{{#when::flag::tis::0}}zero{{:else}}other{{/when}}|'
    + '{{#when::name::tis::null}}null{{:else}}other{{/when}}|{{#if {{getglobalvar::toggle_mode}}}}yes{{/if}}|{{? @toggle_mode+1}}|{{? @toggle_name+1}}',
    { preset: { customPromptTemplateToggle: toggles } })
c('lorebook', 1, '{{lorebook}}')
c('lorebook-read-again', 1, '{{lorebook}}', { character: { globalLore: [{ ...lore('same', 'Global {{user}}'), bookVersion: 2 }] } })

// --- <risu-style> ---
c('style-plain', 1, 'before<style>.a{color:red}</style>after')
c('style-pure-user', 1, pure('.x::after{content:"{{user}}"}') + 'text')
c('style-read-again', 1, pure('.x::after{content:"{{user}}"}', 1) + pure('.x::after{content:"{{char}}"}', 4))
c('style-braces-char', 1, '<style>.x::after{content:"{{bo}}char{{bc}}"}</style>')
c('style-variable', 1, pure('.x{color:{{getvar::color}}}'))
c('style-role', 1, pure('.x::after{content:"{{role}}|{{isfirstmsg}}|{{chatindex}}"}'))
c('style-css-error', 1, pure('{{char}} {'))
c('style-css-error-silent', 1, pure('{{char}} {'), { root: { returnCSSError: false } })
c('style-clock', 1, pure('.x::after{content:"{{unixtime}}"}'))
c('style-greeting', -1, pure('.g::after{content:"{{char}}|{{isfirstmsg}}"}'))
c('style-duplicate', 1, pure('.d{color:{{getvar::color}}}') + 'mid' + pure('.d{color:{{getvar::color}}}'))
c('style-writes-stay-text', 1, pure('.w::after{content:"{{setvar::mood::styled}}{{addvar::count::2}}{{getvar::mood}}{{getvar::count}}"}')
    + pure('.v::after{content:"{{getvar::mood}}"}'))
// Each element runs its own pass in document order; two of one payload that draw different values cannot share an outcome.
c('style-duplicate-random-same', 1, pure('.r::after{content:"{{random}}"}') + 'mid' + pure('.r::after{content:"{{random}}"}'), { random: [0.5, 0.5] })
c('style-duplicate-random', 1, pure('.r::after{content:"{{random}}"}') + 'mid' + pure('.r::after{content:"{{random}}"}'),
    { random: [0.1, 0.9] })
c('style-order-random', 1, pure('.a::after{content:"{{random}}"}') + pure('.b::after{content:"{{random}}"}') + pure('.a::after{content:"{{random}}"}'),
    { random: [0.25, 0.5, 0.25] })
c('style-mixed', 1, '<style>.a{color:red}</style>' + pure('.b::after{content:"{{char}}"}'))
c('style-history', 3, pure('.h::after{content:"{{lastmessage}}"}'))
c('style-escape-close', 1, pure('.e::after{content:"</style>{{char}}"}'))

// --- what the bounded projection leaves to the complete one ---
c('complete-history', 1, '{{history}}')
c('complete-user-history', 1, '{{userhistory}}|{{charhistory}}')
c('complete-message-times', 1, '{{messageunixtimearray}}')
c('complete-dynamic-chat-log', 3, '{{previouschatlog::{{chatindex}}}}')
c('complete-lua-trigger', 1, '{{char}}', { character: { triggerscript: [{ comment: '', type: 'start', conditions: [],
    effect: [{ type: 'triggerlua', code: '' }] }] } })

// What a case without its own `now`, `timeZone` or `viewport` runs with.
const defaults = { now, timeZone: 'UTC', viewport: [1024, 768] }
writeFileSync(`${dir}display-cbs.cases.json`, `{"schema":1,"defaults":${JSON.stringify(defaults)},"base":${JSON.stringify(base)},"cases":[\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`)
console.log(`${cases.length} cases`)
