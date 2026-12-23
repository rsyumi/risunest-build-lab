import { sendCases } from './probe-size.mjs'
// Sends that use many prompt features together. Synthetic.
export function probeCases() {
    let state = 7
    const random = Array.from({ length: 900 }, () => { state = (state * 48271) % 2147483647; return state / 2147483647 })
    const msg = (role, data, chatId, values = {}) => ({ role, data, chatId, ...values })
    const lore = (key, content, extra = {}) => ({ key, secondkey: '', insertorder: 100, comment: key, content, mode: 'normal', alwaysActive: false, selective: false, ...extra })
    const always = (content, extra = {}) => lore('', content, { alwaysActive: true, ...extra })
    const rule = (input, out, extra = {}) => ({ comment: '', type: 'editprocess', in: input, out, ableFlag: false, ...extra })
    const flagged = (input, out, flag, type = 'editprocess') => rule(input, out, { ableFlag: true, flag, type })
    const P = { assistantPrefill: '', postEndInnerFormat: '', sendChatAsSystem: false, sendName: false, utilOverride: false }
    const chat = [
        msg('user', 'Hello, I walk into the *old* library and look for the red key.', 'm-0'),
        msg('char', '"Welcome," the librarian says. <Thoughts>She is suspicious.</Thoughts>The dragon sleeps upstairs.\n[HP: 10/20] [MP: 3/9]\n<status>\nmood: calm\nplace: hall\n</status>', 'm-1'),
        msg('user', 'I ask about the dragon. 용은 어디에 있어?', 'm-2'),
        msg('char', 'She points at the stairs. "Up there," she whispers.\n[HP: 8/20] [MP: 2/9]\n<status>\nmood: afraid\nplace: stairs\n</status>', 'm-3'),
        msg('user', 'I climb quietly and hold the red key.', 'm-4'),
    ]
    const main = (text) => ({ type: 'plain', type2: 'main', text, role: 'system' })
    const all = { type: 'chat', rangeStart: 0, rangeEnd: 'end' }
    const cases = [{ id: 'probe-base' }]
    const add = (id, values) => cases.push({
        id: `probe-${id}`, tokenizer: 'none', capture: 'replacer', now: 1767225600000, random, timeZone: 'Asia/Seoul', messages: chat, ...values,
        preset: { aiModel: 'gpt4o', ...values.preset },
    })
    const count = (name) => `{{addvar::${name}::1}}<${name}={{getvar::${name}}}>`
    const everywhere = {
        root: { jailbreakToggle: true, personas: [{ id: 'persona-a', name: 'Tester', personaPrompt: `Persona ${count('n')}`, note: '', icon: '' }] },
        preset: { mainPrompt: `Main ${count('n')}`, jailbreak: `Jail ${count('n')}`, globalNote: `Global ${count('n')}` },
        character: {
            defaultVariables: 'n=100\nm=5', desc: `Desc ${count('n')}`, firstMessage: `Greeting ${count('n')}`, personality: `Pers ${count('n')}`,
            scenario: `Scen ${count('n')}`, exampleMessage: `<START>\n{{user}}: Ex ${count('n')}\n{{char}}: Ey`, depth_prompt: { depth: 1, prompt: `Depth ${count('n')}` },
            globalLore: [always(`Lore ${count('n')}`), lore('dragon', `Key lore ${count('n')} {{setvar::seen::1}}`)],
            customscript: [rule('librarian', `keeper ${count('n')}`), flagged('n{{getvar::n}}', 'never', 'g<cbs>')],
        },
        conversation: { note: `Note ${count('n')}`, scriptstate: { $n: '3', $m: 7 } },
    }
    const counted = chat.map((row, index) => ({ ...row, data: `${row.data} R${index} ${count('n')} {{setdefaultvar::d::${index}}}{{getvar::d}} {{settempvar::t::${index}}}{{tempvar::t}}` }))
    add('vars-everywhere', { ...everywhere, messages: counted })
    add('vars-everywhere-template', { ...everywhere, messages: counted, preset: { ...everywhere.preset, templateDefaultVariables: 'k=tpl\nn=55', promptTemplate: [
        main(`T ${count('n')} {{getvar::k}}`), { type: 'jailbreak', type2: 'normal', text: `J ${count('n')}`, role: 'system' }, { type: 'persona', innerFormat: `<p ${count('n')}>{{slot}}</p>` },
        { type: 'description', innerFormat: `<d ${count('n')}>{{slot}}</d>` }, { type: 'lorebook' }, { type: 'chat', rangeStart: 0, rangeEnd: -2 }, { type: 'authornote', innerFormat: `<a>{{slot}}</a>`, defaultText: 'def' },
        { type: 'chat', rangeStart: -2, rangeEnd: 'end' }, { type: 'plain', type2: 'globalNote', text: `G ${count('n')}`, role: 'system' }, { type: 'postEverything' },
        { type: 'plain', type2: 'normal', text: `N ${count('n')} {{getvar::seen}}|{{getvar::m}}|{{getvar::missing}}`, role: 'bot' }] } })
    const macros = [
        '{{char}}/{{user}}/{{bot}}/{{Char}}/<char>/<user>/<bot>', '{{personality}}|{{description}}|{{scenario}}|{{example_dialogue}}|{{persona}}|{{main_prompt}}|{{jb}}|{{ujb}}|{{globalnote}}',
        '{{lastmessage}}|{{lastmessageid}}|{{lastcharmessage}}|{{lastusermessage}}|{{previous_char_chat}}|{{previous_user_chat}}|{{chat_index}}|{{isfirstmsg}}|{{role}}|{{messageidletime}}|{{idle_duration}}',
        '{{random::a::b::c}}|{{random:a,b,c}}|{{pick::a::b::c}}|{{roll::2d6}}|{{roll:20}}|{{rollp::d100}}|{{randint::3::9}}|{{dice::3d6}}|{{hash::abc}}',
        '{{date}}|{{time}}|{{date::YYYY-MM-DD HH:mm:ss dddd MMMM}}|{{time::hh:mm A::1700000000000}}|{{isotime}}|{{isodate}}|{{unixtime}}|{{message_time}}|{{message_date}}|{{message_unixtime_array}}',
        '{{calc::1+2*3}}|{{? 10 / 4}}|{{? 5 > 3 && 2 < 1}}|{{? 2 ^ 5}}|{{round::2.5}}|{{floor::-1.2}}|{{ceil::1.1}}|{{abs::-4}}|{{remaind::9::4}}|{{pow::2::10}}|{{min::3::1::2}}|{{max::3::1::2}}|{{sum::1::2::3}}|{{average::1::2::4}}|{{fixnum::3.14159::2}}|{{tonumber::a1b2}}',
        '{{equal::a::a}}{{notequal::a::a}}{{greater::3::2}}{{less::3::2}}{{greaterequal::3::3}}{{lessequal::4::3}}{{and::1::0}}{{or::1::0}}{{not::1}}{{all::1::1}}{{any::0::0}}{{startswith::abc::ab}}{{endswith::abc::bc}}{{contains::abc::b}}',
        '{{upper::abC}}{{lower::ABc}}{{capitalize::abc}}{{trim::  a b  }}{{length::가나다}}{{replace::a-b-c::-::+}}{{split::a,b,c::,}}{{join::["a","b"]::/}}{{spread::["a","b"]}}{{reverse::abc}}',
        '{{makearray::a::b::c}}|{{arraylength::["a","b"]}}|{{arrayelement::["a","b"]::1}}|{{arraypush::["a"]::b}}|{{arraypop::["a","b"]}}|{{arrayshift::["a","b"]}}|{{arraysplice::["a","b","c"]::1::1::z}}|{{arrayassert::["a"]::2::q}}|{{range::[1,5]}}|{{range::[0,10,3]}}|{{filter::["a","","a"]::all}}',
        '{{makedict::a=1::b=2}}|{{dictelement::{"a":"x"}::a}}|{{objectelement::{"a":"x"}::a}}|{{dictassert::{"a":"x"}::b::y}}|{{element::{"a":{"b":["q","r"]}}::a::b::1}}|{{object_assert::{}::k::v}}',
        '{{model}}|{{axmodel}}|{{maxcontext}}|{{jbtoggled}}|{{emotionlist}}|{{assetlist}}|{{prefillsupported}}|{{metadata::version}}|{{metadata::modelname}}|{{metadata::language}}|{{screenwidth}}',
        '{{br}}{{none}}{{cbr}}{{cbr::2}}{{space}}{{tab}}{{bo}}{{bc}}{{decbo}}{{decbc}}{{comment::hidden}}{{//hidden}}{{hiddenkey::hk}}{{unicodeencode::가}}{{unicodedecode::44032}}{{u::41}}{{ue::41}}{{fromhex::ff}}{{tohex::255}}{{xor::abc}}{{xordecrypt::{{xor::abc}}}}{{crypt::abc}}',
        '{{unknownmacro}}|{{unknown::a::b}}|{{ }}|{{}}|{ {char}}|{{char|{{getglobalvar::toggle_x}}|{{getglobalvar::nope}}|{{#if {{getglobalvar::toggle_x}}}}on{{/if}}|{{module_enabled::mod}}|{{moduleenabled::mod}}|{{module_assetlist::mod}}',
        '{{tex::x^2}}|{{ruby::a::b}}|{{codeblock::x}}|{{button::a::b}}|{{file::a::Yg==}}|{{image::a}}|{{emotion::a}}|{{risu}}|{{bkspc}}|{{erase}}|{{declare::x}}|{{source::char}}|{{position::none}}|{{slot}}|{{slot::x}}|{{trigger_id}}',
        '{{lorebook}}|{{user_history}}|{{char_history}}|{{history::role}}|{{chatindex}}|{{firstmsgindex}}|{{previous_chat_log::1}}|{{dateinput}}|{{iserror::error: x}}',
    ]
    const history = '{{history}}'
    const environment = { root: { globalChatVariables: { toggle_x: '1', other: 'o' }, jailbreakToggle: true }, character: {
        personality: 'Kind {{user}}.', scenario: 'A {{char}} library.', nickname: 'Libby', defaultVariables: 'a=1', emotionImages: [['joy', 'e1']], additionalAssets: [['pic', 'a1', 'png']],
        globalLore: [always('L {{chatindex}}', { comment: 'one' })] } }
    macros.forEach((text, index) => add(`macro-main-${index}`, { ...environment, preset: { mainPrompt: text } }))
    // A message that parses the messages around it parses itself again and again.
    macros.map((text) => text.replace('{{user_history}}|{{char_history}}|{{history::role}}|', '')).forEach((text, index) => add(`macro-chat-${index}`, { ...environment, messages: [...chat.slice(0, 2), msg('user', text, 'mm'), msg('char', `C ${text}`, 'mc', { time: 1767000000000 }), msg('user', text.replaceAll('::', ':: '), 'me')] }))
    macros.forEach((text, index) => add(`macro-lore-${index}`, { ...environment, character: { ...environment.character, desc: text, globalLore: [always(text), lore('dragon', `@@depth 2\n${text}`)] },
        conversation: { note: text } }))
    add('macro-history', { ...environment, preset: { mainPrompt: `${history}|{{previous_chat_log::2}}|{{user_history}}` } })
    const blocks = [
        '{{#if 1}}  yes\n line {{/if}}{{#if 0}}no{{/if}}{{#if_pure 1}}  pure\n x {{/if_pure}}', '{{#when::1}}A{{:else}}B{{/when}}|{{#when::0}}A{{:else}}B{{/when}}|{{#when 1}}c{{/when}}|{{#when::not::0}}d{{/when}}',
        '{{#when::keep::1}}\n  kept  \n{{/when}}|{{#when::a::is::a}}is{{/when}}|{{#when::3::>::2}}gt{{/when}}|{{#when::hp::vis::5}}vis{{:else}}nvis{{/when}}|{{#when::hp::visnot::5}}visnot{{/when}}|{{#when::toggle::x}}tog{{/when}}|{{#when::x::tis::1}}tis{{/when}}|{{#when::1::and::0}}and{{:else}}nand{{/when}}|{{#when::1::or::0}}or{{/when}}|{{#when::var::hp}}var{{/when}}|{{#when::legacy::1}}\n leg \n{{/when}}',
        '{{#each ["a","b","c"] as it}}\n- {{slot::it}}\n{{/each}}|{{#each::keep ["a","b"] as it}} [{{slot::it}}] {{/each}}|{{#each {{split::x§y::§}} it}}{{slot::it}},{{/each}}|{{#each [{"n":"q"}] as o}}{{element::{{slot::o}}::n}}{{/each}}',
        '{{#func greet name}}Hi {{arg::1}} {{arg::0}}!{{/func}}{{call::greet::Bob}}|{{#pure}}{{char}} raw{{/pure}}|{{#puredisplay}}{{char}} raw{{/puredisplay}}|{{#escape}}{{char}} {x}{{/escape}}|{{#escape::keep}} {{char}} {{/escape}}|{{#code}}a\\nb  c{{/code}}',
        '{{#if {{? {{getvar::hp}} > 3}}}}{{#if {{equal::{{getvar::hp}}::5}}}}five{{/if}}{{#if 0}}{{setvar::bad::1}}{{/if}}{{/if}}{{setvar::good::{{random::1::2::3}}}}{{getvar::good}}{{getvar::bad}}', '{{#if 1}}unclosed', '{{/if}}stray{{:else}}', '{{#each [] as x}}none{{/each}}{{#each notarray as x}}{{slot::x}}{{/each}}',
    ]
    const vars = { conversation: { scriptstate: { $hp: '5' } } }
    blocks.forEach((text, index) => add(`block-${index}`, { ...environment, ...vars, character: { ...environment.character, desc: text }, preset: { mainPrompt: text }, messages: [...chat.slice(0, 4), msg('user', text, 'mb')] }))
    // Lorebook.
    const book = (entries, extra = {}) => ({ character: { loreSettings: { tokenBudget: 10000, scanDepth: 5, recursiveScanning: true, ...extra }, globalLore: entries } })
    add('lore-keys', book([lore('dragon, wyvern', 'comma key'), lore('DRAGON', 'case key'), lore('red key', 'phrase'), lore('용', 'korean'), lore('library', 'and secondary', { selective: true, secondkey: 'red,blue' }),
        lore('library', 'and secondary missing', { selective: true, secondkey: 'blue' }), lore('/dra.on/i', 'regex as text'), lore('/DRA.ON/i', 'regex', { useRegex: true }), lore('/(?<=red )key/', 'lookbehind', { useRegex: true }),
        lore('/[/', 'bad regex', { useRegex: true }), lore('/\\bkey\\b/gu', 'global regex', { useRegex: true }), lore('stairs', 'stairs lead to the attic', {}), lore('attic', 'attic holds a mirror'), lore('mirror', 'mirror end'),
        lore('', 'empty key'), lore(' , ', 'blank keys'), lore('*old*', 'star'), lore('She is suspicious', 'in thoughts'), lore('status', 'tag')]))
    add('lore-full-word', book([lore('drag', 'partial'), lore('dragon', 'word'), lore('용', 'k partial'), lore('용은', 'k word'), lore('red key', 'two words'), lore('attic', 'recursed'), lore('stairs', 'to the attic.')], { fullWordMatching: true }))
    const decorated = [
        '@@depth 0\nA0', '@@depth 1\n@@role user\nA1', '@@reverse_depth 1\nA2', '@@end\nA3', '@@position after_desc\nA4', '@@position before_desc\nA5', '@@position personality\nA6', '@@position scenario\nA7', '@@position pt_here\nA8',
        '@@activate_only_after 3\nB0', '@@activate_only_after 30\nB1', '@@activate_only_every 2\nB2', '@@activate_only_every 3\nB3', '@@is_greeting 0\nB4', '@@is_greeting 1\nB5', '@@probability 50\nB6', '@@probability 50\nB7', '@@probability 0\nB8', '@@probability 100\nB9',
        '@@activate\nC0', '@@dont_activate\nC1', '@@additional_keys dragon\nC2', '@@exclude_keys dragon\nC3', '@@exclude_keys_all dragon,unicorn\nC4', '@@match_full_word\n@@additional_keys drag\nC5', '@@scan_depth 1\n@@additional_keys dragon\nC6',
        '@@keep_activate_after_match\n@@additional_keys dragon\nC7', '@@dont_activate_after_match\n@@additional_keys dragon\nC8', '@@priority 5\nC9', '@@ignore_on_max_context\nD0', '@@disable_ui_prompt post_history_instructions\nD1', '@@disable_ui_prompt system_prompt\nD2',
        '@@instruct_depth 1\nD3', '@@instruct_scan_depth 3\nD4', '@@@depth 1\nD5', '@@unknown 3\n@@@depth 2\nD6', '@@role assistant\nD7', '@@is_user_icon x\nD8', '@@inject_lore target\nD9 added',
    ]
    add('lore-decorators', { ...book([...decorated.map((text, index) => always(text, { insertorder: 100 + (index % 5) })), always('E target', { comment: 'target' }), ...decorated.map((text) => lore('dragon', `${text} keyed`))]),
        preset: { promptTemplate: [main('Main {{position::here}}'), { type: 'description' }, { type: 'lorebook' }, all, { type: 'postEverything' }] } })
    add('lore-decorators-no-template', book([...decorated.map((text) => always(text)), ...decorated.map((text) => lore('dragon', `${text} keyed`))]))
    add('lore-sticky-state', { ...book(decorated.slice(26, 28).map((text) => always(text, { comment: 'sticky' }))), conversation: { scriptstate: {} } })
    add('lore-probability', book(Array.from({ length: 12 }, (_, index) => always(`p${index}`, { activationPercent: 50, insertorder: index }))))
    add('lore-recursion', book([lore('dragon', '@@unrecursive\nto gold'), lore('dragon', 'to silver'), lore('gold', 'g'), lore('silver', 's then copper'), lore('copper', '@@no_recursive_search\nc then tin'), lore('tin', 't'), lore('library', '@@recursive\nr then lead'), lore('lead', 'l')]))
    add('lore-recursion-off', book([lore('dragon', 'to silver'), lore('silver', 's then copper'), lore('copper', '@@recursive\nc'), lore('library', '@@recursive\nr then lead'), lore('lead', 'l')], { recursiveScanning: false }))
    add('lore-budget', book(Array.from({ length: 14 }, (_, index) => always(`${index % 3 === 0 ? `@@priority ${index}\n` : ''}entry ${index} ${'filler words here '.repeat(index)}`, { insertorder: (index * 7) % 11 })), { tokenBudget: 120 }))
    add('lore-scan-depth', book([lore('librarian', 'old'), lore('climb', 'new'), lore('Hello', 'first'), lore('stairs', '@@scan_depth 1\nshallow'), lore('Hello', '@@scan_depth 9\ndeep')], { scanDepth: 2 }))
    add('lore-folder-child', book([{ ...lore('', '', { mode: 'folder', comment: 'F' }), id: 'f', key: '\uf000folder:f' }, lore('dragon', 'in folder', { folder: '\uf000folder:f' }), { ...lore('dragon', 'parent'), id: 'parent' },
        { ...lore('', 'child of parent', { mode: 'child' }), id: 'parent' }, { ...lore('', 'orphan child', { mode: 'child' }), id: 'nobody' }, lore('dragon', 'multiple', { mode: 'multiple', secondkey: 'red' }), always('constant mode', { mode: 'constant' })]))
    const module = { id: 'mod', namespace: 'mod', name: 'Mod', description: '', lorebook: [lore('dragon', 'module lore'), always('@@depth 1\nmodule always {{addvar::mv::1}}{{getvar::mv}}')], regex: [rule('She', 'SHE'), flagged('dragon', 'DRAGON $&', 'g<order 5>')],
        trigger: [], assets: [['mp', 'x', 'png']] }
    add('module-local-order', { root: { modules: [module, { ...module, id: 'mod2', namespace: 'two', lorebook: [lore('red key', 'second module')], regex: [rule('She', 'second')] }], enabledModules: ['mod'] },
        ...book([lore('dragon', 'char lore'), always('char always')]), conversation: { localLore: [lore('dragon', 'local lore'), always('local always')], modules: ['mod2'], note: 'note {{module_enabled::two}}' },
        preset: { regex: [rule('says', 'preset-says'), rule('SHE', 'preset after')] } })
    add('module-character', { root: { modules: [module], enabledModules: [] }, character: { modules: ['mod'], globalLore: [always('x')] } })
    // Regex scripts over the history.
    const scripts = [
        [rule('(?<name>\\w+): (?<value>\\w+)', '$<value>=$<name>'), rule('\\[HP: (\\d+)\\/(\\d+)\\]', 'hp $1 of $2 $& $$ $3 $0')],
        [flagged('(?<=the )(\\w+)', '<$1>', 'g'), flagged('she', 'S', 'gi'), flagged('^.', '^', 'gm'), flagged('\\p{Script=Hangul}+', 'KR', 'gu'), flagged('She', 'Y', 'y'), flagged('.+', 'one', 's')],
        [flagged('<status>[\\s\\S]*?</status>', '@@move_top [$&]', 'g'), flagged('\\[(HP|MP): (\\d+)', '@@move_bottom $1-$2-$9-$<x>', 'g'), rule('stairs', '@@emo joy'), rule('She', '@@inject')],
        [rule('zzz', '@@repeat_back end'), rule('mood: \\w+', '@@repeat_back end_nl'), rule('\\[HP[^\\]]*\\]', '@@repeat_back start')],
        [flagged('dragon', 'second', 'g<order 1>'), flagged('dragon', 'first', 'g<order 10>'), flagged('{{char}}|librarian', 'NAME', 'gi<cbs>'), flagged('key', 'KEY', 'g<move_top>'), flagged('red', 'r', 'g<no_end_nl>'), flagged('old', 'o', 'g<inject>')],
        [rule('(librarian|dragon)', '{{#if {{equal::$1::dragon}}}}{{random::x::y::z}}{{/if}}{{upper::$1}}'), rule('(\\d+)/(\\d+)', '{{calc::$1*100/$2}}%'), rule('[XYZ]', '{{user}}')],
        [rule('', 'empty'), rule('(', 'broken'), flagged('a', 'b', 'gg'), flagged('e', 'E', ''), rule('(a)|(b)', '[$1|$2]'), rule('\\n', '\\n'), rule('"([^"]*)"', '“$1”')],
        [rule('^([\\s\\S]*)$', 'W[$1]'), rule('<Thoughts>[\\s\\S]*?</Thoughts>', ''), rule('\\s+$', ''), rule('\\bplace: (.*)$', 'P=$1')],
        [rule('$', '{{chat_index}}/{{role}}/{{isfirstmsg}}/{{lastmessageid}}'), rule('^', '{{#when::{{chat_index}}::>::2}}late{{:else}}early{{/when}} ')],
        [flagged('(?:x)?(She|I) (\\w+)', '$2 $1 $` $\'', ''), flagged('\\u{1F600}|용', 'U', 'gu'), flagged('[^\\x00-\\x7F]', '?', 'g'), flagged('(\\w)\\1', '<$1$1>', 'g'), flagged('(?i:HELLO)', 'hey', 'g')],
    ]
    scripts.forEach((customscript, index) => add(`regex-${index}`, { character: { customscript, emotionImages: [['joy', 'e1']] } }))
    scripts.forEach((regex, index) => add(`regex-preset-${index}`, { preset: { regex }, character: { alternateGreetings: [], customscript: [rule('the', 'THE')] } }))
    // Template items.
    const extended = { root: { jailbreakToggle: true, chainOfThought: true, personas: [{ id: 'persona-a', name: 'Tester', personaPrompt: 'Per {{char}}', note: '', icon: '' }] } }
    const roles = ['system', 'user', 'bot']
    add('template-all', { ...extended, character: { personality: 'pp', scenario: 'ss', exampleMessage: '<START>\n{{user}}: q\n{{char}}: a', replaceGlobalNote: 'RG {{original}}', systemPrompt: 'SP {{original}}',
        globalLore: [always('book'), always('@@depth 1\nd'), always('@@position pt_x\npx')] }, preset: { promptSettings: { ...P, assistantPrefill: 'PRE {{char}}', postEndInnerFormat: 'PE {{user}}', sendName: true, sendChatAsSystem: true, maxThoughtTagDepth: 1, trimStartNewChat: true }, promptTemplate: [
        ...roles.map((role) => ({ type: 'plain', type2: 'normal', text: `n ${role} {{position::x}}`, role })), main('M {{original}} {{slot}}'), { type: 'plain', type2: 'globalNote', text: 'GN', role: 'user' },
        ...roles.map((role) => ({ type: 'jailbreak', type2: 'normal', text: `j ${role}`, role })), { type: 'cot', type2: 'normal', text: 'cot', role: 'bot' }, { type: 'chatML', text: '<|im_start|>user\nq {{char}}<|im_end|>\n<|im_start|>assistant\na<|im_end|>' },
        { type: 'persona', role2: 'user', innerFormat: 'P: {{slot}}' }, { type: 'persona', role2: 'bot' }, { type: 'description', role2: 'user', innerFormat: 'D: {{slot}}' }, { type: 'lorebook', role2: 'user', innerFormat: 'L: {{slot}}' }, { type: 'postEverything', role2: 'user' },
        { type: 'memory', innerFormat: 'MEM {{slot}}' }, { type: 'authornote', role2: 'bot', innerFormat: 'AN {{slot}}' }, { type: 'cache', depth: 1, role: 'all', name: 'c' }, { type: 'cache', depth: 2, role: 'assistant', name: 'c' },
        { type: 'chat', rangeStart: -1000, rangeEnd: 2 }, { type: 'chat', rangeStart: 2, rangeEnd: -1 }, { type: 'chat', rangeStart: -1, rangeEnd: 'end', chatAsOriginalOnSystem: true }, { type: 'unknown', text: 'x' }, main('') ] } })
    add('template-blocks', { ...extended, ...vars, preset: { promptTemplate: [main('{{#if {{? {{getvar::hp}} > 3}}}}\n  high\n{{/if}}'), main('{{#if 0}}gone{{/if}}'), main('   '), main('\n\ntrim me\n\n'), { type: 'persona', innerFormat: '{{#if 1}}{{slot}}{{/if}} $& $$' }, all, { type: 'plain', type2: 'globalNote', text: '{{#when::{{lastmessage}}::is::x}}a{{:else}}{{lastmessageid}}{{/when}}', role: 'bot' }] } })
    add('no-template-everything', { ...extended, character: { personality: 'pp {{char}}', scenario: 'ss', exampleMessage: '<START>\n{{user}}: q\n{{char}}: a', replaceGlobalNote: 'RG {{original}}', systemPrompt: 'SP {{original}}', depth_prompt: { depth: 2, prompt: 'dp {{user}}' }, postHistoryInstructions: 'phi',
        additionalText: '', globalLore: [always('book')] }, preset: { promptPreprocess: true } })
    add('trim-old', { messages: Array.from({ length: 40 }, (_, index) => msg(index % 2 ? 'char' : 'user', `${index} ${'some words of a long message '.repeat(12)}`, `t-${index}`)), preset: { maxContext: 1500, maxResponse: 200 }, character: { globalLore: [lore('38', 'late'), lore('2', 'early')] } })
    add('disabled-comment-rows', { messages: [...chat.slice(0, 2), msg('user', 'off {{addvar::q::1}}', 'x1', { disabled: true }), msg('char', 'comment', 'x2', { isComment: true }), msg('user', 'on {{getvar::q}}', 'x3'), msg('char', '', 'x4'), msg('user', '   ', 'x5')] })
    add('tail-assistant', { messages: chat.slice(0, 4) })
    add('continue', { messages: chat.slice(0, 4), continue: true })
    add('empty-chat', { messages: [], character: { firstMessage: 'Greeting {{char}} {{random::a::b}}', globalLore: [lore('Greeting', 'by greeting'), always('@@is_greeting 0\ng0'), always('@@is_greeting 1\ng1')] } })
    add('alternate', { character: { alternateGreetings: ['Alt {{chat_index}} dragon', 'Alt2'], globalLore: [lore('Alt', 'alt lore'), always('@@is_greeting 1\ng1'), always('@@is_greeting 2\ng2')] }, conversation: { fmIndex: 0 }, messages: [] })
    // One long reply without the tag that a rule looks for, then a short reply with it.
    const prose = (size) => Array.from({ length: Math.ceil(size / 90) }, (_, index) => `She walks through the quiet hall and counts the old lamps on the wall, one by one, ${index}.${index % 5 === 4 ? '\n\n' : ' '}`).join('').slice(0, size)
    const limited = {
        lazy: flagged('[\\s\\S]*?</think>', '', 'g'), greedy: flagged('(.*)<status>(.*)', '$1', 'gs'), notag: rule('[^<]*</think>', ''),
        novice: rule('(.|\\n)*?</think>', ''), pair: rule('([\\s\\S]*?)<status>([\\s\\S]*?)</status>', '$1'),
    }
    for (const [name, script] of Object.entries(limited)) for (const size of [4000, 8000, 16000]) add(`limit-${name}-${size}`, {
        messages: [msg('user', 'Hello.', 'm-0'), msg('char', prose(size), 'm-1'), msg('user', 'Next.', 'm-2'),
            msg('char', '<think>Hidden plan.</think>Answer.\n<status>calm</status>', 'm-3'), msg('user', 'Go on.', 'm-4')],
        character: { customscript: [script] }, preset: { maxContext: 200000 },
    })
    // The tag stands at the start of the reply, and a long text without it follows.
    for (const name of ['lazy', 'notag', 'novice']) for (const size of [4000, 6000, 8000, 12000]) add(`limit-tail-${name}-${size}`, {
        messages: [msg('user', 'Hello.', 'm-0'), msg('char', `<think>Hidden plan.</think>${prose(size)}`, 'm-1'), msg('user', 'Go on.', 'm-2')],
        character: { customscript: [limited[name]] }, preset: { maxContext: 200000 },
    })
    // A closed block of ordinary length, removed by a rule or read by a start trigger.
    const status = (size) => `<status>\n${prose(size)}\n</status>`
    const block = (size) => [msg('user', 'Hello.', 'm-0'), msg('char', `Answer.\n${status(size)}`, 'm-1'), msg('user', 'Go on.', 'm-2')]
    const v2 = (type, fields) => ({ type, indent: 0, ...fields })
    const triggers = {
        v1: [{ type: 'extractRegex', value: '{{previous_char_chat}}', regex: '<status>((.|\\n)*?)</status>', flags: '', result: 'got $1', inputVar: 'found' }],
        v2: [v2('v2GetLastCharMessage', { outputVar: 'last' }), v2('v2ExtractRegex', { value: 'last', valueType: 'var', regex: '<status>((?:.|\\n)*?)</status>', regexType: 'value',
            flags: '', flagsType: 'value', result: 'got $1', resultType: 'value', outputVar: 'found' })],
        test: [v2('v2GetLastCharMessage', { outputVar: 'last' }), v2('v2RegexTest', { value: 'last', valueType: 'var', regex: '<status>(.|\\n)*</status>', regexType: 'value',
            flags: '', flagsType: 'value', outputVar: 'found' })],
    }
    for (const size of [200, 1000, 4000]) {
        add(`limit-block-${size}`, { messages: block(size), character: { customscript: [rule('<status>(.|\\n)*?</status>', '')] }, preset: { maxContext: 200000 } })
        for (const [name, effect] of Object.entries(triggers)) add(`limit-trigger-${name}-${size}`, { messages: block(size), preset: { maxContext: 200000, mainPrompt: 'Found: {{getvar::found}}' },
            character: { lowLevelAccess: true, triggerscript: [{ comment: 'read', type: 'start', conditions: [], effect, lowLevelAccess: true }] } })
    }
    // The same large books and rules as `probe_prepare_cost`, for the time of both sides.
    if (process.env.PROBE_ONLY === 'cost') {
        const words = ['library', 'tower', 'garden', 'river', 'market', 'castle', 'forest', 'harbor', 'bridge', 'temple']
        const rows = (count) => Array.from({ length: count }, (_, index) => msg(index % 2 ? 'char' : 'user',
            `Row ${index}. "Good evening," she says in the ${words[index % 10]} and *closes* the door. [HP: ${index}/20] <status>calm</status> `.repeat(6), `row-${index}`))
        const book = (count, link) => Array.from({ length: count }, (_, index) => lore(`place${index}, ${words[index % 10]} ${index}, hidden${index}`,
            `The place ${index} keeps old books.${link && index % 7 === 0 ? ` It leads to place${index + 7}.` : ''} ${'Nobody has seen it for a long time. '.repeat(20)}`, { alwaysActive: index === 0 }))
        const settings = { tokenBudget: 100000, scanDepth: 20, recursiveScanning: true }
        const rules = Array.from({ length: 60 }, (_, index) => [rule(`<tag${index}>([\\s\\S]*?)</tag${index}>`, ''), rule('\\[HP: (\\d+)/(\\d+)\\]', 'hp $1'),
            flagged(`(?<!\\w)word${index}(?!\\w)`, '{{user}}', 'gi'), flagged(`^#${index} (.+)$`, '$1', 'gm')][index % 4])
        const preset = { maxContext: 10000000 }
        add('cost-rows-1000', { messages: rows(1000), preset })
        add('cost-rows-1000-rules', { messages: rows(1000), preset, character: { customscript: rules } })
        add('cost-lore-2000', { messages: rows(40), preset, character: { globalLore: book(2000, false), loreSettings: settings } })
        add('cost-lore-500-linked', { messages: rows(40), preset, character: { globalLore: book(500, true), loreSettings: settings } })
        add('cost-lore-1000-linked', { messages: rows(40), preset, character: { globalLore: book(1000, true), loreSettings: settings } })
        add('cost-lore-2000-linked', { messages: rows(40), preset, character: { globalLore: book(2000, true), loreSettings: settings } })
    }
    if (process.env.PROBE_ONLY === 'size') cases.push(...sendCases())
    const only = process.env.PROBE_ONLY
    return only ? cases.filter(({ id }) => id === 'probe-base' || id.startsWith(`probe-${only}`)) : cases
}
