// Writes the case files `providers-tools.oracle.test.ts` reads under tests/fixtures/rust-core/providers/tools: complete
// tool loops for every family that runs tools, driven by a synthetic plugin tool. Each family keeps the base settings
// of its own provider fixtures. Run `node benchmarks/rust-core-oracles/providers-tools.cases.mjs` and then the oracle
// with RUST_CORE_ORACLE_WRITE=1 to refresh the expectations.
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/providers')
const out = process.argv[2] ?? resolve(root, 'tools')
const baseDbOf = family => JSON.parse(readFileSync(resolve(root, family, 'responses.cases.json'), 'utf8')).baseDb

const lookup = { name: 'synthetic_lookup', description: 'Looks up a synthetic fact.', inputSchema: { type: 'object', properties: { query: { type: 'string' } }, required: ['query'] } }
const clock = { name: 'synthetic_clock', description: 'Reads the synthetic clock.', inputSchema: { type: 'object', properties: {} } }
const tools = [lookup, clock]

const sys = text => ({ role: 'system', content: text })
const user = text => ({ role: 'user', content: text })
const bot = text => ({ role: 'assistant', content: text })
const chat = [sys('Be brief.'), user('Find the synthetic fact.')]

const said = (...texts) => texts.map(text => ({ type: 'text', text }))
const fact = said('Fact one.')
const image = [{ type: 'image', mimeType: 'image/png', data: 'QUJD' }]
const jsonLooking = '{"답":"값 \\"인용\\" é","2":[1.50,1e2,-0,12345678901234567890],"1":null,"b":{"__proto__":{"x":1}},"a":true}'
const plain = '평문 😀 "quoted" \\n and a line break'
const marker = (id, name) => `<tool_call>${id}${name}</tool_call>`

const ask = (id, query) => [id, 'synthetic_lookup', { query }]
const tick = id => [id, 'synthetic_clock', {}]

// Loops every family runs. `d` builds the family's replies and stored records.
function shared(d) {
    const cases = []
    const add = (id, entry) => cases.push({ id, model: d.model, messages: chat, tools, rememberToolUsage: true, ...entry })
    const db = more => ({ db: more })

    add('one-call', { replies: [d.calls([ask('call_1', 'cats')], 'Let me look.'), d.final('Cats are synthetic.')], toolReplies: [fact] })
    add('two-calls-one-round', { replies: [d.calls([ask('call_1', 'cats'), tick('call_2')]), d.final('Both done.')], toolReplies: [said('Fact one.'), said('Noon.')] })
    add('three-rounds', {
        replies: [d.calls([ask('call_1', 'a')], 'First.'), d.calls([ask('call_2', 'b')], 'Second.'), d.calls([tick('call_3')], 'Third.'), d.final('Done after three.')],
        toolReplies: [said('A'), said('B'), said('C')],
    })
    add('tool-error', { replies: [d.calls([ask('call_1', 'cats')]), d.final('Recovered.')], toolReplies: [{ throws: 'Synthetic tool failure.' }] })
    add('tool-error-then-second-call', { replies: [d.calls([ask('call_1', 'cats'), tick('call_2')]), d.final('Partly.')], toolReplies: [{ throws: 'First failed.' }, said('Noon.')] })
    add('result-non-ascii-and-json-looking', { replies: [d.calls([ask('call_1', '고양이 😀')]), d.final('Read it.')], toolReplies: [said(jsonLooking, plain)] })
    add('result-image-only', { replies: [d.calls([ask('call_1', 'picture')]), d.final('Saw it.')], toolReplies: [image] })
    add('result-empty', { replies: [d.calls([ask('call_1', 'nothing')]), d.final('Nothing.')], toolReplies: [[]] })
    add('unknown-tool', { replies: [d.calls([['call_1', 'synthetic_missing', { query: 'x' }]]), d.final('No such tool.')] })
    add('remember-off', { rememberToolUsage: false, replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), d.final('Done.')], toolReplies: [fact] })
    add('simplified-tool-use', { ...db({ simplifiedToolUse: true }), replies: [d.calls([ask('call_1', 'cats')], 'Hidden text.'), d.final('Done.')], toolReplies: [fact] })
    add('follow-up-retried', { ...db({ requestRetrys: 1 }), replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), d.down(), d.final('Second try.')], toolReplies: [fact] })
    add('follow-up-retries-exhausted', { ...db({ requestRetrys: 1 }), replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), d.down(), d.down(), d.final('Never sent.')], toolReplies: [fact] })
    // TypeScript has no round cap: the only bound is the retry count, kept per level.
    add('retry-bound-per-round', {
        ...db({ requestRetrys: 2 }),
        replies: [d.calls([ask('call_1', 'a')], 'First.'), d.down(), d.calls([ask('call_2', 'b')], 'Second.'), d.down(), d.down(), d.down(), d.final('Not reached.')],
        toolReplies: [said('A'), said('B')],
    })
    add('first-request-fails', { ...db({ requestRetrys: 1 }), replies: [d.down(), d.final('Not reached.')] })
    add('history-round-trip', {
        messages: [sys('Be brief.'), user('Find it.'), bot(`Earlier.${marker('hist_1', 'synthetic_lookup')}\n\nFound it.`), user('Again.')],
        history: { hist_1: d.record('hist_1', 'synthetic_lookup', { query: 'old' }, said('Old fact.')) },
        replies: [d.calls([ask('call_1', 'new')]), d.final('New fact.')], toolReplies: [said('New fact.')],
    })
    add('history-from-other-family', {
        messages: [sys('Be brief.'), user('Find it.'), bot(`${marker('hist_2', 'synthetic_lookup')}Found it.`), user('Again.')],
        history: { hist_2: d.foreign('hist_2', 'synthetic_lookup', { query: 'old' }, said('Old fact.')) },
        replies: [d.final('From history.')],
    })
    add('history-odd-arguments', {
        messages: [user('Find it.'), bot(`${['none', 'null', 'text', 'number', 'list', 'object'].map(id => marker(id, 'synthetic_lookup')).join('')}Found it.`), user('Again.')],
        history: Object.fromEntries([['none'], ['null', null], ['text', 'not json'], ['number', '5'], ['list', '["a"]'], ['object', { query: ['old'] }]]
            .map(([id, arg]) => [id, { call: { id, name: 'synthetic_lookup', ...(arg === undefined ? {} : { arg }) }, response: said('Old fact.') }])),
        replies: [d.final('From history.')],
    })
    add('history-marker-unknown-id', {
        messages: [sys('Be brief.'), user('Find it.'), bot(`Before ${marker('missing', 'synthetic_lookup')} after`), user('Again.')],
        replies: [d.final('Nothing decoded.')],
    })
    return { cases, add }
}

function streamed(d, add) {
    const s = more => ({ stream: true, ...more })
    add('stream-one-round', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Let me look. '), d.sFinal('Cats are synthetic.')], toolReplies: [fact] }))
    add('stream-two-calls-two-rounds', s({
        replies: [d.sCalls([ask('call_1', 'a'), tick('call_2')], 'First. '), d.sCalls([ask('call_3', 'b')], 'Second. '), d.sFinal('Done.')],
        toolReplies: [said('A'), said('Noon.'), said('B')],
    }))
    add('stream-tool-error', s({ replies: [d.sCalls([ask('call_1', 'cats')]), d.sFinal('Recovered.')], toolReplies: [{ throws: 'Synthetic tool failure.' }] }))
    add('stream-simplified', s({ db: { simplifiedToolUse: true }, replies: [d.sCalls([ask('call_1', 'cats')], 'Hidden. '), d.sFinal('Done.')], toolReplies: [fact] }))
    add('stream-follow-up-retried', s({ db: { requestRetrys: 1 }, replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sDown(), d.sFinal('Second try.')], toolReplies: [fact] }))
    add('stream-follow-up-fails', s({ db: { requestRetrys: 1 }, replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sDown(), d.sDown(), d.sFinal('Never sent.')], toolReplies: [fact] }))
    add('stream-remember-off', s({ rememberToolUsage: false, replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sFinal('Done.')], toolReplies: [fact] }))
}

// Failures and limits every family runs, kept after the earlier cases so their records stay in place.
function late(d, add) {
    add('tools-empty', { tools: [], replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), d.final('No tools.')] })
    add('follow-up-not-json', { replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), { text: '<html>', contentType: 'text/html' }, d.final('Not reached.')], toolReplies: [fact] })
    add('first-request-transport-throw', { replies: [{ throws: 'Synthetic network failure.' }, d.final('Not reached.')] })
    add('follow-up-transport-throw', { replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), { throws: 'Synthetic network failure.' }, d.final('After the failure.')], toolReplies: [fact] })
    // The signal fires while the first round's tools run.
    add('abort-after-first-send', { replies: [{ ...d.calls([ask('call_1', 'cats')], 'Looking.'), abortAfterSend: true }, d.final('Not reached.')], toolReplies: [fact] })
}

// Arguments a model cuts off or quotes wrongly, for the families that parse them.
function malformed(d, add) {
    add('arguments-unterminated-string', { replies: [d.calls([['call_1', 'synthetic_lookup', '{"query":"ca']]), d.final('Cut off.')] })
    add('arguments-missing-brace', { replies: [d.calls([['call_1', 'synthetic_lookup', '{"query":"cats"']]), d.final('Cut off.')] })
    add('arguments-array-cut', { replies: [d.calls([['call_1', 'synthetic_lookup', '{"ids":[1,2']]), d.final('Cut off.')] })
    add('arguments-second-call-single-quoted', { replies: [d.calls([ask('call_1', 'cats'), ['call_2', 'synthetic_lookup', "{'query':'dogs'}"]]), d.final('One ran.')], toolReplies: [fact] })
}

function streamedLate(d, add) {
    const s = more => ({ stream: true, ...more })
    const cut = reply => ({ ...reply, chunks: [reply.chunks[0], { error: 'Synthetic read failure.' }] })
    add('stream-first-request-throws', s({ replies: [{ throws: 'Synthetic network failure.' }] }))
    add('stream-follow-up-throws', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), { throws: 'Synthetic network failure.' }], toolReplies: [fact] }))
    add('stream-read-error', s({ replies: [cut(d.sFinal('Partial.'))] }))
    add('stream-follow-up-read-error', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), cut(d.sFinal('Partial.'))], toolReplies: [fact] }))
    add('stream-error-body-read-fails', s({ replies: [{ status: 500, contentType: 'application/json', chunks: [{ utf8: '{"error":' }, { error: 'Synthetic read failure.' }] }] }))
    add('stream-empty-follow-up', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sEmpty(), d.sFinal('After the re-run.')], toolReplies: [fact, said('Again.')] }))
    add('stream-follow-up-no-content-type', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), { ...d.sFinal('Typeless.'), contentType: null }, d.sFinal('Not reached.')], toolReplies: [fact] }))
    add('stream-follow-up-wrong-content-type', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), { ...d.sFinal('Wrong type.'), contentType: 'application/json' }, d.sFinal('Retried.')], toolReplies: [fact] }))
}

// A stream follow-up that fails and whose error body cannot be read, kept last so the earlier records stay in place.
function streamedFollowUpBodyFails(d, add) {
    const failing = { status: 500, contentType: 'application/json', chunks: [{ utf8: '{"error":' }, { error: 'Synthetic read failure.' }] }
    add('stream-follow-up-error-body-read-fails', { stream: true, replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), failing], toolReplies: [fact] })
}

// OpenAI Chat Completions (`requestHTTPOpenAI`, `wrapToolStream`).
function openai() {
    const fn = ([id, name, args]) => ({ id, type: 'function', function: { name, arguments: typeof args === 'string' ? args : JSON.stringify(args) } })
    const ev = value => `data: ${JSON.stringify(value)}\n\n`
    const delta = content => ev({ choices: [{ index: 0, delta: { content } }] })
    const call = (index, [id, name, args]) => ev({ choices: [{ index: 0, delta: { tool_calls: [{ index, id, type: 'function', function: { name, arguments: JSON.stringify(args) } }] } }] })
    const done = 'data: [DONE]\n\n'
    const d = {
        model: 'gpt4o',
        calls: (list, text = null) => ({ json: { id: 'chatcmpl_1', choices: [{ index: 0, message: { role: 'assistant', content: text, tool_calls: list.map(fn) }, finish_reason: 'tool_calls' }] } }),
        final: text => ({ json: { id: 'chatcmpl_2', choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }] } }),
        down: () => ({ status: 500, json: { error: { message: 'Synthetic outage.' } } }),
        sCalls: (list, text) => ({ chunks: [...(text ? [{ utf8: delta(text) }] : []), ...list.map((item, index) => ({ utf8: call(index, item) })), { utf8: done }] }),
        sFinal: text => ({ chunks: [{ utf8: delta(text) }, { utf8: done }] }),
        sDown: () => ({ status: 503, contentType: 'application/json', text: '{"error":"busy"}' }),
        sEmpty: () => ({ chunks: [] }),
        record: (id, name, args, response) => ({ call: { id, name, arg: JSON.stringify(args) }, response }),
        foreign: (id, name, args, response) => ({ call: { id, name, arg: args }, response }),
    }
    const { cases, add } = shared(d)
    streamed(d, add)
    add('arguments-not-json', { replies: [d.calls([['call_1', 'synthetic_lookup', 'not json']]), d.final('Bad arguments.')] })
    add('arguments-empty-string', { replies: [d.calls([['call_1', 'synthetic_clock', '']]), d.final('Empty arguments.')], toolReplies: [said('Noon.')] })
    add('result-first-text-only', { replies: [d.calls([ask('call_1', 'cats')]), d.final('First.')], toolReplies: [[...image, ...said('one', 'two')]] })
    add('call-id-missing', { replies: [d.calls([[undefined, 'synthetic_lookup', { query: 'x' }]]), d.final('No id.')], toolReplies: [fact] })
    add('arguments-isolated-surrogate', { replies: [d.calls([['call_1', 'synthetic_lookup', '{"query":"\ud83d cats"}']]), d.final('Odd arguments.')], toolReplies: [fact] })
    late(d, add)
    malformed(d, add)
    streamedLate(d, add)
    const raw = list => ({ chunks: [...list.map(value => ({ utf8: ev(value) })), { utf8: done }] })
    const calling = entries => ({ choices: [{ index: 0, delta: { tool_calls: entries } }] })
    const s = more => ({ stream: true, ...more })
    add('stream-call-split-across-deltas', s({
        replies: [raw([
            calling([{ index: 0, id: 'call_1', type: 'function', function: { name: 'synthetic_lookup', arguments: '{"query":' } }]),
            calling([{ index: 0, function: { arguments: '"cats"}' } }]),
        ]), d.sFinal('Joined.')],
        toolReplies: [fact],
    }))
    add('stream-interleaved-indices', s({
        replies: [raw([
            calling([{ index: 1, id: 'call_2', type: 'function', function: { name: 'synthetic_clock', arguments: '{' } }]),
            calling([{ index: 0, id: 'call_1', type: 'function', function: { name: 'synthetic_lookup', arguments: '{"query":"a"' } }]),
            calling([{ index: 1, function: { arguments: '}' } }]),
            calling([{ index: 0, function: { arguments: '}' } }]),
        ]), d.sFinal('Ordered.')],
        toolReplies: [said('A'), said('Noon.')],
    }))
    add('stream-call-without-arguments-delta', s({ replies: [raw([calling([{ index: 0, id: 'call_1', type: 'function', function: { name: 'synthetic_clock' } }])]), d.sFinal('Skipped.')] }))
    // `'No tool found with name: ' + name` throws for this name, and the call's catch reports it.
    add('call-name-not-primitive', { replies: [d.calls([['call_1', { toString: 1 }, {}]]), d.final('Odd name.')] })
    streamedFollowUpBodyFails(d, add)
    // The reply carries the reason of its last answer; one without a reason leaves the earlier one to the reader.
    const ended = (reply, finish_reason) => ({ chunks: [...reply.chunks.slice(0, -1), { utf8: ev({ choices: [{ index: 0, delta: {}, finish_reason }] }) }, { utf8: done }] })
    add('stream-finish-reasons', s({ replies: [ended(d.sCalls([ask('call_1', 'cats')], 'Look. '), 'tool_calls'), ended(d.sFinal('Cut off'), 'length')], toolReplies: [fact] }))
    add('stream-finish-reason-missing-in-the-last', s({ replies: [ended(d.sCalls([ask('call_1', 'cats')], 'Look. '), 'tool_calls'), d.sFinal('Done.')], toolReplies: [fact] }))
    add('finish-reason-follow-up-fails', { db: { requestRetrys: 0 }, replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), d.down()], toolReplies: [fact] })
    // A follow-up without text ends the reply after the tool codes, and the same call asked again runs again.
    const doneOnly = { chunks: [{ utf8: ': keepalive\n\n' }, { utf8: 'data: [DO' }, { utf8: 'NE]\n\n' }] }
    add('stream-follow-up-only-done', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), doneOnly], toolReplies: [fact] }))
    add('stream-follow-up-only-done-without-prefix', s({ rememberToolUsage: false, replies: [d.sCalls([ask('call_1', 'cats')]), doneOnly], toolReplies: [fact] }))
    add('stream-follow-up-empty-text', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sFinal('')], toolReplies: [fact] }))
    add('stream-same-call-again', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sFinal('Done.')], toolReplies: [fact, said('Again.')] }))
    // The cache point of an answer with remembered calls belongs to the last message it splits into.
    const marked = text => ({ ...bot(text), cachePoint: true })
    const history = { hist_1: d.record('hist_1', 'synthetic_lookup', { query: 'old' }, said('Old fact.')), hist_2: d.record('hist_2', 'synthetic_clock', {}, said('Noon.')) }
    add('history-cache-point-on-text', {
        model: 'gpt-5.6', history, messages: [sys('Be brief.'), user('Find it.'), marked(`Earlier.${marker('hist_1', 'synthetic_lookup')}Between.${marker('hist_2', 'synthetic_clock')}Found it.`), user('Again.')],
        replies: [d.final('Cached.')],
    })
    add('history-cache-point-on-tool-result', {
        model: 'gpt-5.6', history, messages: [sys('Be brief.'), user('Find it.'), marked(`Earlier.${marker('hist_1', 'synthetic_lookup')}`), user('Again.')],
        replies: [d.calls([ask('call_1', 'cats')]), d.final('Cached.')], toolReplies: [fact],
    })
    // Reasoning blocks of the model's own text, one inside another.
    add('stream-nested-thoughts', s({
        db: { enableCustomFlags: true, customFlags: [6, 28] },
        replies: [d.sCalls([ask('call_1', 'cats')], '<Thoughts>\na <Thoughts>b</Thoughts> c\n</Thoughts>\n\nLook. <Thoughts>d</Thoughts>\n'), d.sFinal('Done.')],
        toolReplies: [fact],
    }))
    return { baseDb: baseDbOf('openai-compatible'), cases }
}

// Anthropic (`requestClaudeHTTP`); its streams never run tools.
function anthropic() {
    const use = ([id, name, input]) => ({ type: 'tool_use', id, name, input })
    const text = value => ({ type: 'text', text: value })
    const ev = value => `data: ${JSON.stringify(value)}\n\n`
    const start = ev({ type: 'message_start', message: { id: 'msg_1', role: 'assistant', content: [], usage: { input_tokens: 3 } } })
    const textDelta = value => ev({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: value } })
    const stop = ev({ type: 'message_stop' })
    const d = {
        model: 'claude-opus-4-6',
        calls: (list, lead) => ({ json: { id: 'msg_1', type: 'message', role: 'assistant', content: [...(lead ? [text(lead)] : []), ...list.map(use)], stop_reason: 'tool_use' } }),
        final: value => ({ json: { id: 'msg_2', type: 'message', role: 'assistant', content: [text(value)], stop_reason: 'end_turn' } }),
        down: () => ({ status: 500, json: { type: 'error', error: { type: 'api_error', message: 'Synthetic outage.' } } }),
        sCalls: (list, lead) => ({
            chunks: [start, ...(lead ? [textDelta(lead)] : []), ...list.flatMap(([id, name, input], index) => [
                ev({ type: 'content_block_start', index: index + 1, content_block: { type: 'tool_use', id, name, input: {} } }),
                ev({ type: 'content_block_delta', index: index + 1, delta: { type: 'input_json_delta', partial_json: JSON.stringify(input) } }),
            ]), ev({ type: 'message_delta', delta: { stop_reason: 'tool_use' } }), stop].map(utf8 => ({ utf8 })),
        }),
        sFinal: value => ({ chunks: [start, textDelta(value), stop].map(utf8 => ({ utf8 })) }),
        sDown: () => ({ status: 529, contentType: 'application/json', text: '{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}' }),
        record: (id, name, args, response) => ({ call: { id, name, arg: args }, response }),
        foreign: (id, name, args, response) => ({ call: { id, name, arg: JSON.stringify(args) }, response }),
    }
    const { cases, add } = shared(d)
    add('stream-tool-use-is-not-run', { stream: true, replies: [d.sCalls([ask('call_1', 'cats')], 'Let me look. '), d.sFinal('Never sent.')], toolReplies: [fact] })
    add('call-id-missing', { replies: [d.calls([[undefined, 'synthetic_lookup', { query: 'x' }]]), d.final('No id.')], toolReplies: [fact] })
    add('result-mixed-parts', { replies: [d.calls([ask('call_1', 'cats')]), d.final('Mixed.')], toolReplies: [[...said('one'), ...image, { type: 'resource', uri: 'synthetic://r' }]] })
    add('thinking-block-kept', {
        replies: [{ json: { id: 'msg_1', type: 'message', role: 'assistant', content: [{ type: 'thinking', thinking: 'Plan.', signature: 'sig_1' }, use(ask('call_1', 'cats'))] } }, d.final('Thought.')],
        toolReplies: [fact],
    })
    late(d, add)
    add('prefill-merge', { messages: [...chat, bot('Prefill.')], replies: [d.calls([ask('call_1', 'cats')], 'Continuing.'), d.final('Merged.')], toolReplies: [fact] })
    add('redacted-thinking-kept', {
        replies: [{ json: { id: 'msg_1', type: 'message', role: 'assistant', content: [{ type: 'redacted_thinking', data: 'opaque' }, use(ask('call_1', 'cats'))], stop_reason: 'tool_use' } }, d.final('Redacted.')],
        toolReplies: [fact],
    })
    return { baseDb: baseDbOf('anthropic'), cases }
}

// OpenAI Responses (`requestHTTPResponsesAPI`, `wrapResponsesToolStream`).
function responses() {
    const message = (text, id = 'msg_1') => ({ type: 'message', id, role: 'assistant', status: 'completed', content: [{ type: 'output_text', text, annotations: [] }] })
    const item = ([callId, name, args], index) => ({ type: 'function_call', id: `fc_${index + 1}`, call_id: callId, name, arguments: typeof args === 'string' ? args : JSON.stringify(args), status: 'completed' })
    const ev = (type, extra = {}) => `event: ${type}\ndata: ${JSON.stringify({ type, ...extra })}\n\n`
    const delta = value => ev('response.output_text.delta', { delta: value })
    const d = {
        model: 'gpt4o-response-api',
        calls: (list, lead) => ({ json: { id: 'resp_1', status: 'completed', output: [...(lead ? [message(lead)] : []), ...list.map(item)] } }),
        final: text => ({ json: { id: 'resp_2', status: 'completed', output: [message(text, 'msg_2')] } }),
        down: () => ({ status: 500, json: { error: { message: 'Synthetic outage.' } } }),
        sCalls: (list, lead) => ({
            chunks: [...(lead ? [delta(lead)] : []), ...list.map((call, index) => ev('response.output_item.done', { output_index: index + 1, item: item(call, index) })), ev('response.completed', { response: { id: 'resp_1', status: 'completed' } })].map(utf8 => ({ utf8 })),
        }),
        sFinal: text => ({ chunks: [delta(text), ev('response.completed', { response: { id: 'resp_2', status: 'completed' } })].map(utf8 => ({ utf8 })) }),
        sDown: () => ({ status: 503, contentType: 'application/json', text: '{"error":"busy"}' }),
        sEmpty: () => ({ chunks: [] }),
        record: (id, name, args, response) => ({ call: { id, name, arg: JSON.stringify(args) }, response }),
        foreign: (id, name, args, response) => ({ call: { id, name, arg: args }, response }),
    }
    const { cases, add } = shared(d)
    streamed(d, add)
    add('arguments-not-json', { replies: [d.calls([['call_1', 'synthetic_lookup', 'not json']]), d.final('Bad arguments.')] })
    add('reasoning-item-not-sent-back', {
        replies: [{ json: { id: 'resp_1', status: 'completed', output: [{ type: 'reasoning', id: 'rs_1', summary: [{ type: 'summary_text', text: 'Plan.' }] }, item(ask('call_1', 'cats'), 0)] } }, d.final('Done.')],
        toolReplies: [fact],
    })
    // A failed second follow-up makes the first follow-up fail too, so the outer level resends its grown body.
    add('nested-failure-retried-by-outer-level', {
        db: { requestRetrys: 1 },
        replies: [d.calls([ask('call_1', 'a')], 'First.'), d.calls([ask('call_2', 'b')], 'Second.'), d.down(), d.down(), d.final('Outer retry.')],
        toolReplies: [said('A'), said('B')],
    })
    add('stream-arguments-in-deltas', {
        stream: true,
        replies: [{
            chunks: [
                ev('response.function_call_arguments.delta', { item_id: 'fc_1', output_index: 0, call_id: 'call_1', delta: '{"query":' }),
                ev('response.function_call_arguments.delta', { item_id: 'fc_1', output_index: 0, call_id: 'call_1', delta: '"cats"}' }),
                ev('response.output_item.done', { output_index: 0, item: item(ask('call_1', 'cats'), 0) }),
                ev('response.completed', { response: { id: 'resp_1', status: 'completed' } }),
            ].map(utf8 => ({ utf8 })),
        }, d.sFinal('Done.')],
        toolReplies: [fact],
    })
    add('arguments-isolated-surrogate', { replies: [d.calls([['call_1', 'synthetic_lookup', '{"query":"\ud83d cats"}']]), d.final('Odd arguments.')], toolReplies: [fact] })
    late(d, add)
    malformed(d, add)
    streamedLate(d, add)
    const s = more => ({ stream: true, ...more })
    const completed = (output = []) => ev('response.completed', { response: { id: 'resp_1', status: 'completed', output } })
    const argsDelta = extra => ev('response.function_call_arguments.delta', extra)
    add('follow-up-status-failed', {
        replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), { json: { id: 'resp_2', status: 'failed', error: { code: 'server_error', message: 'Synthetic failure.' }, output: [] } }, d.final('Retried.')],
        toolReplies: [fact],
    })
    add('follow-up-status-incomplete', {
        replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), { json: { id: 'resp_2', status: 'incomplete', incomplete_details: { reason: 'max_output_tokens' }, output: [message('Cut', 'msg_2')] } }],
        toolReplies: [fact],
    })
    add('store-absent-keeps-items', {
        db: { applyAdditionalParamsToAll: true, additionalParams: [['store', '{{none}}']] },
        replies: [{ json: { id: 'resp_1', status: 'completed', output: [{ type: 'reasoning', id: 'rs_1', summary: [{ type: 'summary_text', text: 'Plan.' }] }, item(ask('call_1', 'cats'), 0)] } }, d.final('Kept.')],
        toolReplies: [fact],
    })
    add('stream-deltas-keyed-by-item-id', s({
        replies: [{
            chunks: [
                argsDelta({ item_id: 'fc_1', output_index: 0, delta: '{"query":' }),
                argsDelta({ item_id: 'fc_1', output_index: 0, delta: '"cats"}' }),
                ev('response.output_item.done', { output_index: 0, item: item(ask('call_1', 'cats'), 0) }),
                completed(),
            ].map(utf8 => ({ utf8 })),
        }, d.sFinal('Done.')],
        toolReplies: [fact],
    }))
    add('stream-deltas-keyed-by-output-index', s({
        replies: [{ chunks: [argsDelta({ item_id: 'fc_9', delta: '{"query":"z"}' }), argsDelta({ output_index: 1, delta: '{}' }), completed()].map(utf8 => ({ utf8 })) }, d.sFinal('Done.')],
    }))
    add('stream-calls-only-in-completed', s({
        replies: [{ chunks: [delta('Lead. '), completed([message('Lead. '), item(ask('call_1', 'cats'), 0)])].map(utf8 => ({ utf8 })) }, d.sFinal('Done.')],
        toolReplies: [fact],
    }))
    add('stream-response-failed', s({
        replies: [{ chunks: [delta('Partial. '), ev('response.failed', { response: { id: 'resp_1', status: 'failed', error: { code: 'server_error', message: 'Synthetic failure.' } } })].map(utf8 => ({ utf8 })) }],
    }))
    // `'No tool found with name: ' + name` throws for this name, and the call's catch reports it.
    add('call-name-not-primitive', { replies: [d.calls([['call_1', { toString: 1 }, {}]]), d.final('Odd name.')] })
    streamedFollowUpBodyFails(d, add)
    // Only an answer without calls passes on the reason it was cut off for.
    const cut = (...chunks) => ({ chunks: [...chunks, ev('response.incomplete', { response: { status: 'incomplete', incomplete_details: { reason: 'max_output_tokens' } } })].map(utf8 => ({ utf8 })) })
    add('stream-incomplete-follow-up', s({ replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), cut(delta('Cut off'))], toolReplies: [fact] }))
    const asked = ev('response.output_item.done', { output_index: 1, item: item(ask('call_1', 'cats'), 0) })
    add('stream-incomplete-with-calls', s({ replies: [cut(delta('Look. '), asked), d.sFinal('Done.')], toolReplies: [fact] }))
    // The reason was passed on before the calls came, and the answer after them has none.
    add('stream-calls-after-incomplete', s({ replies: [{ chunks: [...cut(delta('Look. ')).chunks, { utf8: asked }] }, d.sFinal('Done.')], toolReplies: [fact] }))
    return { baseDb: baseDbOf('openai-responses'), cases }
}

// Google Gemini (`requestGoogle`, `wrapToolStream`).
function google() {
    const call = ([id, name, args]) => ({ functionCall: { ...(id ? { id } : {}), name, args } })
    const parts = list => ({ candidates: [{ content: { role: 'model', parts: list }, finishReason: 'STOP' }] })
    const ev = value => `data: ${JSON.stringify(value)}\n\n`
    const d = {
        model: 'gemini-2.5-pro',
        calls: (list, lead) => ({ json: parts([...(lead ? [{ text: lead }] : []), ...list.map(call)]) }),
        final: text => ({ json: parts([{ text }]) }),
        down: () => ({ status: 500, json: { error: { code: 500, message: 'Synthetic outage.', status: 'INTERNAL' } } }),
        sCalls: (list, lead) => ({ chunks: [...(lead ? [ev(parts([{ text: lead }]))] : []), ev(parts(list.map(call)))].map(utf8 => ({ utf8 })) }),
        sFinal: text => ({ chunks: [ev(parts([{ text }]))].map(utf8 => ({ utf8 })) }),
        sDown: () => ({ status: 503, contentType: 'application/json', text: '{"error":{"code":503,"status":"UNAVAILABLE"}}' }),
        sEmpty: () => ({ chunks: [] }),
        record: (id, name, args, response) => ({ call: { id, name, arg: args }, response }),
        foreign: (id, name, args, response) => ({ call: { id, name, arg: JSON.stringify(args) }, response }),
    }
    const { cases, add } = shared(d)
    streamed(d, add)
    add('result-json-forms', {
        replies: [d.calls([ask('call_1', 'forms')]), d.final('Parsed.')],
        toolReplies: [said('"bare string"', 'null', '1.0', '-0', '{"a":1,"a":2}', '{"b":1,"2":0,"1":0}', '[1, 2', '  {"x":1}  ', 'true', '', '1e400')],
    })
    add('call-without-id', { replies: [d.calls([[undefined, 'synthetic_lookup', { query: 'x' }]]), d.final('No id.')], toolReplies: [fact] })
    add('thought-parts-and-signature', {
        replies: [{ json: parts([{ text: 'Plan.', thought: true }, { text: 'Visible.', thoughtSignature: 'sig_t' }, { ...call(ask('call_1', 'cats')), thoughtSignature: 'sig_f' }]) }, d.final('Done.')],
        toolReplies: [fact],
    })
    add('stream-signatures-and-thoughts', {
        stream: true,
        replies: [{
            chunks: [
                ev(parts([{ text: 'Plan.', thought: true }])),
                ev(parts([{ text: 'Visible.', thoughtSignature: 'sig_t' }])),
                ev(parts([{ ...call(ask('call_1', 'cats')), thoughtSignature: 'sig_f1' }, { ...call(tick('call_2')), thoughtSignature: 'sig_f2' }])),
            ].map(utf8 => ({ utf8 })),
        }, d.sFinal('Done.')],
        toolReplies: [fact, said('Noon.')],
    })
    late(d, add)
    streamedLate(d, add)
    const exhausted = { status: 429, json: { error: { code: 429, message: 'Synthetic quota.', status: 'RESOURCE_EXHAUSTED' } } }
    add('resource-exhausted-fallback-in-follow-up', { db: { antiServerOverloads: true }, replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), exhausted, d.final('After the fallback.')], toolReplies: [fact] })
    // The signal fires as the follow-up's answer arrives, so its reader sees it.
    add('resource-exhausted-aborted-in-follow-up', {
        db: { antiServerOverloads: true, requestRetrys: 0 },
        replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), { ...exhausted, abortAfterSend: true }, d.final('Not reached.')],
        toolReplies: [fact],
    })
    add('merge-into-preceding-model-turn', { messages: [...chat, bot('Earlier model turn.')], replies: [d.calls([ask('call_1', 'cats')], 'Looking.'), d.final('Merged.')], toolReplies: [fact] })
    add('array-response', { replies: [{ json: [parts([{ text: 'Lead.' }]), parts([call(ask('call_1', 'cats'))])] }, d.final('Joined.')], toolReplies: [fact] })
    add('call-missing-args', { replies: [{ json: parts([{ functionCall: { id: 'call_1', name: 'synthetic_clock' } }]) }, d.final('No args.')], toolReplies: [said('Noon.')] })
    streamedFollowUpBodyFails(d, add)
    // Comments leave the text of the earlier rounds alone. An event without text separates the next one, and nothing follows `[DONE]`.
    add('stream-follow-up-without-text', {
        stream: true,
        replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), { chunks: [': keepalive\n\n', '\n', ev({ usageMetadata: { totalTokenCount: 5 } }), 'data: [DONE]\n\n', ev(parts([{ text: 'Late.' }]))].map(utf8 => ({ utf8 })) }],
        toolReplies: [fact],
    })
    add('stream-follow-up-broken-events', {
        stream: true,
        replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), { chunks: ['data: {"candidates":\n\n', ev(parts([null])), ev(parts([{ text: 'Done' }])), 'data: ' + JSON.stringify(parts([{ text: '.' }]))].map(utf8 => ({ utf8 })) }],
        toolReplies: [fact],
    })
    add('stream-same-call-again', {
        stream: true,
        replies: [d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sCalls([ask('call_1', 'cats')], 'Look. '), d.sFinal('Done.')],
        toolReplies: [fact, said('Again.')],
    })
    // The call comes with the end of the body.
    add('stream-call-in-an-unfinished-event', {
        stream: true,
        replies: [{ chunks: [{ utf8: 'data: ' + JSON.stringify(parts([{ text: 'Look. ' }, call(ask('call_1', 'cats'))])) }] }, d.sFinal('Done.')],
        toolReplies: [fact],
    })
    // `Tool ${name} not found.` throws for this name, and nothing catches it.
    add('call-name-not-primitive', { replies: [d.calls([['call_1', { toString: 1 }, {}]]), d.final('Not reached.')] })
    add('stream-call-name-not-primitive', { stream: true, replies: [d.sCalls([['call_1', { toString: 1 }, {}]], 'Look. '), d.sFinal('Not reached.')] })
    return { baseDb: baseDbOf('google'), cases }
}

mkdirSync(out, { recursive: true })
for (const [name, build] of [['openai', openai], ['anthropic', anthropic], ['responses', responses], ['google', google]]) {
    const { baseDb, cases } = build()
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, baseDb, cases }, null, 2) + '\n')
}
