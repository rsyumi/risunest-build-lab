// Writes the case files the built-in tool oracle (services-tools.oracle.test.ts) reads under
// tests/fixtures/rust-core/services/tools: the `internal:dice`, `internal:googlesearch` and `internal:graphmem` clients.
// The cases are deterministic and use synthetic values only.
//
// A dice case runs one client method: `connect` (`checkHandshake()`), `serverInfo` (the field), `listTools`, `close`, or
// `callTool` with `name` and `args` (no `args` key passes `undefined`). A `route` case calls the `callTool` of mcp.ts
// with a module that selects `internal:dice`, so the name is looked up the way a send looks it up. `tape` holds the
// values `Math.random` returns, in order, and the run must draw all of them and no more. `engine` marks a case whose
// thrown message is text of the JavaScript engine after its error name.
//
// A googlesearch or graphmem case runs `ops`, the same methods, in order on one client. `engine` on an op is the fixed
// prefix of the text it returns; the rest is text of the JavaScript engine. HTTP requests are answered from `replies` in
// order: a response (`status`, and `json`, `text` or `bytes`), a `TypeError` with the message `throws`, or a rejection
// with the string `rejects`.
//
// googlesearch: `db` holds the stored root settings and `answers` the texts `alertInput` resolves with, in order.
//
// graphmem: `variable` is the chat's script state value of `graphmem_graph` (no key: none), and `defaultVariables` and
// `templateDefaultVariables` the character's and the template's default variables. `ranks` answers the embedding search
// for a text with the entry names, the closest first, or with a failure: an `Error` with the message `throws`, or a
// rejection with the string `rejects`. `documents` is such a failure where the names are embedded. `settings` holds the
// root settings of a run that embeds the names with the app's own model instead. `converts` marks a case whose searched
// texts hold values that are not strings.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/services/tools')
mkdirSync(out, { recursive: true })

function write(name, cases) {
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, cases }, null, 2) + '\n')
}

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

write('dice', cases)

// internal:googlesearch

const STORED = { risunestGoogleSearchApiKey: 'synthetic-key', risunestGoogleSearchEngineId: 'synthetic-engine' }
const GOOGLE = 'https://customsearch.googleapis.com/customsearch/v1'
const connect = { op: 'connect' }
const close = { op: 'close' }
const web = (args, extra = {}) => ({ op: 'callTool', name: 'google_search', args, ...extra })
const image = (args, extra = {}) => ({ op: 'callTool', name: 'google_search_images', args, ...extra })
const json = (value, status = 200) => ({ status, json: value })
const webItem = n => ({
    kind: 'customsearch#result', title: `Result ${n}`, htmlTitle: `<b>Result</b> ${n}`, link: `https://pages.synthetic.test/${n}`,
    displayLink: 'pages.synthetic.test', snippet: `Snippet ${n}.`,
})
const imageItem = n => ({
    title: `Image ${n}`, link: `https://images.synthetic.test/${n}.png`, displayLink: 'images.synthetic.test', snippet: `Image snippet ${n}.`,
    mime: 'image/png',
    image: {
        contextLink: `https://pages.synthetic.test/gallery/${n}`, height: 480 + n, width: 640 + n, byteSize: 1000 * n,
        thumbnailLink: `https://thumbs.synthetic.test/${n}.jpg`, thumbnailHeight: 96, thumbnailWidth: 128,
    },
})
const searchInformation = { searchTime: 0.25, formattedSearchTime: '0.25', totalResults: '1230', formattedTotalResults: '1,230' }
const page = (count, item = webItem) => ({ kind: 'customsearch#search', searchInformation, items: Array.from({ length: count }, (_, index) => item(index + 1)) })
const none = json({ kind: 'customsearch#search', searchInformation: { ...searchInformation, totalResults: '0' } })

// A stored handshake, then one web search.
const search = (id, args, replies, extra = {}) => ({ id, db: STORED, replies, ops: [connect, web(args, extra)] })
const searchImages = (id, args, replies, extra = {}) => ({ id, db: STORED, replies, ops: [connect, image(args, extra)] })

const google = [
    { id: 'server-info', ops: [{ op: 'serverInfo' }] },
    { id: 'list', ops: [{ op: 'listTools' }] },

    // The handshake.
    { id: 'handshake-stored', db: STORED, replies: [json(page(2))], ops: [connect, web({ query: 'cats' })] },
    { id: 'handshake-stored-untrimmed', db: { risunestGoogleSearchApiKey: '  padded-key  ', risunestGoogleSearchEngineId: '\tpadded-engine ' }, replies: [none], ops: [connect, web({ query: 'dogs' })] },
    { id: 'handshake-prompted', answers: ['  typed-key  ', '\ttyped-engine\n', GOOGLE], replies: [json(page(1))], ops: [connect, web({ query: 'birds' })] },
    { id: 'handshake-key-only-stored', db: { risunestGoogleSearchApiKey: 'only-key' }, answers: ['new-key', 'new-engine', GOOGLE], ops: [connect] },
    { id: 'handshake-engine-only-stored', db: { risunestGoogleSearchEngineId: 'only-engine' }, answers: ['new-key', 'new-engine', GOOGLE], ops: [connect] },
    { id: 'handshake-empty-stored', db: { risunestGoogleSearchApiKey: '', risunestGoogleSearchEngineId: '' }, answers: ['new-key', 'new-engine', GOOGLE], ops: [connect] },
    { id: 'handshake-empty-key-answer', answers: [''], ops: [connect, web({ query: 'cats' })] },
    { id: 'handshake-blank-key-answer', answers: [' \t\n　'], ops: [connect] },
    { id: 'handshake-empty-engine-answer', answers: ['typed-key', ''], ops: [connect, web({ query: 'cats' })] },
    { id: 'handshake-blank-engine-answer', db: { risunestGoogleSearchApiKey: 'only-key' }, answers: ['typed-key', '  '], ops: [connect] },
    { id: 'handshake-again-after-failure', answers: ['', ' second-key ', ' second-engine ', GOOGLE], replies: [json(page(1))], ops: [connect, connect, web({ query: 'cats' })] },
    { id: 'handshake-twice', db: STORED, ops: [connect, connect] },
    { id: 'close-clears-credentials', db: STORED, ops: [connect, close, web({ query: 'cats' })] },
    { id: 'close-then-handshake', answers: ['typed-key', 'typed-engine', GOOGLE], replies: [json(page(1))], ops: [connect, close, connect, web({ query: 'cats' })] },

    // The address of the search API.
    ...[
        ['base-stored', 'http://127.0.0.1:8080/customsearch/v1'],
        ['base-stored-untrimmed', ' \thttps://search.synthetic.test/v1\n'],
        ['base-stored-default', GOOGLE],
        ['base-stored-upper-case-scheme', 'HTTPS://Search.synthetic.test/v1'],
        ['base-stored-with-query', 'https://search.synthetic.test/v1?tenant=a b'],
        ['base-stored-without-path', 'https://search.synthetic.test'],
        ['base-stored-empty', ''],
        ['base-stored-blank', ' \t'],
        ['base-stored-null', null],
        // A refused address leaves the client with the stored pair and Google's address.
        ['base-stored-other-scheme', 'ftp://search.synthetic.test/v1'],
        ['base-stored-without-scheme', 'search.synthetic.test/v1'],
        ['base-stored-one-slash', 'https:/search.synthetic.test/v1'],
        ['base-stored-number', 7],
    ].map(([id, base]) => ({
        id, db: { ...STORED, risunestGoogleSearchBaseUrl: base }, replies: [json(page(1)), json(page(1, imageItem))],
        ops: [connect, web({ query: 'cats' }), image({ query: 'cats' })],
    })),
    { id: 'base-stored-without-key', db: { risunestGoogleSearchEngineId: 'only-engine', risunestGoogleSearchBaseUrl: 'https://search.synthetic.test/old' }, answers: ['new-key', 'new-engine', GOOGLE], ops: [connect] },
    { id: 'base-typed', answers: ['typed-key', 'typed-engine', '  http://127.0.0.1:8080/customsearch/v1 '], replies: [none], ops: [connect, web({ query: 'cats' })] },
    { id: 'base-typed-blank', answers: ['typed-key', 'typed-engine', '  '], replies: [none], ops: [connect, web({ query: 'cats' })] },
    { id: 'base-typed-empty', answers: ['typed-key', 'typed-engine', ''], ops: [connect] },
    { id: 'base-typed-other-scheme', answers: ['typed-key', 'typed-engine', 'javascript:alert(1)'], ops: [connect, web({ query: 'cats' })] },
    { id: 'base-typed-again-after-refusal', answers: ['typed-key', 'typed-engine', 'localhost:8080', ' next-key ', ' next-engine ', 'http://localhost:8080/v1'], replies: [none], ops: [connect, connect, web({ query: 'cats' })] },
    { id: 'base-stored-then-close', db: { ...STORED, risunestGoogleSearchBaseUrl: 'https://search.synthetic.test/v1' }, replies: [none], ops: [connect, close, web({ query: 'cats' }), connect, web({ query: 'cats' })] },

    { id: 'call-before-handshake', db: STORED, ops: [web({ query: 'cats' }), image({ query: 'cats' })] },
    { id: 'unknown-tool', db: STORED, ops: [connect, { op: 'callTool', name: 'google_maps', args: { query: 'cats' } }] },
    { id: 'unknown-tool-empty-name', ops: [{ op: 'callTool', name: '' }] },

    // The forms of the arguments object and of `query`.
    { id: 'args-undefined', db: STORED, ops: [connect, { op: 'callTool', name: 'google_search', engine: 'Error: ' }] },
    search('args-null', null, [], { engine: 'Error: ' }),
    search('args-string', 'cats', []),
    search('args-number', 5, []),
    search('args-array', ['cats'], []),
    search('args-empty-object', {}, []),
    search('query-empty', { query: '' }, []),
    search('query-blank', { query: ' \t\n ' }, []),
    search('query-null', { query: null }, []),
    search('query-zero', { query: 0 }, []),
    search('query-false', { query: false }, []),
    search('query-number', { query: 7 }, [], { engine: 'Error: ' }),
    search('query-array', { query: ['cats'] }, [], { engine: 'Error: ' }),
    search('query-object-with-trim', { query: { trim: 'x' } }, [], { engine: 'Error: ' }),
    search('query-untrimmed', { query: '  big cats  ' }, [none]),
    search('query-encoding', { query: "a&b=c+d ~*-._ '!()\"<> café 😀 /?#%" }, [none]),
    search('query-isolated-surrogate', { query: 'x\ud800y\udc00' }, [none]),

    // `num` and `start`, which are written with `.toString()`.
    search('num-number', { query: 'cats', num: 5 }, [none]),
    search('num-string', { query: 'cats', num: '7' }, [none]),
    search('num-fraction', { query: 'cats', num: 1.5 }, [none]),
    search('num-large', { query: 'cats', num: 1e21 }, [none]),
    search('num-true', { query: 'cats', num: true }, [none]),
    search('num-array', { query: 'cats', num: [1, [2, null]] }, [none]),
    search('num-object', { query: 'cats', num: {} }, [none]),
    search('num-null', { query: 'cats', num: null }, [], { engine: 'Search failed: ' }),
    search('num-own-tostring', { query: 'cats', num: { toString: 'x' } }, [], { engine: 'Search failed: ' }),
    search('num-array-own-tostring', { query: 'cats', num: [{ toString: 1 }] }, [], { engine: 'Search failed: ' }),
    search('start-number', { query: 'cats', start: 3 }, [json(page(2))]),
    search('start-zero', { query: 'cats', start: 0 }, [json(page(2))]),
    search('start-string', { query: 'cats', start: '3' }, [json(page(2))]),
    search('start-true', { query: 'cats', start: true }, [json(page(2))]),
    search('start-array', { query: 'cats', start: [2] }, [json(page(2))]),
    search('start-object', { query: 'cats', start: {} }, [json(page(1))]),
    search('start-null', { query: 'cats', start: null }, [], { engine: 'Search failed: ' }),

    // `safe` and the optional parameters, written as `String` writes them.
    search('safe-off', { query: 'cats', safe: 'off' }, [none]),
    search('safe-null', { query: 'cats', safe: null }, [none]),
    search('safe-zero', { query: 'cats', safe: 0 }, [none]),
    search('safe-own-tostring', { query: 'cats', safe: { toString: 'x' } }, [], { engine: 'Search failed: ' }),
    search('optional-all', { language: 'ko', fileType: 'pdf', query: 'cats', siteSearch: 'pages.synthetic.test', dateRestrict: 'd7' }, [none]),
    search('optional-falsy', { query: 'cats', dateRestrict: '', siteSearch: 0, fileType: null, language: false }, [none]),
    search('optional-values', { query: 'cats', dateRestrict: 5, siteSearch: ['a', 'b'], fileType: true, language: {} }, [none]),
    search('optional-own-tostring', { query: 'cats', fileType: { toString: 'x' } }, [], { engine: 'Search failed: ' }),

    // Responses.
    search('results-two', { query: 'cats' }, [json(page(2))]),
    search('results-ten', { query: 'cats', num: 10 }, [json(page(10))]),
    search('results-fallbacks', { query: 'cats' }, [json({ items: [{ link: 'https://pages.synthetic.test/a' }, { title: '', snippet: '', link: 'b', displayLink: 'd' }, { title: 0, snippet: null, displayLink: 7 }] })]),
    search('results-item-primitives', { query: 'cats' }, [json({ items: ['text', 5, true, [1], {}] })]),
    search('results-item-null', { query: 'cats' }, [json({ items: [webItem(1), null] })], { engine: 'Search failed: ' }),
    search('results-values-copied', { query: 'cats' }, [json({ items: [{ title: { nested: [1, 'two', null] }, link: ['x'], snippet: 'café 😀 \ud800', displayLink: 1.5e300 }] })]),
    search('results-empty-items', { query: 'cats' }, [json({ items: [] })]),
    search('results-no-items', { query: 'cats' }, [none]),
    search('results-items-null', { query: 'cats' }, [json({ items: null })]),
    search('results-items-length-zero', { query: 'cats' }, [json({ items: { length: 0 } })]),
    search('results-items-string', { query: 'cats' }, [json({ items: 'abc' })], { engine: 'Search failed: ' }),
    search('results-items-object', { query: 'cats' }, [json({ items: { a: 1 } })], { engine: 'Search failed: ' }),
    search('results-items-number', { query: 'cats' }, [json({ items: 5 })], { engine: 'Search failed: ' }),
    search('results-data-null', { query: 'cats' }, [{ status: 200, text: 'null' }], { engine: 'Search failed: ' }),
    search('results-data-string', { query: 'cats' }, [{ status: 200, text: '"text"' }]),
    search('results-data-array', { query: 'cats' }, [{ status: 200, text: '[1]' }]),
    search('results-not-json', { query: 'cats' }, [{ status: 200, text: '<html>busy</html>' }], { engine: 'Search failed: ' }),
    search('results-empty-body', { query: 'cats' }, [{ status: 200, text: '' }], { engine: 'Search failed: ' }),
    search('results-bom', { query: 'cats' }, [{ status: 200, bytes: [0xef, 0xbb, 0xbf, ...new TextEncoder().encode(JSON.stringify(page(1)))] }]),
    search('results-search-information-falsy', { query: 'cats' }, [json({ searchInformation: { totalResults: 0, searchTime: '' }, items: [webItem(1)] })]),
    search('results-search-information-values', { query: 'cats' }, [json({ searchInformation: { totalResults: '0', searchTime: [0.5] }, items: [webItem(1)] })]),
    search('results-search-information-string', { query: 'cats' }, [json({ searchInformation: 'none', items: [webItem(1)] })]),
    search('results-search-information-null', { query: 'cats' }, [json({ searchInformation: null, items: [webItem(1)] })]),
    search('results-status-201', { query: 'cats' }, [json(page(1), 201)]),
    search('api-error-text', { query: 'cats' }, [{ status: 403, text: 'Forbidden: the key is not valid.' }]),
    search('api-error-json', { query: 'cats' }, [json({ error: { code: 429, message: 'Quota exceeded.' } }, 429)]),
    search('api-error-bytes', { query: 'cats' }, [{ status: 500, bytes: [0xef, 0xbb, 0xbf, 0x61, 0xff, 0x62, 0xe2, 0x82] }]),
    search('api-error-empty', { query: 'cats' }, [{ status: 404, text: '' }]),
    search('api-error-300', { query: 'cats' }, [{ status: 300, text: 'Choices' }]),
    search('transport-error', { query: 'cats' }, [{ throws: 'fetch failed' }]),
    search('transport-error-empty-message', { query: 'cats' }, [{ throws: '' }]),
    search('transport-rejection', { query: 'cats' }, [{ rejects: 'error sending request for url' }]),
    search('transport-rejection-error-like', { query: 'cats' }, [{ rejects: 'error: connection refused' }]),

    // Image search.
    searchImages('image-results', { query: 'sunset', num: 2, imageSize: 'large', imageType: 'photo', imageColorType: 'color', safe: 'off' }, [json(page(2, imageItem))]),
    searchImages('image-defaults', { query: 'moon' }, [json(page(1, imageItem))]),
    searchImages('image-optional-falsy', { query: 'moon', imageSize: '', imageType: null, imageColorType: 0 }, [none]),
    searchImages('image-optional-values', { query: 'moon', imageSize: 5, imageType: ['a'], imageColorType: true, start: '2' }, [json(page(2, imageItem))]),
    searchImages('image-fields-missing', { query: 'moon' }, [json({ items: [{ title: 't' }, { image: null }, { image: 'x' }, { image: { width: 0, byteSize: null } }, 'text'] })]),
    searchImages('image-no-results', { query: '  moon  ' }, [none]),
    searchImages('image-api-error', { query: 'moon' }, [{ status: 500, text: 'Backend error' }]),
    searchImages('image-transport-error', { query: 'moon' }, [{ throws: 'fetch failed' }]),
    searchImages('image-transport-rejection', { query: 'moon' }, [{ rejects: 'error sending request for url' }]),
    searchImages('image-item-null', { query: 'moon' }, [json({ items: [null] })], { engine: 'Image search failed: ' }),
    searchImages('image-num-null', { query: 'moon', num: null }, [], { engine: 'Image search failed: ' }),
    searchImages('image-query-empty', { query: '' }, []),
    searchImages('image-args-null', null, [], { engine: 'Error: ' }),
]

write('googlesearch', google)

// internal:graphmem

const entries = names => names.map((name, index) => ({ name, summary: `Summary of ${name}.`, connections: index === 0 ? [] : [names[index - 1]] }))
const graph = names => JSON.stringify(entries(names))
const numbered = count => Array.from({ length: count }, (_, index) => `Entry ${String(index + 1).padStart(3, '0')}`)
const writeMemory = (args, extra = {}) => ({ op: 'callTool', name: 'writeMemory', args, ...extra })
const readMemory = (args, extra = {}) => ({ op: 'callTool', name: 'readMemory', args, ...extra })
const PAIR = graph(['Alice', 'Bob'])
const defaults = value => `mood=calm\ngraphmem_graph=${value}\nother=1`

// Eight entries, each connected to the one before it.
const CHAIN_NAMES = Array.from({ length: 8 }, (_, index) => `Entry ${index + 1}`)
const CHAIN = graph(CHAIN_NAMES)
const reversed = [...CHAIN_NAMES].reverse()

// A read over the chain with two query terms and `search_depth` set to `depth`.
const depth = (id, value, extra = {}) => ({
    id, variable: CHAIN, ranks: { 'Entry 8': reversed, Carol: ['Entry 5', ...CHAIN_NAMES.filter(name => name !== 'Entry 5')] },
    ops: [readMemory({ query: ['Entry 8', 'Carol'], search_depth: value }, extra)],
})

// One entry that connects to `count` others.
const fan = count => {
    const names = Array.from({ length: count }, (_, index) => `Leaf ${index + 1}`)
    return JSON.stringify([{ name: 'Hub', summary: 'The centre.', connections: names }, ...entries(names).map(entry => ({ ...entry, connections: ['Hub', 'Far'] })), { name: 'Far', summary: 'Two steps away.', connections: [] }])
}

const graphmem = [
    { id: 'server-info', ops: [{ op: 'serverInfo' }] },
    { id: 'list', ops: [{ op: 'listTools' }] },
    { id: 'handshake', ops: [{ op: 'connect' }] },
    { id: 'close', ops: [close] },
    { id: 'unknown-tool', variable: PAIR, ops: [{ op: 'callTool', name: 'deleteMemory', args: { name: 'Alice' } }] },
    { id: 'unknown-tool-empty-name', ops: [{ op: 'callTool', name: '' }] },

    // writeMemory.
    { id: 'write-first', ops: [writeMemory({ name: 'Alice', summary: 'A friend from school.', connections: ['Bob'] })] },
    { id: 'write-append', variable: PAIR, ops: [writeMemory({ name: 'Carol', summary: 'A neighbour.', connections: ['Alice', 'Bob'] })] },
    { id: 'write-default-connections', variable: PAIR, ops: [writeMemory({ summary: 'No connections given.', name: 'Dana' })] },
    { id: 'write-null-connections', ops: [writeMemory({ name: 'Dana', summary: 's', connections: null })] },
    { id: 'write-missing-name', ops: [writeMemory({ summary: 'Unnamed.' })] },
    { id: 'write-extra-keys', ops: [writeMemory({ extra: 1, name: 'Eve', summary: 's', connections: [], nested: { name: 'x' } })] },
    { id: 'write-args-undefined', variable: PAIR, ops: [{ op: 'callTool', name: 'writeMemory', engine: 'Error: ' }] },
    { id: 'write-args-null', variable: PAIR, ops: [writeMemory(null, { engine: 'Error: ' })] },
    { id: 'write-args-string', ops: [writeMemory('Alice')] },
    { id: 'write-args-array', ops: [writeMemory(['Alice'])] },
    { id: 'write-name-number', ops: [writeMemory({ name: 42, summary: 's' })] },
    { id: 'write-name-boolean', ops: [writeMemory({ name: true, summary: 's' })] },
    { id: 'write-name-null', ops: [writeMemory({ name: null, summary: 's' })] },
    { id: 'write-name-object', ops: [writeMemory({ name: { first: 'A' }, summary: 's' })] },
    { id: 'write-name-array', ops: [writeMemory({ name: ['A', ['B', null]], summary: 's' })] },
    { id: 'write-name-own-tostring', ops: [writeMemory({ name: { toString: 'x' }, summary: 's' }, { engine: 'Error: ' })] },
    { id: 'write-isolated-surrogate', ops: [writeMemory({ name: 'Ann 😀', summary: 'x\ud800y' })] },
    { id: 'write-variable-object', variable: '{"name":"Alice"}', ops: [writeMemory({ name: 'Bob', summary: 's' })] },
    { id: 'write-variable-invalid', variable: 'not json', ops: [writeMemory({ name: 'Bob', summary: 's' })] },
    { id: 'write-variable-empty', variable: '', ops: [writeMemory({ name: 'Bob', summary: 's' })] },
    { id: 'write-variable-renormalized', variable: ' [ {"name":"a","n":1.50,"e":1E2,"z":-0,"u":"\\u0041","s":"\\ud800"}, 7, null ] ', ops: [writeMemory({ name: 'b', summary: 's' })] },
    { id: 'write-variable-duplicate-keys', variable: '[{"name":"a","summary":"x","name":"b"}]', ops: [writeMemory({ name: 'c', summary: 's' })] },
    { id: 'write-variable-key-order', variable: '[{"b":1,"2":2,"1":3,"__proto__":4}]', ops: [writeMemory({ name: 'c', summary: 's' })] },
    { id: 'write-default-character', defaultVariables: defaults(graph(['Seed'])), ops: [writeMemory({ name: 'Next', summary: 's' })] },
    { id: 'write-default-template', templateDefaultVariables: defaults(graph(['Template'])), ops: [writeMemory({ name: 'Next', summary: 's' })] },
    { id: 'write-default-both', defaultVariables: defaults(graph(['Seed'])), templateDefaultVariables: defaults(graph(['Template'])), ops: [writeMemory({ name: 'Next', summary: 's' })] },
    { id: 'write-variable-over-default', variable: graph(['Stored']), defaultVariables: defaults(graph(['Seed'])), ops: [writeMemory({ name: 'Next', summary: 's' })] },
    { id: 'write-variable-null', variable: null, templateDefaultVariables: defaults(graph(['Template'])), ops: [writeMemory({ name: 'Next', summary: 's' })] },
    { id: 'write-twice-then-read', ranks: { A: ['A', 'B'] }, ops: [writeMemory({ name: 'A', summary: 'first' }), writeMemory({ name: 'B', summary: 'second', connections: ['A'] }), readMemory({ query: ['A'] })] },

    // readMemory: the arguments, the stored graph, and the order of the checks.
    { id: 'read-args-undefined', variable: PAIR, ops: [{ op: 'callTool', name: 'readMemory', engine: 'Error: ' }] },
    { id: 'read-args-null', variable: PAIR, ops: [readMemory(null, { engine: 'Error: ' })] },
    { id: 'read-args-string', variable: PAIR, ops: [readMemory('Alice')] },
    { id: 'read-query-missing', variable: PAIR, ops: [readMemory({})] },
    { id: 'read-query-string', variable: PAIR, ops: [readMemory({ query: 'Alice' })] },
    { id: 'read-query-empty', variable: PAIR, ops: [readMemory({ query: [] })] },
    { id: 'read-query-object', variable: PAIR, ops: [readMemory({ query: { 0: 'Alice', length: 1 } })] },
    { id: 'read-query-null', ops: [readMemory({ query: null })] },
    { id: 'read-no-variable', ops: [readMemory({ query: ['Alice'] })] },
    { id: 'read-variable-empty-array', variable: '[]', ops: [readMemory({ query: ['Alice'] })] },
    { id: 'read-variable-object', variable: '{"0":{"name":"Alice"},"length":1}', ops: [readMemory({ query: ['Alice'] })] },
    { id: 'read-variable-invalid', variable: '[{"name":', ops: [readMemory({ query: ['Alice'] })] },
    { id: 'read-variable-null-entry', variable: '[{"name":"Alice"},null]', ops: [readMemory({ query: ['Alice'] }, { engine: 'Error: ' })] },

    // readMemory: the closest names of each term, and the entries their connections name.
    { id: 'read-closest-three', variable: graph(['Alice', 'Bob', 'Carol', 'Dana', 'Eve']), ranks: { Alice: ['Alice', 'Dana', 'Bob', 'Carol', 'Eve'], Eve: ['Eve', 'Alice', 'Bob', 'Carol', 'Dana'] }, ops: [readMemory({ query: ['Alice', 'Eve'], search_depth: 1 })] },
    { id: 'read-default-character', defaultVariables: defaults(graph(['Seed', 'Sprout'])), ranks: { Seed: ['Seed', 'Sprout'] }, ops: [readMemory({ query: ['Seed'] })] },
    { id: 'read-default-template', templateDefaultVariables: defaults(graph(['Template'])), ranks: { Template: ['Template'] }, ops: [readMemory({ query: ['Template'] })] },
    { id: 'read-query-terms-unicode', variable: PAIR, ranks: { 'café': ['Bob', 'Alice'], '😀': ['Alice', 'Bob'], 'x\ud800': ['Bob', 'Alice'] }, ops: [readMemory({ query: ['café', '😀', 'x\ud800'] })] },
    { id: 'read-repeated-term', variable: CHAIN, ranks: { again: reversed }, ops: [readMemory({ query: ['again', 'again'] })] },
    { id: 'read-same-names', variable: JSON.stringify([{ name: 'Alice', summary: 'first', connections: ['Bob'] }, { name: 'Alice', summary: 'second', connections: [] }, { name: 'Bob', summary: 'x' }, { name: 'Bob', summary: 'y' }]), ranks: { Alice: ['Alice'] }, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'read-connection-by-search', variable: JSON.stringify([{ name: 'Alice', summary: 's', connections: ['Bobby', 'the mayor', 'Bobby'] }, { name: 'Bob', summary: 's', connections: ['the mayor'] }, { name: 'Dana', summary: 's' }]), ranks: { Alice: ['Alice'], Bobby: ['Bob', 'Alice'], 'the mayor': ['Dana'] }, ops: [readMemory({ query: ['Alice', 'the mayor'], search_depth: 3 })] },
    { id: 'read-connection-cycle', variable: JSON.stringify([{ name: 'A', summary: 's', connections: ['B', 'A'] }, { name: 'B', summary: 's', connections: ['A'] }]), ranks: { A: ['A'] }, ops: [readMemory({ query: ['A'], search_depth: 1000 })] },
    { id: 'read-connections-not-arrays', variable: JSON.stringify([{ name: 'A', connections: 'B' }, { name: 'B', connections: null }, { name: 'C', connections: [['D'], 'D'] }, { name: 'D' }, { name: 'E', connections: 4 }]), converts: true, ranks: { A: ['A', 'C', 'E'], D: ['B'], 4: ['B'] }, ops: [readMemory({ query: ['A'] })] },
    { id: 'read-thirty-entries', variable: fan(40), ranks: { Hub: ['Hub'] }, ops: [readMemory({ query: ['Hub'], search_depth: 3 })] },
    { id: 'read-below-thirty-entries', variable: fan(28), ranks: { Hub: ['Hub'] }, ops: [readMemory({ query: ['Hub'], search_depth: 3 })] },
    { id: 'read-thirty-of-the-second-level', variable: fan(35), ranks: { Hub: ['Hub', 'Leaf 35', 'Far'] }, ops: [readMemory({ query: ['Hub'], search_depth: 3 })] },

    // `search_depth`, compared with `>` and `>=`.
    depth('depth-default', undefined),
    depth('depth-zero', 0),
    depth('depth-negative', -1),
    depth('depth-one', 1),
    depth('depth-half', 0.5),
    depth('depth-one-half', 1.5),
    depth('depth-three', 3),
    depth('depth-thousand', 1000),
    depth('depth-string', '2'),
    depth('depth-string-zero', '0'),
    depth('depth-string-padded', ' 3 '),
    depth('depth-string-hex', '0x10'),
    depth('depth-string-text', 'deep'),
    depth('depth-string-empty', ''),
    depth('depth-null', null),
    depth('depth-true', true),
    depth('depth-false', false),
    depth('depth-empty-array', []),
    depth('depth-array', [3]),
    depth('depth-array-two', [1, 2]),
    depth('depth-object', {}),
    depth('depth-object-value-of', { valueOf: 2 }),
    depth('depth-own-tostring', { toString: 'x' }, { engine: 'Error: ' }),

    // Search failures.
    { id: 'fail-documents', variable: PAIR, documents: { throws: 'Custom model requires a Custom Server URL' }, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-documents-rejection', variable: PAIR, documents: { rejects: '{"error":"synthetic"}' }, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-search', variable: PAIR, ranks: { Alice: { throws: 'synthetic model failure' } }, ops: [readMemory({ query: ['Alice', 'Bob'] })] },
    { id: 'fail-second-search', variable: PAIR, ranks: { Alice: ['Alice', 'Bob'], Carol: { rejects: 'busy' } }, ops: [readMemory({ query: ['Alice', 'Carol'] })] },
    { id: 'fail-connection-search', variable: JSON.stringify([{ name: 'A', connections: ['Nobody'] }]), ranks: { A: ['A'], Nobody: { throws: 'synthetic model failure' } }, ops: [readMemory({ query: ['A'] })] },
    { id: 'fail-unknown-model', variable: PAIR, settings: { hypaModel: 'synthetic-unknown' }, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-custom-no-url', variable: PAIR, settings: { hypaModel: 'custom', hypaCustomSettings: { url: '', key: '', model: '' } }, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-status', variable: PAIR, settings: { hypaModel: 'custom', hypaCustomSettings: { url: 'https://embeddings.synthetic.test/v1', key: '', model: 'synthetic-graph' } }, replies: [{ status: 400, json: { error: 'synthetic' } }], ops: [readMemory({ query: ['Alice'] })] },

    // Searched texts that are not strings.
    { id: 'read-query-terms-not-strings', converts: true, variable: PAIR, ranks: { 7: ['Alice', 'Bob'], null: ['Bob', 'Alice'], true: ['Alice', 'Bob'], x: ['Bob', 'Alice'] }, ops: [readMemory({ query: [7, null, true, 'x'], search_depth: 1 })] },
    { id: 'read-names-not-strings', converts: true, ranks: { ok: ['ok', 42] }, ops: [writeMemory({ summary: 'No name.' }), writeMemory({ name: 42, summary: 'A number.', connections: ['ok'] }), writeMemory({ name: 'ok', summary: 'Text.' }), readMemory({ query: ['ok'] })] },
    { id: 'read-entries-not-objects', converts: true, variable: '[7,"s",true,[1],{"name":5},{"name":"Bob","connections":[5,"5"]}]', ranks: { Bob: ['Bob'], 5: ['Bob'] }, ops: [readMemory({ query: ['Bob'] })] },
]

write('graphmem', graphmem)
