// Writes the synthetic case file of the text service oracle (tests/fixtures/rust-core/text/service.cases.json): what the
// TypeScript engine makes of text outside a send and outside the chat screen, over the records of the display CBS
// cases. Add cases here, run `node benchmarks/rust-core-oracles/text-service.cases.mjs`, then regenerate the expected
// file with RUST_CORE_ORACLE_WRITE=1.
//
// A case is { id, kind, …, root?, preset?, character?, conversation?, messages?, selected?, now?, timeZone?, viewport?,
// random? }. Each record override is merged over the base record field by field; `messages` replaces the base messages
// and `selected: false` selects no character. The kinds add:
// - cbs: { texts: TextInput[], options?, locale? }, where `locale` marks texts that show a message's local time;
// - scripts: { text, index?, conditions? };
// - display: { text }, an `editdisplay` text that belongs to no message and no character;
// - lore: nothing;
// - markdown: { texts, postTranslation?, inline?, tex?, code? }, where `tex` are the formulas and `code` the [language, code]
//   blocks that the page renders for each text.
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const fixtures = new URL('../../tests/fixtures/rust-core/', import.meta.url)
const displayCbs = JSON.parse(readFileSync(new URL('render/display-cbs.cases.json', fixtures), 'utf8'))
const { defaults } = displayCbs
// The records of a library that the app has loaded before.
const base = { ...displayCbs.base, root: { ...displayCbs.base.root, formatversion: 5 } }
const row = (role, data, chatId, extra = {}) => ({ role, data, chatId, time: base.messages[0].time, ...extra })

const cases = []
const ids = new Set()
function add(id, kind, values) {
    if (ids.has(id)) throw new Error(`duplicate ${id}`)
    ids.add(id)
    cases.push({ id, kind, ...values })
}
const cbs = (id, texts, values = {}) => add(id, 'cbs', { texts: [texts].flat().map((text) => typeof text === 'string' ? { text } : text), ...values })

// --- what a caller passes besides the text ---
const names = '{{user}}|{{char}}|{{bot}}|{{persona}}|{{role}}|{{chatindex}}|{{isfirstmsg}}|{{lastmessageid}}'
cbs('without-arguments', names)
cbs('index-and-role', [{ text: names, index: 1 }, { text: names, index: 2, role: 'char' }, { text: names, index: 99 }])
cbs('conditions', [{ text: names, conditions: { firstmsg: true, chatRole: 'char' } }, { text: names, conditions: { chatRole: 'user' } }])
cbs('consistent-char', '{{user}}|{{char}}|{{persona}}', { options: { consistantChar: true } })
cbs('tokenize-accurate', ['{{user}}|{{char}}|{{blank}}|{{unixtime}}', '{{getvar::mood}}'], { options: { tokenizeAccurate: true } })
cbs('tokenize-accurate-consistent', '{{user}}|{{char}}|{{persona}}|{{getvar::mood}}', { options: { tokenizeAccurate: true, consistantChar: true } })
cbs('tokenize-accurate-constants', ['{{random::a,b,c}}|{{pick::a,b,c}}|{{roll::6}}', '{{time}}|{{date}}|{{isotime}}|{{isodate}}|{{messagetime}}|{{messagedate}}|{{idleduration}}|{{messageidleduration}}',
    '{{lastmessage}}|{{lastmessageid}}|{{previouscharchat}}|{{previoususerchat}}|{{role}}|{{history}}'], { options: { tokenizeAccurate: true }, random: [0.9, 0.9, 0.9] })
cbs('tokenize-accurate-no-character', [names, '{{mainprompt}}|{{jb}}|{{model}}'], { selected: false, options: { tokenizeAccurate: true } })
cbs('rm-var', [{ text: 'a{{setvar::mood::x}}b{{getvar::mood}}{{addvar::count::1}}', rmVar: true }])
cbs('run-var', [{ text: '{{setvar::mood::x}}{{addvar::count::2}}{{setdefaultvar::fresh::v}}{{setdefaultvar::color::red}}[{{getvar::mood}}|{{getvar::count}}]', runVar: true },
    '{{getvar::mood}}|{{getvar::count}}|{{getvar::fresh}}|{{getvar::color}}'])
cbs('run-var-block', [{ text: '{{#if {{equal::{{getvar::mood}}::scripted mood}}}}{{setvar::seen::yes}}{{/if}}{{getvar::seen}}', runVar: true }])
cbs('visualize', [{ text: 'a {{setvar::mood::x}} {{getvar::mood}} {{char}} {{unknown::x}}', visualize: true }])
cbs('blocks', '{{#when::{{getvar::flag}}::is::true}}yes{{:else}}no{{/when}}|{{#each {{makearray::a::b}} as item}}[{{slot::item}}]{{/each}}|{{#puredisplay}}{{user}}{{/puredisplay}}')
cbs('functions', '{{#func greet name}}Hi {{arg::0}}{{/func}}{{call::greet::{{user}}}}')
cbs('empty', ['', ' ', '{{', '}}', '{{}}'])
cbs('slot-tokens', '{{slot}}|{{slot::time}}|{{slot::data}}')

// --- without a character ---
cbs('no-character', [names, { text: names, charaName: 'Named' }, '{{getvar::mood}}|{{lastmessage}}|{{mainprompt}}|{{getglobalvar::shared}}'], { selected: false })
cbs('no-character-consistent', '{{user}}|{{char}}', { selected: false, options: { consistantChar: true } })
cbs('named-character', [{ text: '{{char}}|{{bot}}', charaName: 'Named' }])

// --- records that a screen edits before a save ---
cbs('persona-renamed', '{{user}}|{{persona}}', { root: { personas: [{ id: 'persona-a', name: 'Rena', personaPrompt: 'Renamed {{user}}.', note: '', icon: '' }] } })
cbs('persona-bound', '{{user}}|{{persona}}', { conversation: { bindedPersona: 'persona-b' } })
cbs('author-note-preset', '{{authornote}}', { root: { authorNotePresets: [{ id: 'note-a', name: 'Note', note: 'Preset note.' }] }, conversation: { note: '', authorNotePreset: { id: 'note-a', fingerprint: '' } } })
cbs('module-added', '{{module_enabled::gamma}}|{{module_assetlist::gamma}}|{{lorebook}}', { root: {
    modules: [...base.root.modules, { id: 'module-c', name: 'Gamma', description: '', namespace: 'gamma', assets: [['gamma-asset', 'path-gamma', 'png']],
        lorebook: [{ ...base.root.modules[0].lorebook[0], key: 'gamma', content: 'Gamma lore.' }] }], enabledModules: ['module-c'] } })
cbs('module-of-preset', '{{module_enabled::beta}}|{{module_assetlist::beta}}', { preset: { moduleIntergration: 'beta' } })
cbs('module-of-character', '{{module_enabled::beta}}|{{module_assetlist::beta}}', { character: { modules: ['module-b'] } })
cbs('custom-model', '{{model}}|{{metadata::modelname}}|{{metadata::modelinternalid}}|{{prefillsupported}}', { preset: { aiModel: 'xcustom:::one' },
    root: { customModels: [{ id: 'xcustom:::one', internalId: 'custom-id', name: 'Custom', url: '', key: '', format: 0, tokenizer: 0, params: '', flags: [6] }] } })
cbs('custom-flags', '{{prefillsupported}}', { preset: { aiModel: 'gpt-5.5', enableCustomFlags: true, customFlags: [6] } })
cbs('fields-cleared', '[{{personality}}|{{description}}|{{scenario}}|{{exampledialogue}}|{{mainprompt}}|{{jb}}|{{globalnote}}|{{authornote}}|{{getvar::mood}}]', {
    character: { personality: '', desc: '', scenario: '', exampleMessage: '', defaultVariables: '', nickname: '' },
    preset: { mainPrompt: '', jailbreak: '', globalNote: '', templateDefaultVariables: '', promptTemplate: [] },
    conversation: { note: '', scriptstate: {} },
})
cbs('messages-changed', ['{{lastmessage}}|{{lastmessageid}}|{{lastusermessage}}|{{lastcharmessage}}', { text: '{{previouscharchat}}|{{previoususerchat}}', index: 2 }, '{{history}}'], {
    messages: [row('user', 'New first.', 'n0'), row('char', 'New second.', 'n1'), row('user', 'New third.', 'n2')],
})
cbs('messages-removed', '[{{lastmessage}}]|{{lastmessageid}}|[{{history}}]', { messages: [] })
cbs('random', [{ text: '{{random::a,b,c}}|{{roll::20}}' }, '{{random}}', { text: '{{pick::a,b,c}}', index: 2 }, '{{pick::a,b,c}}'], { random: [0.4, 0.2, 0.75] })
cbs('message-time', [{ text: '{{messagetime}}|{{messagedate}}', index: 1 }, 'plain', { text: '{{messagetime}}', index: 4 }], { locale: [0, 2] })
cbs('epoch-clock', '{{date::YYYY/MM/DD HH:mm::1700000000000}}|{{date::YYYY::0}}', { timeZone: 'America/New_York' })

// Every main pass of the display cases as free text. The style passes are the renderer's.
for (const { id, index, text, rustDecline: _, ...values } of displayCbs.cases) {
    if (/^(style|clock-format-argument)/.test(id)) continue
    const locale = /messagetime|messagedate/.test(text) && index >= 0 ? { locale: [0] } : {}
    add(`display-${id}`, 'cbs', { texts: [{ text, ...(index >= 0 ? { index } : { conditions: { firstmsg: true, chatRole: 'char' } }) }], ...values, ...locale })
}

// --- the editprocess scripts ---
const script = (find, replacement, extra = {}) => ({ comment: '', in: find, out: replacement, type: 'editprocess', ...extra })
const scripts = (id, text, rules, values = {}) => add(id, 'scripts', { text, ...values, character: { customscript: rules, ...values.character } })
scripts('script-none', 'Hello {{user}}.', [])
scripts('script-replace', 'cat Cat cat', [script('cat', 'dog'), script('dog', '{{char}}', { ableFlag: true, flag: 'i' }), script('Cat', 'never', { type: 'editdisplay' })])
scripts('script-cbs-pattern', 'Rin and Mika', [script('{{user}}', '[{{persona}}]', { ableFlag: true, flag: 'g<cbs>' })])
scripts('script-groups', '2026-01-15', [script('(?<y>\\d+)-(\\d+)-(\\d+)', '$3/$2/$<y> $& $$')])
scripts('script-invalid', 'text', [script('(', 'x'), script('t', 'T')])
scripts('script-variables', 'x', [script('x', '{{setvar::mood::y}}{{getvar::mood}}|{{getvar::count}}')])
scripts('script-order', 'a', [script('a', 'b', { ableFlag: true, flag: 'g<order 1>' }), script('a', 'c', { ableFlag: true, flag: 'g<order 5>' })])
scripts('script-emotion', 'smile', [script('smile', '@@emo happy'), script('smile', '@@emo missing'), script('mile', '@@emo sad')])
scripts('script-inject', 'A [note] B [note]', [script('\\[note\\]', '@@inject'), script('B', 'C')], { index: 3 })
scripts('script-inject-twice', 'a1b2', [script('1', '@@inject'), script('2', '@@inject')], { index: 0 })
scripts('script-inject-without-index', 'A [note]', [script('\\[note\\]', '@@inject')])
scripts('script-move', 'one two three', [script('two', '@@move_top $&!'), script('one', '@@move_bottom <$&>')])
for (const where of ['', ' end', ' start', ' end_nl', ' start_nl']) {
    scripts(`script-repeat-back${where.replace(/[ _]/g, '-')}`, 'none', [script('(harbor|traveler|Hello)', `@@repeat_back${where}`)], { index: 4 })
}
scripts('script-repeat-back-greeting', 'none', [script('Welcome', '@@repeat_back end')], { index: 0 })
scripts('script-repeat-back-alternate', 'none', [script('greeting two', '@@repeat_back end')], { index: 1, conversation: { fmIndex: 1 } })
scripts('script-sources', 'c p m', [script('c', '1')], { preset: { regex: [script('p', '2')] },
    root: { modules: [{ ...base.root.modules[0], regex: [script('m', '3')] }, base.root.modules[1]] } })
scripts('script-conditions', '{{role}}', [script('x', '{{isfirstmsg}}|{{role}}|{{chatindex}}')], { text: 'x', index: 2, conditions: { chatRole: 'char', firstmsg: false } })
scripts('script-history', 'x', [script('x', '{{lastmessage}}|{{previouscharchat}}|{{lastusermessage}}')], { index: 4 })

// CBS that a result holds is read again, up to five times, before the next rule.
const nested = { conversation: { scriptstate: { $mood: 'scripted mood', $inner: '{{getvar::mood}}', $outer: '{{getvar::inner}}', $loop: 'x{{getvar::loop}}' } } }
scripts('script-again', '{{getvar::outer}} a b', [script('a', '{{getvar::outer}}'), script('scripted', 'matched'), script('b', '@@move_top {{getvar::outer}}')], nested)
scripts('script-again-limit', '{{getvar::loop}} a', [script('absent', 'A'), script('a', 'a')], nested)
scripts('script-again-limit-changed', '{{getvar::loop}} a', [script('a', 'A')], nested)
scripts('script-again-inject', '{{getvar::loop}} a', [script('a', '@@inject')], { ...nested, index: 3 })
scripts('script-toggles', 'a', [script('a', '{{getglobalvar::toggle_flag}}|{{getglobalvar::toggle_name}}|{{#when::toggle::flag}}on{{:else}}off{{/when}}')],
    { preset: { customPromptTemplateToggle: 'flag=Flag\nname=Name=text' } })

// --- the editdisplay pass of a text without a message ---
const shown = (find, replacement, extra = {}) => script(find, replacement, { type: 'editdisplay', ...extra })
const setsDisplay = (value, extra = {}) => ({ comment: '', type: 'display', conditions: [], ...extra,
    effect: [{ type: 'v2SetDisplayState', value, valueType: 'value', indent: 0 }] })
const withModule = (fields) => ({ modules: [{ ...base.root.modules[0], ...fields }, base.root.modules[1]], enabledModules: ['module-a'] })
const display = (id, text, values = {}) => add(id, 'display', { text, ...values })
display('display-pass-plain', '{{user}} and {{char}}|{{role}}|{{chatindex}}|{{isfirstmsg}}|{{lastmessage}}|{{getvar::mood}}')
display('display-pass-scripts', 'c p m', { preset: { regex: [shown('p', '{{char}}'), script('p', 'never')] },
    character: { customscript: [shown('c', 'never')] }, root: withModule({ regex: [shown('m', '{{getvar::mood}}')] }) })
display('display-pass-again', '{{getglobalvar::nested}} a', { root: { globalChatVariables: { nested: '{{getglobalvar::inner}}', inner: 'read' } },
    preset: { regex: [shown('a', '{{getglobalvar::nested}}'), shown('read', '<$&>')] } })
display('display-pass-actions', 'a b c d', { character: { emotionImages: [['happy', 'image']] }, preset: { regex: [
    shown('a', '@@emo happy'), shown('b', '@@inject'), shown('none', '@@repeat_back end'), shown('d', '@@move_top [$&]')] } })
display('display-pass-trigger', 'text', { preset: { regex: [shown('seen', '<$&>')] }, character: { triggerscript: [setsDisplay('seen {{char}} {{lastmessage}} {{getvar::mood}}')] } })
display('display-pass-trigger-conditions', 'text', { character: { triggerscript: [
    setsDisplay('{{none}}count', { conditions: [{ type: 'chatindex', operator: '=', value: String(base.messages.length) }] }),
    setsDisplay('wrong', { conditions: [{ type: 'chatindex', operator: '=', value: '0' }] })] } })
for (const [name, value, depth] of [['recent', base.messages.at(-1).data, 1], ['old', base.messages[0].data, 1], ['deep', base.messages[0].data, base.messages.length], ['all', base.messages[0].data, 0]]) {
    display(`display-pass-trigger-exists-${name}`, 'text', { character: { triggerscript: [
        setsDisplay('found', { conditions: [{ type: 'exists', type2: 'loose', value, depth }] })] } })
}
display('display-pass-module-trigger', 'text', { root: withModule({ trigger: [setsDisplay('module {{user}}')] }) })
display('display-pass-other-trigger', 'text', { character: { triggerscript: [setsDisplay('never', { type: 'output' })] } })
display('display-pass-lua-module', 'text', { root: withModule({ trigger: [{ comment: '', type: 'start', conditions: [],
    effect: [{ type: 'triggerlua', code: "listenEdit('editDisplay', function(id, text) return 'lua ' .. text end)" }] }] }) })
display('display-pass-random', '{{random::a,b,c}}', { preset: { regex: [shown('[abc]', '$&{{roll::20}}')] }, random: [0.4, 0.2, 0.6, 0.75] })
// The TypeScript pass refuses a text that reads the conversation while no character is selected; the core evaluates it.
display('display-pass-no-character', '{{user}}|{{char}}|p|m', { selected: false, preset: { regex: [shown('p', '[{{char}}]')] },
    character: { triggerscript: [setsDisplay('never')] }, root: withModule({ regex: [shown('m', 'module')], trigger: [setsDisplay('never')] }) })

// --- lore activation ---
const L = (content, fields = {}) => ({ key: '', secondkey: '', insertorder: 100, comment: '', content, mode: 'normal', alwaysActive: false,
    selective: false, useRegex: false, ...fields })
const lore = (id, globalLore, values = {}) => add(id, 'lore', { ...values,
    root: { loreBookDepth: 5, loreBookToken: 800, enabledModules: [], ...values.root },
    character: { globalLore, ...values.character }, conversation: { localLore: [], ...values.conversation } })
lore('lore-none', [])
lore('lore-keys', [L('Harbor lore for {{user}}.', { key: 'harbor', comment: 'Harbor' }), L('Never.', { key: 'griffin' }), L('Always {{char}}.', { alwaysActive: true, insertorder: 5 })])
lore('lore-sources', [L('Global.', { key: 'harbor' })], { root: { enabledModules: ['module-a'], modules: [{ ...base.root.modules[0], lorebook: [L('Module.', { key: 'quiet' })] }] },
    conversation: { localLore: [L('Local.', { key: 'traveler' })] } })
const loreModule = (id, fields = {}) => ({ ...base.root.modules[1], id, namespace: `${id}-space`, lorebook: [L(`${id}.`, { alwaysActive: true })], ...fields })
lore('lore-module-scopes', [], { root: { enabledModules: ['everywhere'],
    modules: ['off', 'everywhere', 'of-character', 'of-chat', 'of-preset'].map((id) => loreModule(id)),
    personas: [{ ...base.root.personas[1], embeddedModule: loreModule('of-persona') }] },
    character: { modules: ['of-character-space'] }, conversation: { modules: ['of-chat'], bindedPersona: 'persona-b' }, preset: { moduleIntergration: 'of-preset' } })
lore('lore-module-embedded-twice', [], { root: { enabledModules: ['everywhere'], modules: [loreModule('everywhere')],
    personas: [{ ...base.root.personas[1], embeddedModule: loreModule('everywhere', { lorebook: [L('Repeated.', { alwaysActive: true })] }) }] },
    conversation: { bindedPersona: 'persona-b' } })
lore('lore-decorators', [L('@@depth 2\n@@role assistant\n@@priority 7\nDeep.', { key: 'harbor' }), L('@@inject_lore Harbor\nInjected.', { key: 'harbor' }),
    L('Base.', { key: 'harbor', comment: 'Harbor' }), L('@@activate_only_after 2\nAfter.', { alwaysActive: true }), L('@@depth x\nBad.', { alwaysActive: true })])
lore('lore-keep-after-match', [L('@@keep_activate_after_match\nKept.', { key: 'harbor', id: 'kept' }), L('@@dont_activate_after_match\nOnce.', { key: 'harbor', id: 'once' })])
lore('lore-kept', [L('@@keep_activate_after_match\nKept.', { key: 'griffin', id: 'kept' }), L('@@dont_activate_after_match\nOnce.', { key: 'harbor', id: 'once' })],
    { conversation: { scriptstate: { $__internal_ka_kept: 'true', $__internal_da_once: 'true' } } })
lore('lore-scan-depth', [L('Old.', { key: 'hello' }), L('Recent.', { key: 'good' }), L('@@scan_depth 5\nDeep scan.', { key: 'hello' })], { character: { loreSettings: { tokenBudget: 800, scanDepth: 1, recursiveScanning: false } } })
lore('lore-recursive', [L('Mentions a griffin.', { key: 'harbor' }), L('Griffin.', { key: 'griffin' })], { character: { loreSettings: { tokenBudget: 800, scanDepth: 5, recursiveScanning: true } } })
lore('lore-budget', [L('First entry of the harbor lore.', { key: 'harbor', insertorder: 1 }), L('Second entry of the harbor lore, which is longer than the first.', { key: 'harbor', insertorder: 2 }),
    L('Third.', { key: 'harbor', insertorder: 3 })], { root: { loreBookToken: 12 } })
// The start of the app raises the budget and rewrites the module's lorebook, and stores neither.
lore('lore-old-format', [L('First entry of the harbor lore.', { key: 'harbor', insertorder: 1 }), L('Second entry of the harbor lore.', { key: 'harbor', insertorder: 2 })], { root: {
    formatversion: 4, loreBookToken: 12, enabledModules: ['module-a'], modules: [{ ...base.root.modules[0], lorebook: [L('@@@end\nModule of <char>.', { alwaysActive: true })] }] } })
lore('lore-probability', [L('@@probability 50\nLikely.', { key: 'harbor' }), L('@@probability 50\nUnlikely.', { key: 'harbor' }), L('{{random::x,y}}', { alwaysActive: true })], { random: [0.1, 0.9, 0.6, 0.6, 0.6, 0.6] })
lore('lore-variables', [L('{{getvar::mood}} {{getglobalvar::shared}}', { alwaysActive: true }), L('{{lastmessage}}', { key: '{{getvar::color}}, harbor' })])
lore('lore-messages', [L('Matched.', { key: 'griffin' })], { messages: [row('user', 'A griffin!', 'n0')] })
// The match log names the speaker of the message that matched.
lore('lore-speaker', ['known', 'absent', 'named'].map((key) => L(`${key}.`, { key })), { messages: [
    row('char', 'A known one.', 'n0', { saying: 'character' }), row('char', 'An absent one.', 'n1', { saying: 'absent' }), row('char', 'A named one.', 'n2', { name: 'Guest' }),
], root: { loreBookDepth: 3 } })
lore('lore-empty-history', [L('Never.', { key: 'harbor' }), L('Always.', { alwaysActive: true })], { messages: [] })

// --- Markdown ---
const markdown = (id, texts, values = {}) => add(id, 'markdown', { texts, tex: texts.map(() => []), code: texts.map(() => []), ...values })
markdown('markdown-texts', ['**bold** *italic* ~~gone~~', '# Title\n\n- a\n- b\n\n> quote', '"spoken" and \'thought\'', '<div>raw</div>\n\n<script>x</script>', '', 'line one\nline two'])
markdown('markdown-code', ['```js\nlet a = 1\n```', '`inline`'])
markdown('markdown-math', ['before $$x^2$$ after', '$$\\frac{1}{2}$$ and $$\\bad{$$'], { tex: [['x^2'], ['\\frac{1}{2}', '\\bad{']] })
markdown('markdown-inline', ['plain', '**bold** and "spoken"', 'one\n\ntwo\n', '\n    # Title\n    - a\n', 'a & b <b>c</b>', '', '$$x$$ *y*'],
    { inline: true, tex: [[], [], [], [], [], [], ['x']] })
markdown('markdown-quotes', ['"spoken" and \'thought\''], { root: { customQuotes: true, customQuotesData: ['<<', '>>', '<', '>'] } })
markdown('markdown-plain-quotes', ['"spoken"\n\n> quote'], { root: { unformatQuotes: true, blockquoteStyling: true } })
markdown('markdown-translation', ['<div>\n    <b>x</b>\n    kept\n</div>\n\ntext **b**\n\n```js\nlet a = "<b>"\n```\n\n```zzz\nplain\n```'], { postTranslation: true, code: [[['javascript', 'let a = "<b>"\n']]] })

const file = { schema: 1, defaults, base, cases }
const dir = new URL('text/', fixtures)
mkdirSync(dir, { recursive: true })
writeFileSync(fileURLToPath(new URL('service.cases.json', dir)),
    `{"schema":1,"defaults":${JSON.stringify(file.defaults)},"base":${JSON.stringify(base)},"cases":[\n${cases.map((entry) => JSON.stringify(entry)).join(',\n')}\n]}\n`)
console.log(`${cases.length} cases`)
