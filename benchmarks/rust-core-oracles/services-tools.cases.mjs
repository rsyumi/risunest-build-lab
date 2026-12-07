// Writes the case file the built-in tool oracle (services-tools.oracle.test.ts) reads under
// tests/fixtures/rust-core/services/tools: the `internal:dice` client. The cases are deterministic and use synthetic
// values only.
//
// A case runs one client method: `connect` (`checkHandshake()`), `serverInfo` (the field), `listTools`, `close`, or
// `callTool` with `name` and `args` (no `args` key passes `undefined`). A `route` case calls the `callTool` of mcp.ts
// with a module that selects `internal:dice`, so the name is looked up the way a send looks it up. `tape` holds the
// values `Math.random` returns, in order, and the run must draw all of them and no more. `engine` marks a case whose
// thrown message is text of the JavaScript engine after its error name.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/services/tools')
mkdirSync(out, { recursive: true })

// Mulberry32: draws that are exact multiples of 2^-32, so the JSON text of each value reads back as the same double.
function draws(count, seed) {
    let state = seed >>> 0
    const values = []
    for (let index = 0; index < count; index++) {
        state = (state + 0x6d2b79f5) >>> 0
        let mixed = Math.imul(state ^ (state >>> 15), 1 | state)
        mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed
        values.push(((mixed ^ (mixed >>> 14)) >>> 0) / 4294967296)
    }
    return values
}

// The largest double below 1.
const nearOne = 1 - 2 ** -53

const roll = (id, args, tape, extra = {}) => ({ id, op: 'callTool', name: 'rollDice', args, tape, ...extra })
const notation = (id, value, tape) => roll(id, { notation: value }, tape)
const nines = '9'.repeat(310)
const zeros = '0'.repeat(320)

const cases = [
    { id: 'handshake', op: 'connect' },
    { id: 'server-info', op: 'serverInfo' },
    { id: 'list', op: 'listTools' },
    { id: 'close', op: 'close' },

    // The forms of the arguments object.
    { id: 'args-undefined', op: 'callTool', name: 'rollDice', tape: [], engine: true },
    roll('args-null', null, [], { engine: true }),
    roll('args-string', '2d6', []),
    roll('args-number', 3, []),
    roll('args-boolean', false, []),
    roll('args-array', ['2d6'], []),
    roll('args-empty-object', {}, []),
    roll('args-extra-keys', { seed: 4, notation: '1d6', nested: { notation: '9d9' } }, draws(1, 1)),

    // The forms of `notation` that are not strings.
    notation('notation-null', null, []),
    notation('notation-number', 20, []),
    notation('notation-negative-number', -2, []),
    notation('notation-fraction-number', 1.5, []),
    notation('notation-large-number', 1e21, []),
    notation('notation-boolean', true, []),
    notation('notation-array', ['2d6', 'd4'], draws(3, 2)),
    notation('notation-nested-array', [['1d4'], null, 3, 'd2'], draws(2, 3)),
    notation('notation-object', {}, []),
    { ...notation('notation-own-tostring', { toString: 'x' }, []), engine: true },
    { ...notation('notation-array-own-tostring', ['1d6', { toString: 1 }], []), engine: true },

    // Strings.
    notation('notation-empty', '', []),
    notation('notation-numeric-string', '6', []),
    notation('notation-d20', 'd20', draws(1, 4)),
    notation('notation-plus', '2d6+3', draws(2, 5)),
    notation('notation-minus', '3d8-2', draws(3, 6)),
    notation('notation-zero-count', '0d6', draws(1, 7)),
    notation('notation-zero-sides', '2d0', draws(2, 8)),
    notation('notation-one-side', '1d1', draws(1, 9)),
    notation('notation-negative-count', '-2d6', draws(2, 10)),
    notation('notation-negative-sides', '2d-6', []),
    notation('notation-plus-zero', '2d6+0', draws(2, 11)),
    notation('notation-minus-zero', '2d6-00', draws(2, 12)),
    notation('notation-fractional-count', '1.5d6', draws(5, 13)),
    notation('notation-fractional-sides', '2d6.5', draws(2, 14)),
    notation('notation-fractional-modifier', '2d6+1.5', draws(2, 15)),
    notation('notation-leading-zeros', '007d06+003', draws(7, 16)),
    notation('notation-groups', '2d6+1 d20 3d4-1', draws(6, 17)),
    notation('notation-modifier-takes-count', '2d6+3d4', draws(3, 18)),
    notation('notation-greedy-sides', 'd63d4', draws(2, 19)),
    notation('notation-chained', '1d2d3', draws(2, 20)),
    notation('notation-digits-before', '12x3d6', draws(3, 21)),
    notation('notation-double-d', 'dd6', draws(1, 22)),
    notation('notation-trailing-sign', '2d6+', draws(2, 23)),
    notation('notation-double-sign', '2d6+-1', draws(2, 24)),
    notation('notation-uppercase', '2D6', []),
    notation('notation-fullwidth-digits', '２d６', []),
    notation('notation-arabic-indic-digits', '١d٦', []),
    notation('notation-in-text', 'roll 2d6 for damage', draws(2, 25)),
    notation('notation-isolated-surrogates', '1d6\ud800 and \udc00d4', draws(2, 26)),
    notation('notation-many-groups', 'd2 '.repeat(40), draws(40, 27)),
    notation('notation-many-dice', '200d100', draws(200, 28)),
    notation('notation-tape-edges', '3d6', [0, nearOne, 0.5]),

    // Large and long numbers, as `parseInt` reads them.
    notation('notation-sides-above-safe', '1d9007199254740993', [0.75]),
    notation('notation-sides-21-digits', '2d123456789012345678901', draws(2, 29)),
    notation('notation-sides-1e21', '2d1000000000000000000000', [0.5, nearOne]),
    notation('notation-count-leading-zeros', `${zeros}3d6`, draws(3, 30)),
    notation('notation-sides-leading-zeros', `1d${zeros}6`, draws(1, 31)),
    notation('notation-infinite-sides', `2d${nines}`, [0, 0.5]),
    notation('notation-large-modifier', '1d6+99999999999999999999999', draws(1, 32)),
    notation('notation-infinite-modifiers', `1d6+${nines} 1d6-${nines}`, draws(2, 33)),

    // Names the client does not offer.
    { id: 'unknown-tool', op: 'callTool', name: 'rollDie', args: { notation: '1d6' }, tape: [] },
    { id: 'unknown-tool-case', op: 'callTool', name: 'RollDice', args: null, tape: [] },
    { id: 'unknown-tool-empty-name', op: 'callTool', name: '', tape: [] },

    // The name looked up across the selected entries.
    { id: 'route-roll', op: 'route', name: 'rollDice', args: { notation: '2d6+1' }, tape: draws(2, 34) },
    { id: 'route-unknown', op: 'route', name: 'flipCoin', args: {}, tape: [] },
]

writeFileSync(`${out}/dice.cases.json`, JSON.stringify({ schema: 1, cases }, null, 2) + '\n')
