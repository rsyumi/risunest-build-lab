// Writes tests/fixtures/rust-core/triggers/display.cases.json, the synthetic inputs of triggers-display.oracle.test.ts:
// display and request triggers run with displayMode over the selected chat (`live`, `request`) or the detached chat
// of the live streaming row (`transient`).
// Usage: node benchmarks/rust-core-oracles/triggers-display.cases.mjs, then regenerate the expected file with the oracle.
import { writeFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const base = {
    root: {
        username: 'Tester', templateDefaultVariables: 'tmpl=fromTemplate\nboth=template', modules: [], enabledModules: [],
        moduleIntergration: '', personas: [], personaPrompt: '', selectedPersona: 0, aiModel: 'custom',
        currentPluginProvider: 'trigger-oracle-tokenizer', useTokenizerCaching: false, customTokenizer: '',
    },
    character: {
        chaId: 'char-a', name: 'Aria', type: 'character', chatPage: 0, triggerscript: [], customscript: [], globalLore: [],
        defaultVariables: 'dflt=fromChar\nboth=char', firstMessage: 'Hello there', alternateGreetings: ['Alt zero', 'Alt one'],
        desc: 'A test character', lowLevelAccess: false,
    },
    chat: {
        id: 'chat-a', name: 'Chat', note: 'base note', localLore: [], fmIndex: -1,
        message: [
            { role: 'user', data: 'hello world', chatId: 'm0' },
            { role: 'char', data: 'Hi! How are you?', chatId: 'm1' },
            { role: 'user', data: 'I am Fine, thanks', chatId: 'm2' },
            { role: 'char', data: 'Great to hear', chatId: 'm3' },
        ],
        scriptstate: { $hp: '10', $name: 'Bob', $arr: '["a","b","c"]' },
    },
}

const cases = []
// `display` is the text the caller passes (absent: undefined), `tempVars` the object it passes (absent: none). A
// transient case appends `reply` to the stored messages, or with `fullHistory: false` shows it alone.
function add(id, spec) {
    const entry = { id, variant: spec.variant ?? 'live' }
    if (!('display' in spec)) entry.display = 'shown'
    else if (spec.display !== undefined) entry.display = spec.display
    for (const key of ['tempVars', 'previousTriggerId', 'root', 'random', 'historyStart', 'reply', 'fullHistory', 'native']) {
        if (spec[key] !== undefined) entry[key] = spec[key]
    }
    // Case variables add to the base ones; the shallow chat override keeps them.
    if (spec.chat) entry.chat = { ...spec.chat, ...(spec.chat.scriptstate ? { scriptstate: { ...base.chat.scriptstate, ...spec.chat.scriptstate } } : {}) }
    const character = { ...(spec.character ?? {}) }
    if (spec.triggers) character.triggerscript = spec.triggers
    if (Object.keys(character).length) entry.character = character
    cases.push(entry)
}
const transient = (id, spec) => add(id, { variant: 'transient', reply: msg('char', 'streaming reply', 'live-row'), fullHistory: true, ...spec })

const T = (comment, type, effect, extra = {}) => ({ comment, type, conditions: [], effect, ...extra })
const D = (effect, extra) => T('', 'display', effect, extra)
const S = (effect, extra) => T('', 'start', effect, extra)
const e = (type, fields = {}, indent = 0) => ({ type, ...fields, indent })
const set = (name, value, operator = '=', valueType = 'value', indent = 0) => e('v2SetVar', { operator, var: name, valueType, value }, indent)
const local = (name, value, valueType = 'value', indent = 0) => e('v2DeclareLocalVar', { var: name, value, valueType }, indent)
const iff = (source, condition, target, targetType = 'value', indent = 0) => e('v2If', { condition, targetType, target, source }, indent)
const adv = (sourceType, source, condition, targetType, target, indent = 0) => e('v2IfAdvanced', { condition, sourceType, source, targetType, target }, indent)
const end = (indent, endOfLoop = false) => e('v2EndIndent', endOfLoop ? { endOfLoop: true } : {}, indent)
const els = (indent = 0) => e('v2Else', {}, indent)
const out = (type, fields = {}, indent = 0) => e(type, { outputVar: 'out', ...fields }, indent)
const cond = (type, fields) => ({ type, ...fields })
const varCond = (variable, operator, value) => cond('var', { var: variable, operator, value })
const exists = (value, type2, depth) => cond('exists', { value, type2, depth })
const msg = (role, data, chatId) => ({ role, data, chatId })
const v1 = (type, fields) => ({ type, ...fields })
const module = (id, trigger) => ({ id, name: id, description: '', trigger })
// The display state effects.
const getD = (outputVar, indent = 0) => e('v2GetDisplayState', { outputVar }, indent)
const setD = (value, valueType = 'value', indent = 0) => e('v2SetDisplayState', { value, valueType }, indent)
const concat = (source1, source1Type, source2, source2Type, outputVar, indent = 0) =>
    e('v2ConcatString', { source1, source1Type, source2, source2Type, outputVar }, indent)
// Appends `suffix` to the display text.
const appendD = (suffix) => [getD('cur'), concat('cur', 'var', suffix, 'value', 'cur'), setD('cur', 'var')]
const src = (type, source, fields = {}, sourceType = 'value') => out(type, { source, sourceType, ...fields })
const arr = (type, fields = {}) => e(type, { var: 'list', ...fields })

// The display state.
add('state-get-and-set', { triggers: [D(appendD('!'))] })
add('state-set-value', { triggers: [D([setD('replaced')])] })
add('state-set-var-stored', { triggers: [D([setD('hp', 'var')])] })
add('state-set-var-character-default', { triggers: [D([setD('dflt', 'var')])] })
add('state-set-var-template-default', { triggers: [D([setD('tmpl', 'var')])] })
add('state-set-var-missing', { triggers: [D([setD('nothing', 'var')])] })
add('state-set-cbs', { triggers: [D([setD('{{getvar::name}} says hi')])] })
add('state-set-empty', { triggers: [D([setD('')])] })
add('state-get-undefined-reads-null', { display: undefined, triggers: [D([getD('cur'), setD('cur', 'var')])] })
add('state-undefined-left-undefined', { display: undefined, triggers: [D([set('a', '1')])] })
add('state-get-empty-text', { display: '', triggers: [D([getD('cur'), concat('[', 'value', 'cur', 'var', 'w'), setD('w', 'var')])] })
add('state-get-after-set', { triggers: [D([setD('first'), ...appendD('+')])] })
add('state-get-output-name-from-cbs', { triggers: [D([getD('{{getvar::name}}'), setD('Bob', 'var')])] })
add('state-two-triggers-in-order', { triggers: [D([setD('one')]), D(appendD(' two'))] })
add('state-comment-only-keeps-data', { triggers: [D([e('v2Comment', { value: 'note' })])] })
add('state-trigger-without-effects', { triggers: [D([])] })
// `displayData` keeps the value `getVar` gave, which a caller-supplied `tempVars` can make a number.
add('state-set-number-from-temp', { tempVars: { n: 5 }, triggers: [D([setD('n', 'var')])] })

// Which triggers run.
add('select-no-triggers', { triggers: [] })
add('select-start-trigger-not-run', { triggers: [S([setD('start')])] })
add('select-triggercode-first-runs', { triggers: [T('code', 'start', [{ type: 'triggercode', code: 'x' }, setD('from code')])] })
add('select-triggerlua-first-runs-without-lua', { triggers: [T('lua', 'output', [{ type: 'triggerlua', code: 'function x() end' }, setD('from lua')])] })
add('select-character-then-module', {
    triggers: [D([setD('char')])], root: { modules: [module('m1', [D(appendD('+m'))])], enabledModules: ['m1'] },
})
add('select-v1-effects-skipped', {
    triggers: [D([v1('setvar', { var: 'a', value: '1', operator: '=' }), v1('systemprompt', { location: 'start', value: 'S' }),
        v1('impersonate', { role: 'user', value: 'x' }), v1('command', { value: '/echo x' }), v1('stop', {}), ...appendD('?')])],
})

// What a display run skips.
add('skip-effects-outside-allow-list', {
    triggers: [D([
        e('v2ModifyChat', { index: '0', indexType: 'value', value: 'edited', valueType: 'value' }), out('v2GetLastMessage'),
        e('v2SystemPrompt', { location: 'start', value: 'S', valueType: 'value' }), e('v2RunTrigger', { target: 'sub' }),
        e('v2StopPromptSending'), out('v2Tokenize', { value: 'abc', valueType: 'value' }),
        e('v2SetAuthorNote', { value: 'n', valueType: 'value' }), e('v2Impersonate', { role: 'user', value: 'x', valueType: 'value' }),
        e('v2ShowAlert', { value: 'x', valueType: 'value' }), out('v2GetAlertInput', { display: 'x', displayType: 'value' }),
        out('v2GetRequestState', { index: '0', indexType: 'value' }), e('v2Command', { value: '/echo x', valueType: 'value' }),
        e('v2RunLLM', { value: 'q', valueType: 'value', model: 'model', outputVar: 'llm' }), out('v2GetMessageCount'),
        e('v2CutChat', { start: '0', startType: 'value', end: '1', endType: 'value' }), e('v2Header', { value: 'h' }),
        e('v2MakeDictVar', { var: '{d}' }), e('v2Wait', { value: '1', valueType: 'value' }), ...appendD('!'),
    ]), T('sub', 'manual', [setD('sub ran')])],
})
add('skip-non-text-and-unknown-types', { triggers: [D([{ type: 5, indent: 0 }, { type: 'futureEffect', indent: 0 }, { indent: 0 }, setD('ok')])] })
add('skip-loop-header-kept-for-loop-end', {
    triggers: [D([e('v2Loop'), set('n', '1', '+=', 'value', 1), iff('n', '>=', '3', 'value', 1), e('v2BreakLoop', {}, 2), end(2), end(1, true),
        setD('n', 'var')])],
})
add('loop-n-times', {
    triggers: [D([set('acc', ''), e('v2LoopNTimes', { value: '3', valueType: 'value' }), concat('acc', 'var', 'x', 'value', 'acc', 1), end(1, true),
        setD('acc', 'var')])],
})
add('loop-n-times-break', {
    triggers: [D([e('v2LoopNTimes', { value: '5', valueType: 'value' }), set('n', '1', '+=', 'value', 1), iff('n', '=', '2', 'value', 1),
        e('v2BreakLoop', {}, 2), end(2), end(1, true), setD('n', 'var')])],
})
add('stop-trigger-continues-next', { triggers: [D([setD('a'), e('v2StopTrigger'), setD('b')]), D(appendD('!'))] })

// Variables: `setVar` writes only `tempVars`; `getVar` reads locals, the stored value, the defaults, then `tempVars`.
add('var-temp-write-read', { triggers: [D([set('a', '1'), setD('a', 'var')])] })
add('var-temp-supplied', { tempVars: { seed: 'x' }, triggers: [D([setD('seed', 'var'), set('added', 'y')])] })
add('var-temp-supplied-same-value', { tempVars: { a: '1' }, triggers: [D([set('a', '1'), set('b', '2')])] })
add('var-temp-shadowed-by-stored', { tempVars: { hp: '99' }, triggers: [D([setD('hp', 'var')])] })
add('var-temp-shadowed-by-default', { tempVars: { dflt: 'x' }, triggers: [D([setD('dflt', 'var')])] })
add('var-write-stored-key-reads-stored', { tempVars: {}, triggers: [D([set('hp', '5'), setD('hp', 'var')])] })
add('var-operators-on-temp', { tempVars: {}, triggers: [D([set('a', '2'), set('a', '3', '+='), set('a', '2', '*='), setD('a', 'var')])] })
add('var-operator-on-stored', { tempVars: {}, triggers: [D([set('hp', '5', '+='), setD('hp', 'var')])] })
add('var-local-read', { triggers: [D([local('x', 'inner'), setD('x', 'var')])] })
add('var-local-setvar-goes-to-temp', { tempVars: {}, triggers: [D([local('x', '1'), set('x', '2'), setD('x', 'var')])] })
add('var-local-cleared-at-end-indent', { triggers: [D([iff('hp', '=', '10'), local('x', 'in', 'value', 1), end(1), setD('x', 'var')])] })
add('var-local-scope-in-branch', { triggers: [D([iff('hp', '=', '10'), local('x', 'in', 'value', 1), setD('x', 'var', 1), end(1)])] })
add('var-stored-number', { chat: { scriptstate: { $n: 5 } }, triggers: [D([setD('n', 'var')])] })
add('var-stored-array-to-string', { chat: { scriptstate: { $list: ['a', 'b', ['c']] } }, triggers: [D([setD('list', 'var')])] })
add('var-stored-object-to-string', { chat: { scriptstate: { $o: { k: 'v' } } }, triggers: [D([setD('o', 'var')])] })
add('var-stored-null-uses-default', { chat: { scriptstate: { $dflt: null } }, triggers: [D([setD('dflt', 'var')])] })
add('var-stored-bool', { chat: { scriptstate: { $b: true } }, triggers: [D([setD('b', 'var')])] })

// A trigger that fails: TS throws out of `runTrigger` and the caller keeps its data.
add('fail-stored-object-without-to-string', { chat: { scriptstate: { $o: { toString: 'x' } } }, triggers: [D([setD('before'), setD('o', 'var')])] })
add('fail-temp-number-string-method', { tempVars: { n: 5 }, triggers: [D([set('a', '1'), src('v2ToUpperCase', 'n', { outputVar: 'u' }, 'var'), setD('u', 'var')])] })

// CBS reads the conversation's chat variables, not the trigger's locals or `tempVars`, and writes nothing.
add('cbs-getvar-stored', { triggers: [D([setD('{{getvar::hp}}/{{getvar::name}}')])] })
add('cbs-getvar-ignores-temp', { triggers: [D([set('a', '1'), setD('[{{getvar::a}}]')])] })
add('cbs-getvar-ignores-local', { triggers: [D([local('x', 'in'), setD('[{{getvar::x}}]')])] })
add('cbs-getvar-defaults', { triggers: [D([setD('{{getvar::tmpl}} {{getvar::dflt}} {{getvar::both}}')])] })
add('cbs-getvar-stored-array-to-string', { chat: { scriptstate: { $list: ['a', 'b'] } }, triggers: [D([setD('{{getvar::list}}')])] })
add('cbs-setvar-kept', { triggers: [D([setD('{{setvar::a::1}}x'), set('after', '{{getvar::a}}'), ...appendD('{{getvar::a}}')])] })
add('cbs-trigger-id-previous', { previousTriggerId: 'prev-1', triggers: [D([setD('{{trigger_id}}')])] })
add('cbs-trigger-id-none', { triggers: [D([setD('{{trigger_id}}')])] })
add('cbs-output-var-name', { triggers: [D([getD('k_{{getvar::hp}}'), setD('k_10', 'var')])] })

// The effects a display run executes.
add('ops-regex-extract', {
    triggers: [D([getD('cur'), out('v2ExtractRegex', { value: 'cur', valueType: 'var', regex: 'h(\\w)', regexType: 'value', flags: '', flagsType: 'value',
        result: '<$1>', resultType: 'value', outputVar: 'x' }), setD('x', 'var')])],
})
add('ops-regex-test', {
    triggers: [D([getD('cur'), out('v2RegexTest', { value: 'cur', valueType: 'var', regex: '^SH', regexType: 'value', flags: 'i', flagsType: 'value', outputVar: 't' }),
        setD('t', 'var')])],
})
add('ops-case-split-join', {
    triggers: [D([getD('cur'), src('v2ToUpperCase', 'cur', { outputVar: 'up' }, 'var'), src('v2SplitString', 'up', { delimiter: 'O', delimiterType: 'value', outputVar: 'parts' }, 'var'),
        e('v2JoinArrayVar', { var: 'parts', varType: 'var', delimiter: '-', delimiterType: 'value', outputVar: 'j' }), src('v2ToLowerCase', 'j', { outputVar: 'j' }, 'var'), setD('j', 'var')])],
})
add('ops-chars', {
    triggers: [D([getD('cur'), src('v2GetCharAt', 'cur', { index: '1', indexType: 'value', outputVar: 'at' }, 'var'),
        src('v2GetCharCount', 'cur', { outputVar: 'count' }, 'var'), src('v2SetCharAt', 'cur', { index: '0', indexType: 'value', value: 'S', valueType: 'value', outputVar: 'cap' }, 'var'),
        concat('cap', 'var', 'at', 'var', 'cap'), concat('cap', 'var', 'count', 'var', 'cap'), setD('cap', 'var')])],
})
add('ops-arrays', {
    triggers: [D([e('v2MakeArrayVar', { var: 'list' }), ...['a', 'b', 'c'].map(value => arr('v2PushArrayVar', { value, valueType: 'value' })),
        arr('v2GetArrayVar', { index: '1', indexType: 'value', outputVar: 'second' }), arr('v2GetArrayVarLength', { outputVar: 'len' }),
        arr('v2PopArrayVar', { outputVar: 'popped' }), arr('v2ShiftArrayVar', { outputVar: 'shifted' }), arr('v2UnshiftArrayVar', { value: 'z', valueType: 'value' }),
        arr('v2SpliceArrayVar', { start: '1', startType: 'value', item: 'ins', itemType: 'value' }),
        arr('v2SliceArrayVar', { start: '0', startType: 'value', end: '2', endType: 'value', outputVar: 'head' }),
        arr('v2GetIndexOfValueInArrayVar', { value: 'b', valueType: 'value', outputVar: 'ib' }), arr('v2RemoveIndexFromArrayVar', { index: '0', indexType: 'value' }),
        arr('v2SetArrayVar', { index: '0', indexType: 'value', value: 'first', valueType: 'value' }),
        e('v2JoinArrayVar', { var: 'list', varType: 'var', delimiter: ',', delimiterType: 'value', outputVar: 'joined' }),
        ...['second', 'len', 'popped', 'shifted', 'head', 'ib'].flatMap(name => [concat('joined', 'var', '|', 'value', 'joined'), concat('joined', 'var', name, 'var', 'joined')]),
        setD('joined', 'var')])],
})
add('ops-array-from-stored', { triggers: [D([e('v2JoinArrayVar', { var: 'arr', varType: 'var', delimiter: '+', delimiterType: 'value', outputVar: 'j' }), setD('j', 'var')])] })
add('ops-calculate', { triggers: [D([out('v2Calculate', { expression: '$hp * 2 + 1', expressionType: 'value', outputVar: 'r' }), setD('r', 'var')])] })
add('ops-random', { random: [0.5], triggers: [D([out('v2Random', { min: '1', minType: 'value', max: '10', maxType: 'value', outputVar: 'r' }), setD('r', 'var')])] })
add('ops-console-log', {
    triggers: [D([getD('cur'), e('v2ConsoleLog', { source: 'cur', sourceType: 'var' }), e('v2ConsoleLog', { source: '[{{getvar::hp}}]', sourceType: 'value' })])],
})
add('ops-if-else', { triggers: [D([iff('hp', '=', '11'), setD('eq', 'value', 1), end(1), els(), setD('ne', 'value', 1), end(1)])] })
add('ops-if-advanced', { triggers: [D([adv('var', 'hp', '>', 'value', '5'), setD('big', 'value', 1), end(1)])] })

// `v2MakeArrayVar` with a bracketed name returns from `runTrigger`, so the caller keeps its data.
add('return-make-array-bracket', { tempVars: {}, triggers: [D([setD('changed'), set('a', '1'), e('v2MakeArrayVar', { var: '[x]' }), set('b', '2')])] })
add('return-make-array-bracket-from-cbs', { chat: { scriptstate: { $br: '[y]' } }, triggers: [D([setD('changed'), e('v2MakeArrayVar', { var: '{{getvar::br}}' })])] })
add('return-stops-later-triggers', { triggers: [D([e('v2MakeArrayVar', { var: '[x]' })]), D([setD('never')])] })

// Conditions, which read the chat the caller passes: its loaded messages and their absolute count.
const guarded = (conditions) => [{ ...D([setD('pass')]), conditions }]
add('cond-chatindex', { triggers: guarded([cond('chatindex', { operator: '=', value: '4' })]) })
add('cond-chatindex-fail', { triggers: guarded([cond('chatindex', { operator: '>', value: '4' })]) })
add('cond-chatindex-window', { historyStart: 10, triggers: guarded([cond('chatindex', { operator: '=', value: '14' })]) })
add('cond-exists-strict', { triggers: guarded([exists('Great', 'strict', 1)]) })
add('cond-exists-loose-fail', { triggers: guarded([exists('nothing', 'loose', 4)]) })
add('cond-exists-window-loaded-rows', { historyStart: 10, triggers: guarded([exists('hello', 'strict', 4)]) })
add('cond-var-stored', { triggers: guarded([varCond('hp', '>', '9')]) })
add('cond-var-reads-temp-of-earlier-trigger', { triggers: [D([set('gate', 'open')]), ...guarded([varCond('gate', '=', 'open')])] })
add('cond-value-cbs', { triggers: guarded([cond('value', { var: '{{getvar::name}}', operator: '=', value: 'Bob' })]) })
add('cond-var-missing-null', { triggers: guarded([varCond('missing', 'null', '')]) })

// A trigger the native runner declines in display mode too.
add('decline-split-regex', { triggers: [D([src('v2SplitString', 'a1b', { delimiter: '\\d', delimiterType: 'regex', outputVar: 'p' })])], native: 'unsupported-trigger-split-regex' })

// The live streaming row: a detached chat with the stored messages and the reply, or with the reply alone.
const rowOnly = (effect, extra) => T('code', 'start', [{ type: 'triggercode', code: 'x' }, ...effect], extra)
transient('transient-full-history', { triggers: [D(appendD('!'), { conditions: [cond('chatindex', { operator: '=', value: '5' })] })] })
transient('transient-exists-reads-reply', { triggers: guarded([exists('streaming', 'strict', 1)]) })
transient('transient-row-only-chatindex', { fullHistory: false, triggers: [rowOnly([setD('row')], { conditions: [cond('chatindex', { operator: '=', value: '1' })] })] })
transient('transient-row-only-without-history', { fullHistory: false, triggers: [rowOnly([setD('found')], { conditions: [exists('Great', 'strict', 4)] })] })
transient('transient-trigger-id-null', { previousTriggerId: 'prev', triggers: [D([setD('{{trigger_id}}')])] })
transient('transient-variables', { triggers: [D([set('hp', '1'), set('t', 'x'), setD('{{getvar::hp}}'), ...appendD('/'), concat('cur', 'var', 'hp', 'var', 'cur'), concat('cur', 'var', 't', 'var', 'cur'), setD('cur', 'var')])] })
transient('transient-skips-writes', {
    triggers: [D([e('v2ModifyChat', { index: '0', indexType: 'value', value: 'edited', valueType: 'value' }), e('v2CutChat', { start: '0', startType: 'value', end: '1', endType: 'value' }),
        v1('setvar', { var: 'a', value: '1', operator: '=' }), ...appendD('.')])],
})
transient('transient-make-array-bracket', { triggers: [D([setD('changed'), e('v2MakeArrayVar', { var: '[x]' })])] })
transient('transient-no-display-trigger', { triggers: [S([setD('start')])] })
// The parser context's chat variable snapshot against the selected chat's: keys without a leading `$`, stored nulls and
// repeated default keys read differently.
const snapshotState = { plain: 'p', $$dollar: 'dd', $dflt: null }
const snapshotTriggers = [D([set('v', 'dflt', '=', 'var'), setD('{{getvar::plain}}|{{getvar::$dollar}}|{{getvar::dflt}}|{{getvar::dup}}|'),
    getD('cur'), concat('cur', 'var', 'v', 'var', 'cur'), set('w', 'dup', '=', 'var'), concat('cur', 'var', 'w', 'var', 'cur'), setD('cur', 'var')])]
const snapshotCharacter = { defaultVariables: 'dflt=fromChar\ndup=first\ndup=second' }
transient('transient-cbs-snapshot', { chat: { scriptstate: snapshotState }, character: snapshotCharacter, triggers: snapshotTriggers })
add('live-cbs-conversation', { chat: { scriptstate: snapshotState }, character: snapshotCharacter, triggers: snapshotTriggers })

// A skipped effect leaves `currentIndent` as it was, and the indent and the local scopes outlive the trigger, so the
// next trigger's `var` condition reads the local from the indent the first one left.
const readsLocal = [{ ...D([setD('pass')]), conditions: [varCond('x', '=', 'in')] }]
add('indent-skipped-effect-keeps-local', { triggers: [D([local('x', 'in', 'value', 1), e('v2Header', { value: 'h' })]), ...readsLocal] })
add('indent-skipped-after-break-loop', {
    triggers: [D([e('v2LoopNTimes', { value: '1', valueType: 'value' }), local('x', 'in', 'value', 1), e('v2BreakLoop', {}, 1), end(1, true),
        e('v2ModifyChat', { index: '0', indexType: 'value', value: 'edited', valueType: 'value' })]), ...readsLocal],
})
add('indent-loop-header-keeps-local', { triggers: [D([local('x', 'in', 'value', 1), e('v2Loop')]), ...readsLocal] })

// `displayData` ends as the value `v2GetArrayVar` read from a stored array, without a caller-supplied `tempVars`.
const element = (stored) => ({ chat: { scriptstate: { $items: stored } }, triggers: [D([e('v2GetArrayVar', { var: 'items', index: '0', indexType: 'value', outputVar: 'n' }), setD('n', 'var')])] })
add('state-set-number-from-array', element('[5]'))
add('state-set-bool-from-array', element('[true]'))
add('state-set-object-from-array', element('[{"k":"v"}]'))

// A display run skips `v2RunTrigger` and v1 `runtrigger`, so a callee that would decline is never compiled.
const declining = T('sub', 'manual', [e('v2Command', { value: '/pass x', valueType: 'value' })])
add('skip-run-trigger-callee-would-decline', { triggers: [D([e('v2RunTrigger', { target: 'sub' }), setD('caller ran')]), declining] })
add('skip-v1-runtrigger', { triggers: [D([v1('runtrigger', { value: 'sub' }), setD('caller ran')]), declining] })

add('cond-exists-regex', { triggers: guarded([exists('^hello|Gr[e]at', 'regex', 4)]) })
add('cond-exists-regex-fail', { triggers: guarded([exists('^Great$', 'regex', 4)]) })
// `$name` in an expression reads through the trigger's `getVar`: a local, then the caller's `tempVars`.
add('ops-calculate-temp-and-local', {
    tempVars: { t: '2' }, triggers: [D([local('l', '3'), out('v2Calculate', { expression: '$t * 10 + $l', expressionType: 'value', outputVar: 'r' }), setD('r', 'var')])],
})

// A request run receives all formatted rows as JSON and keeps its temporary variables across card and module triggers.
const R = (effect, extra) => T('', 'request', effect, extra)
const getContent = (index, outputVar, indexType = 'value') => out('v2GetRequestState', { index, indexType, outputVar })
const setContent = (index, value, valueType = 'value', indexType = 'value') => e('v2SetRequestState', { index, indexType, value, valueType })
const getRole = (index, outputVar) => out('v2GetRequestStateRole', { index, indexType: 'value', outputVar })
const setRole = (index, value, valueType = 'value') => e('v2SetRequestStateRole', { index, indexType: 'value', value, valueType })
const request = (id, triggers, extra = {}) => add(id, {
    variant: 'request',
    display: JSON.stringify([
        { role: 'system', content: 'guide', memo: 'instructions' },
        { role: 'user', content: 'ask', multimodals: [{ type: 'image', data: 'inline' }], plugin: { tags: [true, 0, null] } },
        { role: 'assistant', content: 'reply', thoughts: ['draft'] },
    ]),
    triggers, ...extra,
})

request('request-card-then-module', [R([
    set('at', '0x1'), getContent('at', 'part_{{getvar::hp}}', 'var'),
    concat('part_10', 'var', '!', 'value', 'part'), setContent('at', 'part', 'var', 'var'),
    out('v2GetRequestStateLength', { outputVar: 'count' }),
])], {
    historyStart: 10,
    root: { enabledModules: ['rewrite'], modules: [module('rewrite', [R([
        getContent('1', 'changed'), concat('changed', 'var', 'count', 'var', 'joined'), setContent('2', 'joined', 'var'),
    ], { conditions: [cond('chatindex', { operator: '=', value: '14' })] })])] },
})
request('request-stored-default-and-cbs', [R([
    getContent('1', 'hp'), getRole('0', 'dflt'), getContent('2', 'fresh'), local('name', 'local'),
    setContent('0', 'hp', 'var'), setContent('1', 'dflt', 'var'),
    setContent('2', '{{getvar::name}}/{{getvar::fresh}}/{{getvar::hp}}'),
])])
request('request-role-round-trip', [R([
    getRole('-0', 'prior'), setRole('0', 'user'), setRole('1', 'assistant'), setRole('2', 'prior', 'var'),
    getRole('2', 'changed'), setContent('0', 'changed', 'var'),
])])
request('request-missing-reads-and-invalid-roles', [R([
    getContent('3', 'past'), getRole('0.5', 'fraction'), setContent('0', 'past', 'var'), setContent('1', 'fraction', 'var'),
    setRole('0', 'User'), setRole('1', 'assistant '), setRole('2', 'function'), setRole('3', 'invalid'),
])])
request('request-skips-display-and-hosts', [D([setD('other mode')]), R([
    getD('leak'), setD('not JSON'), e('v2ShowAlert', { value: 'ignored', valueType: 'value' }),
    e('v2ModifyChat', { index: '0', indexType: 'value', value: 'ignored', valueType: 'value' }),
    setContent('2', 'leak', 'var'),
])])
request('request-skips-unreached-write', [R([
    iff('hp', '=', '0'), { ...setContent('3', 'unreached'), indent: 1 }, end(1), setContent('1', 'after'),
])])
request('request-bad-content-write', [R([setRole('0', 'user'), setContent('-1', 'bad')])])
request('request-bad-role-write', [R([setContent('1', 'before'), setRole('3', 'assistant')])])
request('request-early-return', [R([setContent('0', 'before'), e('v2MakeArrayVar', { var: '[x]' })])])

const file = { schema: 1, base, cases }
const path = fileURLToPath(new URL('../../tests/fixtures/rust-core/triggers/display.cases.json', import.meta.url))
writeFileSync(path, `${JSON.stringify(file, null, 1)}\n`)
console.log(`${cases.length} display and request cases`)
