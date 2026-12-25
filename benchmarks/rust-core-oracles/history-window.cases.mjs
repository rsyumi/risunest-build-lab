// Writes the synthetic case files of the history-window oracle (tests/fixtures/rust-core/history-window/*.cases.json).
// Add cases here, run `node benchmarks/rust-core-oracles/history-window.cases.mjs`, then regenerate the expected files
// with RUST_CORE_ORACLE_WRITE=1.
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'

const dir = fileURLToPath(new URL('../../tests/fixtures/rust-core/history-window/', import.meta.url))
mkdirSync(dir, { recursive: true })

function write(set, cases) {
    const ids = new Set()
    for (const entry of cases) { if (ids.has(entry.id)) throw new Error(`duplicate ${set} ${entry.id}`); ids.add(entry.id) }
    const text = `{"schema": 1, "cases": [\n${cases.map(entry => JSON.stringify(entry)).join(',\n')}\n]}\n`
    if (text.includes('\r')) throw new Error('CR in cases')
    writeFileSync(join(dir, `${set}.cases.json`), text)
    console.log(set, cases.length)
}

// Numbers travel as their JS string form so that NaN, the infinities and -0 survive JSON.
const repr = (value) => Object.is(value, -0) ? '-0' : String(value)

// --- selection: selectHistoryWindow ---
// A row is `{ data: 'r<index>' }` unless `disabled` or `data` overrides name a tagged value for it. `tokens[i]` is the
// count of row i's text; a text that is not 'r<index>' (the empty string TS counts for a non-string `data`) costs
// `emptyTokens`.
const filled = (count, tokens) => Array.from({ length: count }, (_, index) => typeof tokens === 'function' ? tokens(index) : tokens)
function selection(id, { rows, tokens = 10, maxContext, multiplier = 1, minimumMessages = 1, extendTo = null, disabled = {},
    data = {}, emptyTokens = 0 }) {
    return {
        id, maxContext: repr(maxContext), multiplier: repr(multiplier), minimumMessages: repr(minimumMessages), extendTo,
        tokens: Array.isArray(tokens) ? tokens : filled(rows, tokens), emptyTokens,
        disabled: Object.entries(disabled).map(([index, value]) => [Number(index), value]),
        data: Object.entries(data).map(([index, value]) => [Number(index), value]),
    }
}
const TRUE = ['bool', true]
const ALL_BEFORE = ['string', 'allBefore']
const selectionCases = [
    selection('empty-conversation', { rows: 0, maxContext: 100 }),
    selection('single-row-under-budget', { rows: 1, maxContext: 100 }),
    selection('single-row-over-budget', { rows: 1, tokens: 500, maxContext: 100 }),
    selection('stops-at-budget', { rows: 100, maxContext: 50 }),
    // 30 tokens meet a budget of 30 with three rows; older enabled rows sit behind them.
    selection('budget-met-exactly', { rows: 40, maxContext: 30 }),
    selection('budget-met-exactly-uneven', { rows: 12, tokens: [5, 5, 5, 5, 5, 5, 5, 5, 4, 7, 3, 6], maxContext: 16 }),
    selection('budget-just-missed', { rows: 40, maxContext: 25 }),
    selection('budget-zero-takes-one-row', { rows: 10, maxContext: 0 }),
    selection('zero-token-rows', { rows: 20, tokens: (index) => index < 15 ? 4 : 0, maxContext: 8 }),
    selection('budget-never-reached', { rows: 30, maxContext: 1000 }),
    selection('budget-infinite', { rows: 70, maxContext: Infinity }),
    selection('budget-nan', { rows: 20, maxContext: NaN }),
    selection('disabled-rows-skipped', { rows: 10, maxContext: 20, disabled: { 9: TRUE, 8: TRUE, 6: TRUE } }),
    selection('disabled-values-not-true', {
        rows: 12, maxContext: 60, disabled: {
            11: ['string', 'true'], 10: ['number', '1'], 9: ['bool', false], 8: ['null'], 7: ['string', 'allbefore'],
            6: ['string', ''], 5: ['object', []], 4: ['array', []],
        },
    }),
    selection('all-before-inside-walk', { rows: 10, maxContext: 1000, disabled: { 7: ALL_BEFORE } }),
    selection('all-before-newest-row', { rows: 10, maxContext: 1000, disabled: { 9: ALL_BEFORE } }),
    selection('all-before-oldest-row', { rows: 10, maxContext: 1000, disabled: { 0: ALL_BEFORE } }),
    selection('all-before-outside-walk', { rows: 40, maxContext: 50, disabled: { 10: ALL_BEFORE } }),
    selection('all-before-after-budget-row', { rows: 40, maxContext: 30, disabled: { 36: ALL_BEFORE } }),
    selection('all-before-behind-disabled', { rows: 12, maxContext: 1000, disabled: { 11: TRUE, 10: TRUE, 9: ALL_BEFORE } }),
    selection('two-markers-newest-wins', { rows: 20, maxContext: 1000, disabled: { 5: ALL_BEFORE, 14: ALL_BEFORE } }),
    selection('minimum-above-one', { rows: 20, maxContext: 10, minimumMessages: 5, disabled: { 16: TRUE } }),
    selection('minimum-above-rows', { rows: 6, maxContext: 10, minimumMessages: 9 }),
    selection('minimum-with-marker', { rows: 20, maxContext: 10, minimumMessages: 8, disabled: { 15: ALL_BEFORE } }),
    selection('minimum-fraction', { rows: 20, maxContext: 10, minimumMessages: 2.5 }),
    selection('minimum-nan', { rows: 20, maxContext: 10, minimumMessages: NaN }),
    selection('minimum-zero', { rows: 20, maxContext: 25, minimumMessages: 0 }),
    selection('data-not-string', {
        rows: 12, maxContext: 1000, emptyTokens: 3,
        data: { 11: ['number', '42'], 10: ['null'], 9: ['object', []], 8: ['array', [['string', 'r8']]], 7: ['bool', true],
            6: ['undefined'], 5: ['string', ''] },
    }),
    selection('data-not-string-reaches-budget', { rows: 12, maxContext: 25, emptyTokens: 9, data: { 11: ['number', '7'], 10: ['null'] } }),
    // 100 * 1.1 is 110.00000000000001, so ten rows of 11 tokens fall short and the walk takes an eleventh.
    selection('multiplier-fraction-above', { rows: 20, tokens: 11, maxContext: 100, multiplier: 1.1 }),
    selection('multiplier-fraction-below', { rows: 30, tokens: 5, maxContext: 100, multiplier: 1.15 }),
    selection('multiplier-fraction-exact', { rows: 10, maxContext: 10, multiplier: 1.5, tokens: [5, 5, 5, 5, 5, 5, 5, 5, 5, 10] }),
    selection('multiplier-two', { rows: 50, maxContext: 40, multiplier: 2 }),
    selection('page-63-rows', { rows: 63, tokens: 1, maxContext: 1000 }),
    selection('page-64-rows', { rows: 64, tokens: 1, maxContext: 1000 }),
    selection('page-65-rows', { rows: 65, tokens: 1, maxContext: 1000 }),
    selection('page-boundary-stop-64', { rows: 200, tokens: 1, maxContext: 64 }),
    selection('page-boundary-stop-65', { rows: 200, tokens: 1, maxContext: 65 }),
    selection('page-boundary-stop-128', { rows: 200, tokens: 1, maxContext: 128 }),
    selection('page-boundary-stop-129', { rows: 200, tokens: 1, maxContext: 129 }),
    selection('page-boundary-marker-at-136', { rows: 200, tokens: 1, maxContext: 1000, disabled: { 136: ALL_BEFORE } }),
    selection('page-boundary-marker-at-135', { rows: 200, tokens: 1, maxContext: 1000, disabled: { 135: ALL_BEFORE } }),
    selection('page-boundary-disabled-run', {
        rows: 140, tokens: 2, maxContext: 20, disabled: Object.fromEntries(Array.from({ length: 70 }, (_, i) => [139 - i, TRUE])),
    }),
    selection('extend-below-walk', { rows: 100, maxContext: 100, extendTo: 40 }),
    selection('extend-above-walk', { rows: 100, maxContext: 100, extendTo: 95 }),
    selection('extend-equal-walk', { rows: 100, maxContext: 100, extendTo: 90 }),
    selection('extend-to-zero', { rows: 100, maxContext: 100, extendTo: 0 }),
    selection('extend-beyond-total', { rows: 100, maxContext: 100, extendTo: 150 }),
    selection('extend-crosses-marker', { rows: 100, maxContext: 100, extendTo: 20, disabled: { 60: ALL_BEFORE } }),
    selection('extend-reaches-marker', { rows: 100, maxContext: 100, extendTo: 60, disabled: { 60: ALL_BEFORE } }),
    selection('extend-marker-below-target', { rows: 100, maxContext: 100, extendTo: 61, disabled: { 60: ALL_BEFORE } }),
    selection('extend-after-walk-marker', { rows: 100, maxContext: 1000, extendTo: 0, disabled: { 92: ALL_BEFORE } }),
    selection('extend-counts-nothing', {
        rows: 100, maxContext: 100, extendTo: 70, emptyTokens: 50,
        disabled: { 85: TRUE, 80: TRUE }, data: { 84: ['number', '1'], 75: ['null'] },
    }),
    selection('extend-across-pages', { rows: 200, tokens: 1, maxContext: 10, extendTo: 10 }),
    selection('extend-whole-walk', { rows: 30, maxContext: 10000, extendTo: 5 }),
    selection('extend-empty-conversation', { rows: 0, maxContext: 100, extendTo: 0 }),
]

// --- mode: admitHistoryWindow ---
const supaModelTypes = [['string', 'none'], ['string', 'subModel'], ['undefined'], ['null'], ['string', '']]
const modeCases = []
for (const [requested, enabled, maxContext] of [
    [false, true, 100], [true, false, 100], [false, false, 100], [true, true, 0], [true, true, -0], [true, true, -1],
    [true, true, NaN], [true, true, 0.5], [true, true, Infinity], [true, true, -Infinity],
]) {
    for (const hypaV3 of [false, true]) {
        modeCases.push({ id: `gate-${requested}-${enabled}-${repr(maxContext)}-hypa-${hypaV3}`, requested, enabled,
            maxContext: repr(maxContext), supaMemory: hypaV3, supaModelType: ['string', 'none'], hanuraiEnable: false, hypav2: false, hypaV3 })
    }
}
for (const supaMemory of [false, true]) {
    for (const supaModelType of supaModelTypes) {
        for (const hanuraiEnable of [false, true]) {
            for (const hypav2 of [false, true]) {
                for (const hypaV3 of [false, true]) {
                    const model = supaModelType[0] === 'string' ? supaModelType[1] || 'empty' : supaModelType[0]
                    modeCases.push({
                        id: `memory-${supaMemory}-${model}-hanurai-${hanuraiEnable}-v2-${hypav2}-v3-${hypaV3}`,
                        requested: true, enabled: true, maxContext: '100', supaMemory, supaModelType, hanuraiEnable, hypav2, hypaV3,
                    })
                }
            }
        }
    }
}

// --- index: the historyWindowIndex.ts helpers on a window of `length` rows that starts at `start` ---
const indexValues = (start, length) => [...new Set([
    '-0', '0', 'NaN', 'Infinity', '-Infinity', '1e21', '-1e21', '0.5', '-0.5', '1.5', '-1', '-1.5', '-2',
    repr(-length), repr(-length - 1), repr(-(start + length)), repr(-(start + length) - 1),
    repr(start - 1), repr(start - 0.5), repr(start), repr(start + 0.5), repr(start + 0.9), repr(start + 1), repr(start + 1.5),
    repr(start + length - 1), repr(start + length - 0.5), repr(start + length), repr(start + length + 1),
])]
const sliceValues = (start, length) => {
    const total = start + length
    const ends = [null, '0', 'NaN', '-1', '-3', repr(start - 1), repr(start), repr(start + 1), repr(start + 2.5), repr(total),
        repr(total + 5), 'Infinity', '-Infinity', repr(-length), repr(-total - 2)]
    const starts = [null, '0', 'NaN', '-1', '-2.5', '-Infinity', 'Infinity', repr(start - 2), repr(start), repr(start + 1),
        repr(total - 1), repr(total), repr(-length - 1), repr(-total)]
    return starts.flatMap(from => ends.map(to => [from, to]))
}
const indexCases = [[0, 0], [0, 5], [6, 0], [3, 1], [6, 4], [10, 7], [1000, 9], [37, 64]].map(([start, length]) => ({
    id: `window-${start}-${length}`, start, length, indices: indexValues(start, length), slices: sliceValues(start, length),
}))

// --- edits: the TS edit sites on a window chat over a store of synthetic rows ---
// Lua ops run inside one edit listener: setChat, setChatRole, cutChat, removeChat, insertChat, addChat. A `cutChat`
// start of null passes nil; an end of null leaves the argument out, and 'nil' passes nil, which TS reads as `null`.
// Trigger ops are `cutchat` and `modifychat` effects of one start trigger. Numbers are reprs; `expect` pins a few
// results written by hand, so that a broken mock cannot pass as an empty edit.
const editCases = [
    { id: 'lua-set-inside-and-before', site: 'lua', total: 20, start: 12, ops: [
        ['setChat', '15', 'edited'], ['setChat', '3', 'ignored'], ['setChat', '11', 'ignored'], ['setChat', '-1', 'last'],
        ['setChat', '-8', 'first-in-window'], ['setChat', '-9', 'ignored'], ['setChat', '13.7', 'fraction'],
    ], expect: { 12: 'first-in-window', 13: 'fraction', 15: 'edited', 19: 'last' } },
    { id: 'lua-set-nan-and-infinities', site: 'lua', total: 20, start: 12, ops: [
        ['setChat', 'NaN', 'nan'], ['setChat', 'Infinity', 'inf'], ['setChat', '-Infinity', 'neg-inf'], ['setChat', '-0.5', 'neg-half'],
        ['setChat', '20', 'past-end'], ['setChat', '11.9', 'before'],
    ] },
    { id: 'lua-set-nan-window-at-zero', site: 'lua', total: 6, start: 0, ops: [['setChat', 'NaN', 'nan'], ['setChat', '-0.5', 'neg-half']],
        expect: { 0: 'neg-half' } },
    { id: 'lua-set-role', site: 'lua', total: 10, start: 4, ops: [
        ['setChatRole', '5', 'user'], ['setChatRole', '4', 'char'], ['setChatRole', '2', 'char'], ['setChatRole', '-1', 'user'],
        ['setChatRole', 'NaN', 'user'], ['setChatRole', '6.5', 'other'],
    ] },
    { id: 'lua-remove-before-inside-negative', site: 'lua', total: 20, start: 12, ops: [
        ['removeChat', '3'], ['removeChat', '11'], ['removeChat', '14'], ['removeChat', '-1'], ['removeChat', 'NaN'],
        ['removeChat', '-30'], ['removeChat', '100'], ['removeChat', '12.6'],
    ] },
    { id: 'lua-remove-fraction-and-negative', site: 'lua', total: 15, start: 5, ops: [
        ['removeChat', '-2.5'], ['removeChat', '7.9'], ['removeChat', '-0'], ['removeChat', '-Infinity'], ['removeChat', 'Infinity'],
    ] },
    { id: 'lua-insert-before-inside-ends', site: 'lua', total: 20, start: 12, ops: [
        ['insertChat', '3', 'char', 'ignored'], ['insertChat', '12', 'user', 'front'], ['insertChat', '15', 'char', 'middle'],
        ['insertChat', '-1', 'user', 'before-last'], ['insertChat', '100', 'char', 'end'], ['insertChat', 'NaN', 'char', 'ignored'],
        ['insertChat', '11.5', 'char', 'ignored'], ['insertChat', '-50', 'char', 'ignored'],
    ], expect: { 12: 'front' } },
    { id: 'lua-insert-window-at-zero', site: 'lua', total: 6, start: 0, ops: [
        ['insertChat', 'NaN', 'char', 'nan-front'], ['insertChat', '-50', 'user', 'clamped-front'], ['insertChat', '2.5', 'char', 'fraction'],
    ] },
    { id: 'lua-add', site: 'lua', total: 8, start: 5, ops: [['addChat', 'user', 'tail'], ['addChat', 'char', 'tail2']] },
    { id: 'lua-cut-spans-boundary', site: 'lua', total: 20, start: 12, ops: [['cutChat', '5', '15']] },
    { id: 'lua-cut-before-window', site: 'lua', total: 20, start: 12, ops: [['cutChat', '0', '10']] },
    { id: 'lua-cut-negative', site: 'lua', total: 20, start: 12, ops: [['cutChat', '-3', null]], expect: { 12: 'm17' } },
    { id: 'lua-cut-nil-start', site: 'lua', total: 20, start: 12, ops: [['cutChat', null, '-2']] },
    { id: 'lua-cut-explicit-nil-end', site: 'lua', total: 20, start: 12, ops: [['cutChat', '14', 'nil']] },
    { id: 'lua-cut-explicit-nil-end-at-zero', site: 'lua', total: 6, start: 0, ops: [['cutChat', '2', 'nil']] },
    { id: 'lua-cut-fractions', site: 'lua', total: 20, start: 12, ops: [['cutChat', '13.5', '18.9']] },
    { id: 'lua-cut-nan-end', site: 'lua', total: 20, start: 12, ops: [['cutChat', '14', 'NaN']] },
    { id: 'lua-cut-reversed', site: 'lua', total: 20, start: 12, ops: [['cutChat', '18', '14']] },
    { id: 'lua-cut-then-edit', site: 'lua', total: 20, start: 12, ops: [
        ['cutChat', '14', null], ['setChat', '12', 'shifted'], ['setChat', '19', 'gone'], ['removeChat', '-1'], ['insertChat', '13', 'user', 'in'],
    ] },
    { id: 'lua-mixed-window-at-zero', site: 'lua', total: 8, start: 0, ops: [
        ['setChat', '2', 'two'], ['removeChat', '-1'], ['cutChat', '1', '-1'], ['insertChat', '0', 'char', 'zero'], ['setChatRole', '-1', 'user'],
    ] },
    { id: 'trigger-modify-inside-and-before', site: 'trigger', total: 20, start: 12, ops: [
        ['modifychat', '15', 'edited'], ['modifychat', '3', 'ignored'], ['modifychat', '11', 'ignored'], ['modifychat', '19', 'tail'],
        ['modifychat', '-1', 'ignored'], ['modifychat', '13.5', 'ignored'], ['modifychat', 'NaN', 'ignored'], ['modifychat', '20', 'ignored'],
        ['modifychat', '-0', 'ignored'], ['modifychat', '12', 'first'],
    ], expect: { 12: 'first', 15: 'edited', 19: 'tail' } },
    { id: 'trigger-modify-window-at-zero', site: 'trigger', total: 6, start: 0, ops: [
        ['modifychat', '-0', 'neg-zero'], ['modifychat', '-1', 'ignored'], ['modifychat', '2.5', 'ignored'], ['modifychat', '5', 'last'],
    ] },
    { id: 'trigger-cut-negative', site: 'trigger', total: 20, start: 12, ops: [['cutchat', '-3', '20']], expect: { 12: 'm17' } },
    { id: 'trigger-cut-spans-boundary', site: 'trigger', total: 20, start: 12, ops: [['cutchat', '0', '15']] },
    { id: 'trigger-cut-before-window', site: 'trigger', total: 20, start: 12, ops: [['cutchat', '2', '11']] },
    { id: 'trigger-cut-nan', site: 'trigger', total: 20, start: 12, ops: [['cutchat', 'NaN', 'NaN']] },
    { id: 'trigger-cut-infinite-end', site: 'trigger', total: 20, start: 12, ops: [['cutchat', '13.2', 'Infinity']] },
    { id: 'trigger-cut-then-modify', site: 'trigger', total: 20, start: 12, ops: [
        ['cutchat', '15', '20'], ['modifychat', '12', 'shifted'], ['modifychat', '17', 'gone'], ['modifychat', '16', 'still-here'],
    ] },
]

// --- summaries: planHistoryWindowHypaV3 and planSummaryAwarePromptMetadata ---
// `messages` holds each row's id, or [id, disabled].
const summaries = (id, messages, memos, preserve = true) => ({ id, messages, summaries: memos, preserve })
const summariesCases = [
    summaries('none', ['a', 'b'], []),
    summaries('all-exist', ['a', 'b', 'c', 'd'], [['a'], ['b', 'c']], false),
    summaries('last-memo-deleted', ['a', 'b', 'c', 'd'], [['a'], ['b', 'deleted']]),
    summaries('last-memo-deleted-cleaned', ['a', 'b', 'c', 'd'], [['a'], ['b', 'deleted']], false),
    summaries('later-summaries-deleted', ['a', 'b', 'c', 'd'], [['a'], ['b', 'deleted'], ['also deleted']]),
    summaries('later-summary-empty', ['a', 'b', 'c'], [['a'], []], false),
    summaries('every-summary-empty', ['a', 'b'], [[], []]),
    summaries('every-memo-deleted', ['a', 'b'], [['x'], ['y', 'z']]),
    summaries('every-memo-deleted-cleaned', ['a', 'b'], [['x'], ['y', 'z']], false),
    summaries('memos-out-of-order', ['a', 'b', 'c', 'd'], [['c'], ['b', 'a', 'deleted']]),
    summaries('disabled-row-does-not-count', ['a', ['b', true], 'c', 'd'], [['a', 'b']]),
    summaries('marker', ['a', ['mark', 'allBefore'], 'b', 'c'], [['a'], ['b', 'deleted']]),
    summaries('marker-with-older-memos', ['a', ['mark', 'allBefore'], 'b', 'c'], [['a']]),
    summaries('marker-with-older-memos-cleaned', ['a', ['mark', 'allBefore'], 'b', 'c'], [['a']], false),
]

write('selection', selectionCases)
write('summaries', summariesCases)
write('mode', modeCases)
write('index', indexCases)
write('edits', editCases)
