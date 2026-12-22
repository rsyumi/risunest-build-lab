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
// graphmem: `settings` holds the embedding settings of the database root, `variable` the chat's script state value of
// `graphmem_graph` (no key: none), and `defaultVariables` and `templateDefaultVariables` the character's and the
// template's default variables. The `MiniLM` model answers from `replies` too: `vectors` embeddings, an `Error` with the
// message `throws`, or a rejection with the string `rejects`. `converts` marks a case whose embedding input holds values
// that are not strings.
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
    { id: 'handshake-prompted', answers: ['  typed-key  ', '\ttyped-engine\n'], replies: [json(page(1))], ops: [connect, web({ query: 'birds' })] },
    { id: 'handshake-key-only-stored', db: { risunestGoogleSearchApiKey: 'only-key' }, answers: ['new-key', 'new-engine'], ops: [connect] },
    { id: 'handshake-engine-only-stored', db: { risunestGoogleSearchEngineId: 'only-engine' }, answers: ['new-key', 'new-engine'], ops: [connect] },
    { id: 'handshake-empty-stored', db: { risunestGoogleSearchApiKey: '', risunestGoogleSearchEngineId: '' }, answers: ['new-key', 'new-engine'], ops: [connect] },
    { id: 'handshake-empty-key-answer', answers: [''], ops: [connect, web({ query: 'cats' })] },
    { id: 'handshake-blank-key-answer', answers: [' \t\n　'], ops: [connect] },
    { id: 'handshake-empty-engine-answer', answers: ['typed-key', ''], ops: [connect, web({ query: 'cats' })] },
    { id: 'handshake-blank-engine-answer', db: { risunestGoogleSearchApiKey: 'only-key' }, answers: ['typed-key', '  '], ops: [connect] },
    { id: 'handshake-again-after-failure', answers: ['', ' second-key ', ' second-engine '], replies: [json(page(1))], ops: [connect, connect, web({ query: 'cats' })] },
    { id: 'handshake-twice', db: STORED, ops: [connect, connect] },
    { id: 'close-clears-credentials', db: STORED, ops: [connect, close, web({ query: 'cats' })] },
    { id: 'close-then-handshake', answers: ['typed-key', 'typed-engine'], replies: [json(page(1))], ops: [connect, close, connect, web({ query: 'cats' })] },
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

const CUSTOM = { hypaModel: 'custom', hypaCustomSettings: { url: 'https://embeddings.synthetic.test/v1', key: 'synthetic-embedding-key', model: 'synthetic-embedding-model' } }
const OPENAI = { hypaModel: 'openai3small', supaMemoryKey: 'synthetic-openai-key' }
const MINILM = { hypaModel: 'MiniLM' }
const UNKNOWN_MODEL = { hypaModel: 'synthetic-unknown' }
const NO_URL = { hypaModel: 'custom', hypaCustomSettings: { url: '', key: '', model: '' } }

// An embeddings response with `count` vectors, and the local model's answer with `count` vectors.
const wire = count => json({ object: 'list', data: Array.from({ length: count }, (_, index) => ({ object: 'embedding', index, embedding: [0.25, -0.5, index / 8] })) })
const local = count => ({ vectors: count })
// The answers to the document batches of `count` names, 50 to a batch.
const batches = (count, reply) => Array.from({ length: Math.ceil(count / 50) }, (_, index) => reply(Math.min(50, count - index * 50)))

const entries = names => names.map((name, index) => ({ name, summary: `Summary of ${name}.`, connections: index === 0 ? [] : [names[index - 1]] }))
const graph = names => JSON.stringify(entries(names))
const numbered = count => Array.from({ length: count }, (_, index) => `Entry ${String(index + 1).padStart(3, '0')}`)
const writeMemory = (args, extra = {}) => ({ op: 'callTool', name: 'writeMemory', args, ...extra })
const readMemory = (args, extra = {}) => ({ op: 'callTool', name: 'readMemory', args, ...extra })
const PAIR = graph(['Alice', 'Bob'])
const defaults = value => `mood=calm\ngraphmem_graph=${value}\nother=1`

// A read over the two entries of PAIR with two query terms and `search_depth` set to `depth`; `sends` is whether a query
// embedding follows the document batch.
const depth = (id, value, sends, extra = {}) => ({
    id, settings: CUSTOM, variable: PAIR, replies: [wire(2), ...(sends ? [wire(1), wire(1)] : [])],
    ops: [readMemory({ query: ['Alice', 'Carol'], search_depth: value }, extra)],
})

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
    { id: 'write-twice-then-read', settings: MINILM, replies: [local(2), local(1)], ops: [writeMemory({ name: 'A', summary: 'first' }), writeMemory({ name: 'B', summary: 'second', connections: ['A'] }), readMemory({ query: ['A'] })] },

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
    { id: 'read-variable-null-entry', settings: CUSTOM, variable: '[{"name":"Alice"},null]', ops: [readMemory({ query: ['Alice'] }, { engine: 'Error: ' })] },

    // readMemory with each embedding model.
    { id: 'read-custom', settings: CUSTOM, variable: graph(['Alice', 'Bob', 'Carol']), replies: [wire(3), wire(1), wire(1)], ops: [readMemory({ query: ['Alice', 'Bob'] })] },
    { id: 'read-openai3small', settings: OPENAI, variable: graph(['Alice', 'Bob', 'Carol']), replies: [wire(3), wire(1), wire(1)], ops: [readMemory({ query: ['Alice', 'Bob'] })] },
    { id: 'read-minilm', settings: MINILM, variable: graph(['Alice', 'Bob', 'Carol']), replies: [local(3), local(1), local(1)], ops: [readMemory({ query: ['Alice', 'Bob'] })] },
    { id: 'read-custom-embeddings-url', settings: { ...CUSTOM, hypaCustomSettings: { url: ' https://embeddings.synthetic.test/v1/embeddings ', key: '', model: ' ' } }, variable: PAIR, replies: [wire(2), wire(1)], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'read-default-character', settings: MINILM, defaultVariables: defaults(graph(['Seed', 'Sprout'])), replies: [local(2), local(1)], ops: [readMemory({ query: ['Seed'] })] },
    { id: 'read-default-template', settings: MINILM, templateDefaultVariables: defaults(graph(['Template'])), replies: [local(1), local(1)], ops: [readMemory({ query: ['Template'] })] },
    { id: 'read-query-terms-unicode', settings: CUSTOM, variable: PAIR, replies: [wire(2), wire(1), wire(1), wire(1)], ops: [readMemory({ query: ['café', '😀', 'x\ud800'] })] },

    // More than one batch of 50 names.
    { id: 'read-50-names', settings: CUSTOM, variable: graph(numbered(50)), replies: [...batches(50, wire), wire(1)], ops: [readMemory({ query: ['Entry 001'] })] },
    { id: 'read-51-names', settings: MINILM, variable: graph(numbered(51)), replies: [...batches(51, local), local(1)], ops: [readMemory({ query: ['Entry 051'] })] },
    { id: 'read-120-names', settings: OPENAI, variable: graph(numbered(120)), replies: [...batches(120, wire), wire(1), wire(1)], ops: [readMemory({ query: ['Entry 001', 'Entry 120'] })] },

    // `search_depth`, compared with `<` from 0.
    depth('depth-zero', 0, false),
    depth('depth-negative', -1, false),
    depth('depth-one', 1, true),
    depth('depth-half', 0.5, true),
    depth('depth-three', 3, true),
    depth('depth-thousand', 1000, true),
    depth('depth-string', '2', true),
    depth('depth-string-zero', '0', false),
    depth('depth-string-padded', ' 3 ', true),
    depth('depth-string-hex', '0x10', true),
    depth('depth-string-text', 'deep', false),
    depth('depth-string-empty', '', false),
    depth('depth-null', null, false),
    depth('depth-true', true, true),
    depth('depth-false', false, false),
    depth('depth-empty-array', [], false),
    depth('depth-array', [3], true),
    depth('depth-array-two', [1, 2], false),
    depth('depth-object', {}, false),
    depth('depth-object-value-of', { valueOf: 2 }, false),
    depth('depth-own-tostring', { toString: 'x' }, false, { engine: 'Error: ' }),

    // Embedding failures.
    { id: 'fail-custom-no-url', settings: NO_URL, variable: PAIR, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-unknown-model', settings: UNKNOWN_MODEL, variable: PAIR, ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-transport-error', settings: CUSTOM, variable: PAIR, replies: [{ throws: 'fetch failed' }], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-transport-rejection', settings: CUSTOM, variable: PAIR, replies: [{ rejects: 'error sending request for url' }], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-status', settings: OPENAI, variable: PAIR, replies: [json({ error: { message: 'Incorrect API key provided.', type: 'invalid_request_error' } }, 401)], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-body-not-json', settings: CUSTOM, variable: PAIR, replies: [{ status: 200, text: 'not json' }], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-body-malformed', settings: CUSTOM, variable: PAIR, replies: [json({})], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-body-entry-null', settings: OPENAI, variable: PAIR, replies: [json({ data: [null, null] })], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-at-query', settings: CUSTOM, variable: PAIR, replies: [wire(2), { status: 500, text: 'busy' }], ops: [readMemory({ query: ['Alice', 'Bob'] })] },
    { id: 'fail-at-second-batch', settings: CUSTOM, variable: graph(numbered(60)), replies: [wire(50), { throws: 'fetch failed' }], ops: [readMemory({ query: ['Entry 001'] })] },
    { id: 'fail-local-error', settings: MINILM, variable: PAIR, replies: [{ throws: 'synthetic local model failure' }], ops: [readMemory({ query: ['Alice'] })] },
    { id: 'fail-local-rejection', settings: MINILM, variable: PAIR, replies: [local(2), { rejects: 'synthetic local rejection' }], ops: [readMemory({ query: ['Alice'] })] },

    // Embedding input that is not a string.
    { id: 'read-query-terms-not-strings', converts: true, settings: CUSTOM, variable: PAIR, replies: [wire(2), wire(1), wire(1), wire(2), wire(1), wire(1), wire(1)], ops: [readMemory({ query: [7, null, ['a', 'b'], { k: 1 }, true, 'x'] })] },
    { id: 'read-names-not-strings', converts: true, settings: CUSTOM, replies: [wire(3), wire(1)], ops: [writeMemory({ summary: 'No name.' }), writeMemory({ name: 42, summary: 'A number.' }), writeMemory({ name: 'ok', summary: 'Text.' }), readMemory({ query: ['ok'] })] },
    { id: 'read-entries-not-objects', converts: true, settings: CUSTOM, variable: '[7,"s",true,[1],{"name":5},{"name":"Bob"}]', replies: [wire(6), wire(1)], ops: [readMemory({ query: ['Bob'] })] },
]

write('graphmem', graphmem)
