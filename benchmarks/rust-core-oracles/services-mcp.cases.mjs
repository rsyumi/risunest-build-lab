// Writes the case files the MCP oracle (services-mcp.oracle.test.ts) reads under tests/fixtures/rust-core/services/mcp:
// the streamable HTTP transport, the older HTTP transport with a server-sent event stream, the authorization flow and
// the stdio session. The cases are deterministic and use synthetic values only.
//
// A case is a list of steps, each one thing the host or the peer does: start an operation on the client (`connect`,
// `listTools`, `callTool`, `close`), answer request `n` (numbered in the order the client sends them) with its head, a
// body chunk (text, or base64 bytes for a chunk that splits a UTF-8 sequence), its end or a failure, fire the `n`th wait
// between two pings, answer the `n`th prompt, answer the `n`th refresh token lookup, or write one line to the stdio
// server's standard output. The head and body of a request for a `data:` URL are what the data URL processor gives for
// it. Ids the client draws are numbered: the `n`th draw is `uuid(n)`. An HTTP client may ask for a login unless its
// `mayLogin` is false. `engine` lists the operations whose thrown message is text of the JavaScript engine after its
// error name.
import { mkdirSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const out = process.argv[2] ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../tests/fixtures/rust-core/services/mcp')
mkdirSync(out, { recursive: true })

function write(name, cases) {
    writeFileSync(`${out}/${name}.cases.json`, JSON.stringify({ schema: 1, cases }, null, 2) + '\n')
}

const uuid = n => `${String(n).padStart(8, '0')}-0000-4000-8000-${String(n).padStart(12, '0')}`

const URL_ = 'https://mcp.synthetic.test/mcp'
const LEGACY = 'http://localhost:8808/sse'
const STDIO = { command: 'synthetic-mcp', args: ['--stdio'] }

const start = (op, call, extra = {}) => ({ start: { op, call, ...extra } })
const head = (request, status, statusText, headers = []) => ({ head: { request, status, statusText, headers } })
const jsonHead = (request, extra = []) => head(request, 200, 'OK', [['Content-Type', 'application/json'], ...extra])
const sseHead = (request, extra = []) => head(request, 200, 'OK', [['Content-Type', 'text/event-stream'], ...extra])
const accepted = request => head(request, 202, 'Accepted')
const chunk = (request, text) => ({ chunk: { request, text } })
const bytes = (request, data) => ({ chunk: { request, base64: Buffer.from(data).toString('base64') } })
const end = request => ({ end: { request } })
const fail = (request, error) => ({ fail: { request, error } })
const json = (request, value) => [chunk(request, typeof value === 'string' ? value : JSON.stringify(value)), end(request)]
const answerJson = (request, value, extra = []) => [jsonHead(request, extra), ...json(request, value)]
const event = (value, name) => `${name ? `event: ${name}\n` : ''}data: ${typeof value === 'string' ? value : JSON.stringify(value)}\n\n`
const result = (n, value) => ({ jsonrpc: '2.0', id: uuid(n), result: value })
const rpcError = (n, error) => ({ jsonrpc: '2.0', id: uuid(n), error })
const notification = { jsonrpc: '2.0', method: 'notifications/message', params: { level: 'info', data: 'ready' } }

const serverInfo = { protocolVersion: '2025-03-26', capabilities: { tools: { listChanged: true } }, serverInfo: { name: 'Synthetic MCP', version: '1.0.0' }, instructions: 'Synthetic instructions.' }
const tool = (name, description) => ({ name, description, inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } })
const echo = tool('echo', 'Echoes text.')
const shout = tool('shout', 'Upper-cases text.')
const content = text => ({ content: [{ type: 'text', text }] })

// Connects over the streamable transport: draws 1 (the client) and 2 (initialize), then 3 for the notification.
const connected = (op = 'c', info = serverInfo, session = []) => [
    start(op, 'connect'), ...answerJson(1, result(2, info), session), accepted(2),
]
const connectedFrom = (request, id) => [start(`c${request}`, 'connect'), ...answerJson(request, result(id, serverInfo)), accepted(request + 1)]

// ---------------------------------------------------------------------------------------------------------------------
// Streamable HTTP.

function streamable() {
    const call = (op, args = { text: 'hello' }, name = 'echo') => start(op, 'callTool', { name, args })
    return [
        { id: 'connect-json', client: { url: URL_ }, steps: connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]) },
        {
            id: 'connect-twice-resolves-from-memory', client: { url: URL_ },
            steps: [...connected(), start('again', 'connect')],
        },
        {
            id: 'connect-concurrent-shares-one-handshake', client: { url: URL_ },
            steps: [start('a', 'connect'), start('b', 'connect'), start('l', 'listTools'), ...answerJson(1, result(2, serverInfo)), accepted(2), ...answerJson(3, result(4, { tools: [echo] }))],
        },
        {
            // Both calls get the failure of the handshake they shared, and the next one starts another.
            id: 'connect-concurrent-failure-reaches-both', client: { url: URL_ },
            steps: [
                start('a', 'connect'), start('t', 'callTool', { name: 'echo', args: {} }), fail(1, 'fetch failed'),
                ...connectedFrom(2, 3),
            ],
        },
        {
            id: 'connect-without-server-info-fails', client: { url: URL_ },
            steps: [start('c', 'connect'), ...answerJson(1, result(2, { protocolVersion: '2025-03-26', capabilities: {} }))],
        },
        {
            id: 'connect-rpc-error-fails', client: { url: URL_ },
            steps: [start('c', 'connect'), ...answerJson(1, rpcError(2, { code: -32600, message: 'Invalid request' }))],
        },
        { id: 'connect-fetch-throws', client: { url: URL_ }, steps: [start('c', 'connect'), fail(1, 'fetch failed')] },
        {
            id: 'connect-body-not-json', client: { url: URL_ },
            steps: [start('c', 'connect'), jsonHead(1), ...json(1, 'Bad gateway')],
        },
        {
            id: 'connect-body-read-fails', client: { url: URL_ },
            steps: [start('c', 'connect'), jsonHead(1), chunk(1, '{"jsonrpc":"2.0",'), fail(1, 'connection reset')],
        },
        {
            id: 'connect-content-type-text', client: { url: URL_ },
            steps: [start('c', 'connect'), head(1, 200, 'OK', [['Content-Type', 'text/plain']])],
        },
        {
            id: 'connect-content-type-is-case-sensitive', client: { url: URL_ },
            steps: [start('c', 'connect'), head(1, 200, 'OK', [['Content-Type', 'Application/JSON']])],
        },
        {
            id: 'connect-content-type-with-charset', client: { url: URL_ },
            steps: [
                start('c', 'connect'), head(1, 200, 'OK', [['content-type', 'application/json; charset=utf-8'], ['mcp-session-id', ' session-2 ']]),
                ...json(1, result(2, serverInfo)), accepted(2),
            ],
        },
        {
            id: 'connect-session-from-event-stream', client: { url: URL_ },
            steps: [
                start('c', 'connect'), sseHead(1, [['Mcp-Session-Id', 'session-3']]), chunk(1, event(result(2, serverInfo), 'message')),
                accepted(2),
            ],
        },
        {
            id: 'connect-body-split-in-utf8-with-bom', client: { url: URL_ },
            steps: (() => {
                const text = Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from(JSON.stringify(result(2, { ...serverInfo, serverInfo: { name: '합성 서버 😀', version: '1' } })))])
                const cut = text.indexOf(Buffer.from('😀')) + 2
                const hangul = text.indexOf(Buffer.from('합')) + 1
                return [start('c', 'connect'), jsonHead(1), bytes(1, text.subarray(0, hangul)), bytes(1, text.subarray(hangul, cut)), bytes(1, text.subarray(cut)), end(1), accepted(2)]
            })(),
        },
        {
            id: 'connect-unsupported-protocol-version', client: { url: URL_ },
            steps: connected('c', { ...serverInfo, protocolVersion: '2099-01-01' }),
        },
        {
            id: 'connect-initialized-answered-as-event-stream', client: { url: URL_ },
            steps: [
                start('c', 'connect'), ...answerJson(1, result(2, serverInfo)), sseHead(2),
                chunk(2, event({ jsonrpc: '2.0', id: 'other', result: {} })), chunk(2, event(notification)),
            ],
        },
        {
            id: 'connect-initialized-event-stream-ends-quietly', client: { url: URL_ },
            steps: [start('c', 'connect'), ...answerJson(1, result(2, serverInfo)), sseHead(2), chunk(2, ': keep-alive\n\n'), end(2)],
        },
        {
            id: 'list-tools-connects-first', client: { url: URL_ },
            steps: [start('l', 'listTools'), ...answerJson(1, result(2, serverInfo)), accepted(2), ...answerJson(3, result(4, { tools: [echo] }))],
        },
        {
            id: 'list-tools-follows-cursors', client: { url: URL_ },
            steps: [
                ...connected(), start('l', 'listTools'),
                ...answerJson(3, result(4, { tools: [echo], nextCursor: 'page-2' })),
                ...answerJson(4, result(5, { tools: [shout], nextCursor: '' })),
            ],
        },
        {
            id: 'list-tools-number-and-object-cursors', client: { url: URL_ },
            steps: [
                ...connected(), start('l', 'listTools'),
                ...answerJson(3, result(4, { tools: [echo], nextCursor: 2 })),
                ...answerJson(4, result(5, { tools: [shout], nextCursor: { page: 3 } })),
                ...answerJson(5, result(6, { tools: [] })),
            ],
        },
        {
            id: 'list-tools-cached-after-first-list', client: { url: URL_ },
            steps: [...connected(), start('l', 'listTools'), ...answerJson(3, result(4, { tools: [echo] })), start('again', 'listTools')],
        },
        {
            id: 'list-tools-empty-list-not-cached', client: { url: URL_ },
            steps: [
                ...connected(), start('l', 'listTools'), ...answerJson(3, result(4, { tools: [] })),
                start('again', 'listTools'), ...answerJson(4, result(5, { tools: [shout] })),
            ],
        },
        {
            id: 'list-tools-without-capability', client: { url: URL_ },
            steps: [...connected('c', { ...serverInfo, capabilities: { prompts: {} } }), start('l', 'listTools')],
        },
        {
            id: 'list-tools-error-ends-list', client: { url: URL_ },
            steps: [
                ...connected(), start('l', 'listTools'), ...answerJson(3, result(4, { tools: [echo], nextCursor: 'page-2' })),
                ...answerJson(4, rpcError(5, { code: -32603, message: 'Cursor expired' })),
            ],
        },
        {
            id: 'list-tools-string-spreads-code-points', client: { url: URL_ },
            steps: [...connected(), start('l', 'listTools'), ...answerJson(3, result(4, { tools: 'a😀' }))],
        },
        {
            id: 'list-tools-object-not-iterable', client: { url: URL_ }, engine: ['l'],
            steps: [...connected(), start('l', 'listTools'), ...answerJson(3, result(4, { tools: { name: 'echo' } }))],
        },
        {
            id: 'list-tools-null-body', client: { url: URL_ },
            steps: [...connected(), start('l', 'listTools'), ...answerJson(3, 'null')],
        },
        {
            id: 'list-tools-as-event-stream-with-server-request', client: { url: URL_ },
            steps: [
                ...connected(), start('l', 'listTools'), sseHead(3),
                chunk(3, `: comment\nid: 7\nretry: 1000\n${event({ jsonrpc: '2.0', id: 'srv-1', method: 'sampling/createMessage', params: {} })}`),
                chunk(3, event(result(4, { tools: [echo, shout] }), 'message')),
            ],
        },
        {
            id: 'call-tool-text', client: { url: URL_ },
            steps: [...connected(), call('t'), ...answerJson(3, result(4, content('hello back')))],
        },
        {
            id: 'call-tool-image', client: { url: URL_ },
            steps: [...connected(), call('t'), ...answerJson(3, result(4, { content: [{ type: 'image', data: 'iVBORw0KGgo=', mimeType: 'image/png' }] }))],
        },
        {
            id: 'call-tool-resource-and-audio', client: { url: URL_ },
            steps: [
                ...connected(), call('t'),
                ...answerJson(3, result(4, { content: [
                    { type: 'resource', resource: { uri: 'file:///synthetic/notes.txt', mimeType: 'text/plain', text: 'notes' } },
                    { type: 'audio', data: 'UklGRg==', mimeType: 'audio/wav' },
                    { type: 'text', text: 'done' },
                ] })),
            ],
        },
        {
            id: 'call-tool-error-result-keeps-content', client: { url: URL_ },
            steps: [...connected(), call('t'), ...answerJson(3, result(4, { ...content('the tool failed'), isError: true }))],
        },
        {
            id: 'call-tool-without-content', client: { url: URL_ },
            steps: [...connected(), call('t'), ...answerJson(3, result(4, { structuredContent: { value: 1 } }))],
        },
        {
            id: 'call-tool-rpc-error', client: { url: URL_ },
            steps: [...connected(), call('t'), ...answerJson(3, rpcError(4, { code: -32602, message: 'Unknown tool', data: { tool: 'echo', 'note': '"quoted"' } }))],
        },
        {
            id: 'call-tool-without-capability', client: { url: URL_ },
            steps: [...connected('c', { ...serverInfo, capabilities: {} }), call('t')],
        },
        {
            id: 'call-tool-fetch-throws', client: { url: URL_ },
            steps: [...connected(), call('t'), fail(3, 'fetch failed')],
        },
        {
            id: 'call-tool-non-ascii-and-json-looking', client: { url: URL_ },
            steps: [
                ...connected(), call('t', { query: '한국어 "quoted" {"a":1}\n\ttab', nested: { emoji: '😀', lone: '\ud800', list: [1, null, true] } }, '도구'),
                ...answerJson(3, result(4, content('{"looks":"like json"} 응답 \\n "quote"'))),
            ],
        },
        {
            id: 'calls-answered-out-of-order', client: { url: URL_ },
            steps: [
                ...connected(), call('a', { text: 'first' }), call('b', { text: 'second' }, 'shout'),
                ...answerJson(4, result(5, content('SECOND'))), ...answerJson(3, result(4, content('first'))),
            ],
        },
        {
            id: 'calls-answered-on-each-others-streams', client: { url: URL_ },
            steps: [
                ...connected(), call('a', { text: 'first' }), call('b', { text: 'second' }), sseHead(3), sseHead(4),
                chunk(3, event(result(5, content('for b')))), chunk(4, event(result(4, content('for a')))),
            ],
        },
        {
            id: 'call-stream-cut-and-answered-on-another-stream', client: { url: URL_ },
            steps: [
                ...connected(), call('a', { text: 'first' }), sseHead(3), chunk(3, 'data: {"jsonrpc":"2.0","id":"'), fail(3, 'network changed'),
                call('b', { text: 'second' }), sseHead(4), chunk(4, event(result(4, content('first, late')))), chunk(4, event(result(5, content('second')))),
            ],
        },
        {
            id: 'call-stream-ends-before-answer', client: { url: URL_ },
            steps: [...connected(), call('a'), sseHead(3), chunk(3, ': working\n\n'), end(3)],
        },
        {
            id: 'connect-stream-ends-before-answer', client: { url: URL_ },
            steps: [start('c', 'connect'), sseHead(1), end(1)],
        },
        {
            // A status without a body cannot carry the event stream its head names.
            id: 'call-tool-event-stream-without-body', client: { url: URL_ },
            steps: [...connected(), call('t'), head(3, 204, 'No Content', [['Content-Type', 'text/event-stream']])],
        },
        {
            id: 'event-data-on-several-lines', client: { url: URL_ },
            steps: [...connected(), call('a'), sseHead(3), chunk(3, `event: message\ndata: {"jsonrpc":"2.0",\ndata: "id":"${uuid(4)}",\ndata:  "result":{"content":[{"type":"text","text":"joined"}]}}\n\n`)],
        },
        {
            id: 'event-data-without-space', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, `data:${JSON.stringify(result(4, content('no space')))}\n\n`),
                chunk(3, `data: ${JSON.stringify(result(4, content('with space')))}\n\n`),
            ],
        },
        {
            // One space after the colon belongs to the field, a second one to the text.
            id: 'event-fields-without-space', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3),
                chunk(3, `event:message\ndata:{"jsonrpc":"2.0",\ndata:"id":"${uuid(4)}","result":\ndata:  {"content":[{"type":"text","text":"joined"}]}}\n\n`),
            ],
        },
        {
            // The last CR stays until the next chunk shows whether an LF follows it.
            id: 'event-stream-with-cr', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, `event: message\rdata: ${JSON.stringify(result(4, content('cr')))}\r\r`),
                chunk(3, ': keep-alive\r\r'), end(3),
            ],
        },
        {
            id: 'event-stream-with-cr-at-the-end', client: { url: URL_ },
            steps: [...connected(), call('a'), sseHead(3), chunk(3, `data: ${JSON.stringify(result(4, content('cr')))}\r\r`), end(3)],
        },
        {
            id: 'event-stream-with-split-cr', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, `event: message\r`), chunk(3, `data: ${JSON.stringify(result(4, content('split cr')))}\r`),
                chunk(3, '\r'), chunk(3, 'data: next\r'),
            ],
        },
        {
            id: 'event-stream-with-mixed-line-ends', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), call('b'), sseHead(3), sseHead(4),
                chunk(3, `event: message\r\ndata: ${JSON.stringify(result(4, content('crlf then cr')))}\r\n\rdata: 1`),
                chunk(4, `data: ${JSON.stringify(result(5, content('lf then cr')))}\n\rdata: 2`),
            ],
        },
        {
            id: 'event-stream-with-crlf', client: { url: URL_ },
            steps: [...connected(), call('a'), sseHead(3), chunk(3, `data: ${JSON.stringify(result(4, content('crlf')))}\r\n\r\n`), end(3)],
        },
        {
            // Each line end arrives in two pieces.
            id: 'event-stream-with-split-crlf', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, `event: message\r`), chunk(3, `\ndata: ${JSON.stringify(result(4, content('split crlf')))}\r`),
                chunk(3, '\n\r'), chunk(3, '\n'),
            ],
        },
        {
            id: 'event-split-anywhere', client: { url: URL_ },
            steps: (() => {
                const text = Buffer.from(`event: message\ndata: ${JSON.stringify(result(4, content('분할 😀 split')))}\n\n`)
                const emoji = text.indexOf(Buffer.from('😀'))
                const hangul = text.indexOf(Buffer.from('분'))
                const cuts = [3, 15, 18, hangul + 1, hangul + 2, emoji + 1, emoji + 3, text.length - 1]
                const parts = cuts.map((cut, index) => text.subarray(index === 0 ? 0 : cuts[index - 1], cut))
                parts.push(text.subarray(cuts[cuts.length - 1]))
                return [...connected(), call('a'), sseHead(3), ...parts.map(part => bytes(3, part))]
            })(),
        },
        {
            id: 'event-null-and-invalid-json-skipped', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3),
                chunk(3, `data: null\n\ndata: {not json\n\ndata: 5\n\n${event(result(4, content('after junk')))}`),
            ],
        },
        {
            id: 'event-without-blank-line-dropped-at-end', client: { url: URL_ },
            steps: [...connected(), call('a'), sseHead(3), chunk(3, `data: ${JSON.stringify(result(4, content('unterminated')))}\n`), end(3)],
        },
        {
            id: 'event-stream-with-bom', client: { url: URL_ },
            steps: [...connected(), call('a'), sseHead(3), bytes(3, Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from(event(result(4, content('bom'))))]))],
        },
        {
            id: 'ping-on-response-stream-holds-later-events', client: { url: URL_, },
            steps: [
                ...connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]), call('a'), sseHead(3),
                chunk(3, `${event({ jsonrpc: '2.0', id: 'ping-1', method: 'ping' })}${event(result(4, content('after ping')))}`),
                accepted(4),
            ],
        },
        {
            id: 'ping-repeated-id-answered-once', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, event({ jsonrpc: '2.0', id: 9, method: 'ping' })), accepted(4),
                chunk(3, event({ jsonrpc: '2.0', id: 9, method: 'ping' })), chunk(3, event({ jsonrpc: '2.0', id: '9', method: 'ping' })), accepted(5),
                chunk(3, event(result(4, content('done')))),
            ],
        },
        {
            // `-0` is the id `0` already answered.
            id: 'ping-negative-zero-id-is-zero', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, event({ jsonrpc: '2.0', id: 0, method: 'ping' })), accepted(4),
                chunk(3, 'data: {"jsonrpc":"2.0","id":-0,"method":"ping"}\n\n'), chunk(3, event(result(4, content('done')))),
            ],
        },
        {
            id: 'ping-reply-fails-and-stream-goes-on', client: { url: URL_ },
            steps: [
                ...connected(), call('a'), sseHead(3), chunk(3, `${event({ jsonrpc: '2.0', id: 'ping-2', method: 'ping' })}${event(result(4, content('still here')))}`),
                fail(4, 'fetch failed'),
            ],
        },
        {
            // The lost session ends the stream that a list waits on, and the call is sent again on a new session.
            id: 'session-404-connects-again', client: { url: URL_ },
            steps: [
                ...connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]), start('l', 'listTools'), sseHead(3),
                chunk(3, ': open\n\n'), call('t'), head(4, 404, 'Not Found', [['Content-Type', 'application/json']]),
                ...answerJson(5, result(6, serverInfo), [['Mcp-Session-Id', 'session-2']]), accepted(6), ...answerJson(7, result(8, content('retried'))),
            ],
        },
        {
            id: 'session-404-for-two-calls-connects-once', client: { url: URL_ },
            steps: [
                ...connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]), call('a', { text: 'first' }), call('b', { text: 'second' }),
                head(3, 404, 'Not Found'), head(4, 404, 'Not Found'),
                ...answerJson(5, result(6, serverInfo), [['Mcp-Session-Id', 'session-2']]), accepted(6),
                ...answerJson(7, result(8, content('first again'))), ...answerJson(8, result(9, content('second again'))),
            ],
        },
        {
            // The other call's new session is kept: only the refused call goes again.
            id: 'session-404-after-another-call-connected', client: { url: URL_ },
            steps: [
                ...connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]), call('a', { text: 'first' }), call('b', { text: 'second' }),
                head(3, 404, 'Not Found'), ...answerJson(5, result(6, serverInfo), [['Mcp-Session-Id', 'session-2']]), accepted(6),
                head(4, 404, 'Not Found'), ...answerJson(7, result(8, content('first again'))), ...answerJson(8, result(9, content('second again'))),
            ],
        },
        {
            id: 'session-404-twice-is-an-error', client: { url: URL_ },
            steps: [
                ...connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]), call('t'), head(3, 404, 'Not Found'),
                ...answerJson(4, result(5, serverInfo), [['Mcp-Session-Id', 'session-2']]), accepted(5),
                head(6, 404, 'Not Found', [['Content-Type', 'text/plain']]),
            ],
        },
        {
            id: 'session-404-and-the-server-is-gone', client: { url: URL_ },
            steps: [
                ...connected('c', serverInfo, [['Mcp-Session-Id', 'session-1']]), call('t'), head(3, 404, 'Not Found'), fail(4, 'connection refused'),
            ],
        },
        {
            // The notification that ends the handshake goes again without another handshake.
            id: 'session-404-for-the-notification', client: { url: URL_ },
            steps: [
                start('c', 'connect'), ...answerJson(1, result(2, serverInfo), [['Mcp-Session-Id', 'session-1']]), head(2, 404, 'Not Found'), accepted(3),
            ],
        },
        {
            id: 'call-404-without-session-is-not-repeated', client: { url: URL_ },
            steps: [...connected(), call('t'), head(3, 404, 'Not Found', [['Content-Type', 'text/plain']])],
        },
        {
            // An error status with a JSON body that names no error.
            id: 'call-tool-status-without-result', client: { url: URL_ },
            steps: [...connected(), call('t'), head(3, 503, 'Service Unavailable', [['Content-Type', 'application/json']]), ...json(3, { status: 'busy' })],
        },
        {
            id: 'close-aborts-response-streams', client: { url: URL_ },
            steps: [
                ...connected(), start('l', 'listTools'), sseHead(3), chunk(3, event(result(4, { tools: [echo] }))),
                start('x', 'close'), start('again', 'listTools'),
            ],
        },
        {
            id: 'close-ends-calls-in-flight', client: { url: URL_ },
            steps: [
                ...connected(), call('waiting', { text: 'no head' }), call('streaming', { text: 'no answer' }), sseHead(4), call('reading', { text: 'half a body' }),
                jsonHead(5), chunk(5, '{"jsonrpc":"2.0",'), start('x', 'close'), call('late'),
            ],
        },
        {
            id: 'close-during-connect', client: { url: URL_ },
            steps: [start('c', 'connect'), start('x', 'close'), start('again', 'connect')],
        },
        {
            id: 'url-with-credentials-never-sends', client: { url: 'https://user:secret@mcp.synthetic.test/mcp' },
            steps: [start('c', 'connect')],
        },
        { id: 'url-ipv6', client: { url: 'https://[::1]:8443/mcp' }, steps: connected() },
        { id: 'url-dot-segments-and-numeric-host', client: { url: 'http://0x7f.1:8808/a/../mcp' }, steps: connected() },
    ]
}

// ---------------------------------------------------------------------------------------------------------------------
// HTTP with a server-sent event stream (2024-11-05): the initialize request answers 404, the client opens the event
// stream, reads the message endpoint from it and posts to that endpoint; answers arrive on the event stream.

const legacyOpen = (endpoint = '/messages?session=abc', status = 404) => [
    head(1, status, 'Refused', [['Content-Type', 'text/plain']]), sseHead(2), chunk(2, event(endpoint, 'endpoint')),
]
const legacyConnected = (op = 'c', info = serverInfo) => [
    start(op, 'connect'), ...legacyOpen(), accepted(3), chunk(2, event(result(3, info))), accepted(4),
]

function legacy() {
    const call = (op, args = { text: 'hello' }, name = 'echo') => start(op, 'callTool', { name, args })
    return [
        { id: 'legacy-connect', client: { url: LEGACY }, steps: legacyConnected() },
        {
            id: 'legacy-connect-after-405', client: { url: LEGACY },
            steps: [start('c', 'connect'), ...legacyOpen('/messages?session=abc', 405), accepted(3), chunk(2, event(result(3, serverInfo))), accepted(4)],
        },
        {
            id: 'legacy-crlf-events', client: { url: LEGACY },
            steps: [
                start('c', 'connect'), head(1, 404, 'Not Found'), sseHead(2), chunk(2, 'event: endpoint\r\ndata: /messages\r\n\r\n'), accepted(3),
                chunk(2, `event: message\r\ndata: ${JSON.stringify(result(3, serverInfo))}\r\n\r\n`), accepted(4),
            ],
        },
        {
            id: 'legacy-cr-events-without-space', client: { url: LEGACY },
            steps: [
                start('c', 'connect'), head(1, 404, 'Not Found'), sseHead(2), chunk(2, 'event:endpoint\rdata:/messages?session=cr\r\r'), chunk(2, ':\r'), accepted(3),
                chunk(2, `\rdata:${JSON.stringify(result(3, serverInfo))}\r\r`), chunk(2, ':'), accepted(4),
            ],
        },
        {
            id: 'legacy-origin-keeps-port', client: { url: 'http://127.0.0.1:9000/mcp/sse?key=1' },
            steps: [start('c', 'connect'), ...legacyOpen('/messages/?session_id=x%20y'), accepted(3), chunk(2, event(result(3, serverInfo))), accepted(4)],
        },
        {
            id: 'legacy-list-and-call-out-of-order', client: { url: LEGACY },
            steps: [
                ...legacyConnected(), start('l', 'listTools'), call('t'), accepted(5), accepted(6),
                chunk(2, `${event(result(6, content('called')))}${event(result(5, { tools: [echo] }))}`),
            ],
        },
        {
            id: 'legacy-error-status-becomes-rpc-error', client: { url: LEGACY },
            steps: [...legacyConnected(), call('t', { text: 'x', n: [1, 2] }), head(5, 500, 'Internal Server Error', [['Content-Type', 'text/plain']])],
        },
        {
            id: 'legacy-401-fails-handshake', client: { url: LEGACY },
            steps: [start('c', 'connect'), ...legacyOpen(), head(3, 401, 'Unauthorized')],
        },
        {
            id: 'legacy-stream-refused', client: { url: LEGACY },
            steps: [start('c', 'connect'), head(1, 404, 'Not Found'), head(2, 503, 'Service Unavailable')],
        },
        {
            id: 'legacy-stream-throws', client: { url: LEGACY },
            steps: [start('c', 'connect'), head(1, 404, 'Not Found'), fail(2, 'connection refused')],
        },
        {
            id: 'legacy-blank-endpoint-waits', client: { url: LEGACY },
            steps: [start('c', 'connect'), head(1, 404, 'Not Found'), sseHead(2), chunk(2, 'event: endpoint\ndata: \n\n')],
        },
        {
            id: 'legacy-ping-answered-at-endpoint', client: { url: LEGACY },
            steps: [...legacyConnected(), chunk(2, event({ jsonrpc: '2.0', id: 'srv-ping', method: 'ping' })), accepted(5)],
        },
        {
            id: 'legacy-post-throws', client: { url: LEGACY },
            steps: [...legacyConnected(), call('t'), fail(5, 'fetch failed')],
        },
        {
            id: 'legacy-close-ends-the-stream', client: { url: LEGACY },
            steps: [...legacyConnected(), call('t'), accepted(5), start('x', 'close'), start('again', 'connect')],
        },
        {
            id: 'legacy-close-while-the-stream-opens', client: { url: LEGACY },
            steps: [start('c', 'connect'), head(1, 404, 'Not Found'), start('x', 'close')],
        },
        {
            id: 'legacy-concurrent-connects-share-the-stream', client: { url: LEGACY },
            steps: [start('a', 'connect'), start('b', 'connect'), ...legacyOpen(), accepted(3), chunk(2, event(result(3, serverInfo))), accepted(4)],
        },
        {
            id: 'legacy-stream-ends-before-endpoint', client: { url: LEGACY },
            steps: [start('c', 'connect'), head(1, 404, 'Not Found'), sseHead(2), chunk(2, ': hello\n\n'), end(2)],
        },
        {
            id: 'legacy-stream-fails-before-endpoint', client: { url: LEGACY },
            steps: [start('c', 'connect'), head(1, 404, 'Not Found'), sseHead(2), fail(2, 'network changed')],
        },
        {
            // The calls that wait on the stream end with it, and the next one opens another.
            id: 'legacy-stream-ends-and-next-call-connects-again', client: { url: LEGACY },
            steps: [
                ...legacyConnected(), call('a', { text: 'first' }), accepted(5), call('b', { text: 'second' }), end(2), accepted(6),
                call('c2', { text: 'third' }), head(7, 404, 'Not Found'), sseHead(8), chunk(8, event('/messages?session=next', 'endpoint')),
                accepted(9), chunk(8, event(result(8, serverInfo))), accepted(10), accepted(11), chunk(8, event(result(10, content('on the next stream')))),
            ],
        },
        {
            // The server forgot the session of the endpoint.
            id: 'legacy-endpoint-404-connects-again', client: { url: LEGACY },
            steps: [
                ...legacyConnected(), call('t'), head(5, 404, 'Not Found'), head(6, 404, 'Not Found'), sseHead(7),
                chunk(7, event('/messages?session=next', 'endpoint')), accepted(8), chunk(7, event(result(7, serverInfo))), accepted(9),
                accepted(10), chunk(7, event(result(9, content('retried')))),
            ],
        },
        {
            id: 'legacy-initialize-404-fails-handshake', client: { url: LEGACY },
            steps: [start('c', 'connect'), ...legacyOpen(), head(3, 404, 'Not Found')],
        },
        {
            // The endpoint is appended to the origin, and `fetch` serializes the dot segments away.
            id: 'legacy-endpoint-dot-segments', client: { url: LEGACY },
            steps: [
                start('c', 'connect'), ...legacyOpen('/a/../messages?session=abc'), accepted(3), chunk(2, event(result(3, serverInfo))), accepted(4),
                start('l', 'listTools'), accepted(5), chunk(2, event(result(5, { tools: [echo] }))),
                chunk(2, event({ jsonrpc: '2.0', id: 'srv-ping', method: 'ping' })), accepted(6),
            ],
        },
    ]
}

// ---------------------------------------------------------------------------------------------------------------------
// Authorization: a 401 to initialize without a token starts it.

const discovery = {
    authorization_endpoint: 'https://auth.synthetic.test/authorize',
    token_endpoint: 'https://auth.synthetic.test/token',
    registration_endpoint: 'https://auth.synthetic.test/register',
}
const registered = { client_id: 'client-1', client_secret: 'secret-1' }
const unauthorized = request => head(request, 401, 'Unauthorized', [['Content-Type', 'text/plain']])

// Steps after the 401 up to the prompt: load 1 is empty, discovery is request 2, registration request 3.
const toPrompt = (found = discovery, client = registered) => [
    { refresh: { load: 1, record: null } }, ...answerJson(2, found), head(3, 201, 'Created', [['Content-Type', 'application/json']]), ...json(3, client),
]
// The state the client sends is its fifth draw: the client, initialize, both halves of the verifier, then the state.
const SENT_STATE = uuid(5)
const helper = (request, payload = { code: 'auth-code-1', state: SENT_STATE }) => answerJson(request, { success: true, payload })
const storedRecord = (changed = {}) => ({ url: URL_, clientId: 'client-1', clientSecret: 'secret-1', refreshToken: 'refresh-1', tokenUrl: 'https://auth.synthetic.test/token', ...changed })

function oauth() {
    return [
        {
            id: 'oauth-full-flow', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: 'synthetic-code' } },
                ...helper(4), ...answerJson(5, { access_token: 'token-1', refresh_token: 'refresh-1', token_type: 'Bearer' }),
                ...answerJson(6, result(6, serverInfo)), accepted(7),
            ],
        },
        {
            id: 'oauth-discovery-defaults', client: { url: 'https://mcp.synthetic.test:8443/mcp' },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, head(2, 404, 'Not Found'),
                head(3, 201, 'Created', [['Content-Type', 'application/json']]), ...json(3, { client_id: 42 }),
            ],
        },
        {
            id: 'oauth-discovery-keeps-query-and-fragment', client: { url: 'https://mcp.synthetic.test/tenant/mcp?tenant=a%20b&x=1#frag' },
            steps: [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, fail(2, 'fetch failed')],
        },
        {
            id: 'oauth-registration-refused', client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, ...answerJson(2, discovery), head(3, 200, 'OK')],
        },
        {
            id: 'oauth-auth-url-replaces-query', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1),
                ...toPrompt({ ...discovery, authorization_endpoint: 'https://auth.synthetic.test/authorize?client_id=old&x=a+b&y=%7E~&scope=all&client_id=dup#top' }, { client_id: 'client 1/é' }),
            ],
        },
        {
            id: 'oauth-helper-refuses', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: '' } },
                ...answerJson(4, { success: false, message: 'expired' }),
            ],
        },
        {
            id: 'oauth-helper-not-json', client: { url: URL_ }, engine: ['c'],
            steps: [start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: 'code' } }, ...answerJson(4, 'Bad gateway')],
        },
        ...[
            // The code of a login the client did not start is never exchanged.
            ['oauth-state-of-another-login', { success: true, payload: { code: 'auth-code-1', state: uuid(9) } }],
            ['oauth-state-with-trailing-space', { success: true, payload: { code: 'auth-code-1', state: `${SENT_STATE} ` } }],
            ['oauth-state-missing', { success: true, payload: { code: 'auth-code-1' } }],
            ['oauth-state-null', { success: true, payload: { code: 'auth-code-1', state: null } }],
            ['oauth-state-in-a-list', { success: true, payload: { code: 'auth-code-1', state: [SENT_STATE] } }],
            ['oauth-state-with-null-payload', { success: true, payload: null }],
            ['oauth-state-without-payload', { success: true }],
            ['oauth-state-with-text-payload', { success: true, payload: 'auth-code-1' }],
        ].map(([id, answer]) => ({
            id, client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: 'synthetic-code' } }, ...answerJson(4, answer)],
        })),
        {
            id: 'oauth-token-refused', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: '코드 & =' } },
                ...helper(4, { state: SENT_STATE }), head(5, 400, 'Bad Request', [['Content-Type', 'application/json']]),
            ],
        },
        {
            id: 'oauth-token-without-refresh-token', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(discovery, { client_id: 'client-2' }), { answer: { prompt: 1, text: 'code' } },
                ...helper(4), ...answerJson(5, { access_token: 'token-2' }), ...answerJson(6, result(6, serverInfo)), accepted(7),
            ],
        },
        {
            id: 'oauth-refresh-gives-a-token', client: { url: URL_, mayLogin: false },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord({ clientSecret: 'secret 1', refreshToken: 'refresh+1' }) } },
                ...answerJson(2, { access_token: 'refreshed', refresh_token: 'refresh+1' }), ...answerJson(3, result(3, serverInfo)), accepted(4),
            ],
        },
        {
            id: 'oauth-refresh-replaces-the-refresh-token', client: { url: URL_, mayLogin: false },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord() } },
                ...answerJson(2, { access_token: 'refreshed', refresh_token: 'refresh-2' }), ...answerJson(3, result(3, serverInfo)), accepted(4),
            ],
        },
        {
            id: 'oauth-refresh-refused-runs-full-flow', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord() } },
                head(2, 400, 'Bad Request', [['Content-Type', 'application/json']]), fail(3, 'fetch failed'),
            ],
        },
        {
            id: 'oauth-refresh-without-access-token-runs-full-flow', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord() } },
                ...answerJson(2, { access_token: '', refresh_token: 'refresh-2' }), fail(3, 'fetch failed'),
            ],
        },
        {
            // A login whose server gave no refresh token leaves a record without one.
            id: 'oauth-record-without-refresh-token-runs-full-flow', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: { url: URL_, clientId: 'client-1', clientSecret: 'secret-1', tokenUrl: 'https://auth.synthetic.test/token' } } },
                fail(2, 'fetch failed'),
            ],
        },
        {
            // The new token is refused too, so the refresh token is not used a second time.
            id: 'oauth-refreshed-token-refused', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord() } }, ...answerJson(2, { access_token: 'refreshed' }),
                unauthorized(3), unauthorized(4), fail(5, 'fetch failed'),
            ],
        },
        {
            id: 'oauth-refresh-fetch-throws', client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord() } }, fail(2, 'fetch failed')],
        },
        {
            id: 'oauth-login-not-allowed', client: { url: URL_, mayLogin: false },
            steps: [start('c', 'connect'), start('t', 'callTool', { name: 'echo', args: {} }), unauthorized(1), { refresh: { load: 1, record: null } }],
        },
        {
            id: 'oauth-close-during-refresh-lookup', client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), start('x', 'close'), { refresh: { load: 1, record: storedRecord() } }],
        },
        {
            id: 'oauth-close-during-discovery', client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, start('x', 'close')],
        },
        {
            id: 'oauth-close-during-registration', client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, ...answerJson(2, discovery), start('x', 'close')],
        },
        {
            // The code entered after the client stopped is not used.
            id: 'oauth-close-during-prompt', client: { url: URL_ }, engine: ['c'],
            steps: [start('c', 'connect'), unauthorized(1), ...toPrompt(), start('x', 'close'), { answer: { prompt: 1, text: 'synthetic-code' } }],
        },
        {
            id: 'oauth-token-401-clears-token-and-starts-again', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: 'code' } },
                ...helper(4), ...answerJson(5, { access_token: 'token-1', refresh_token: 'refresh-1' }), unauthorized(6), unauthorized(7),
            ],
        },
        {
            // A 401 to a call while a token is set ends the session; the refresh token gives the next token.
            id: 'oauth-call-401-uses-the-refresh-token', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: 'synthetic-code' } },
                ...helper(4), ...answerJson(5, { access_token: 'token-1', refresh_token: 'refresh-1', token_type: 'Bearer' }),
                ...answerJson(6, result(6, serverInfo)), accepted(7),
                start('t', 'callTool', { name: 'echo', args: { text: 'hello' } }), unauthorized(8), unauthorized(9), { refresh: { load: 2, record: storedRecord() } },
                ...answerJson(10, { access_token: 'token-2' }), ...answerJson(11, result(10, serverInfo)), accepted(12), ...answerJson(13, result(12, content('retried'))),
            ],
        },
        {
            id: 'oauth-call-401-without-login', client: { url: URL_, mayLogin: false },
            steps: [
                start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: storedRecord() } }, ...answerJson(2, { access_token: 'token-1' }),
                ...answerJson(3, result(3, serverInfo)), accepted(4),
                start('t', 'callTool', { name: 'echo', args: { text: 'hello' } }), unauthorized(5), unauthorized(6), { refresh: { load: 2, record: null } },
            ],
        },
        {
            id: 'oauth-token-outside-latin1-fails-requests', client: { url: URL_ },
            steps: [
                start('c', 'connect'), unauthorized(1), ...toPrompt(), { answer: { prompt: 1, text: 'code' } },
                ...helper(4), ...answerJson(5, { access_token: '토큰' }),
            ],
        },
        {
            id: 'oauth-registration-endpoint-missing', client: { url: URL_ }, engine: ['c'],
            steps: [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, ...answerJson(2, { authorization_endpoint: 'https://auth.synthetic.test/authorize' })],
        },
        ...oauthUrls(),
    ]
}

// Endpoint and stored `tokenUrl` forms: `fetch` serializes what `new URL` accepts, refuses a scheme it does not fetch
// and reads a `data:` URL itself; the authorization URL is opened as `new URL` serializes it, whatever its scheme.
function oauthUrls() {
    const token = { access_token: 'token-1', refresh_token: 'refresh-1', token_type: 'Bearer' }
    const fullFlow = found => [
        start('c', 'connect'), unauthorized(1), ...toPrompt(found), { answer: { prompt: 1, text: 'synthetic-code' } },
        ...helper(4), ...answerJson(5, token), ...answerJson(6, result(6, serverInfo)), accepted(7),
    ]
    const toToken = found => [start('c', 'connect'), unauthorized(1), ...toPrompt(found), { answer: { prompt: 1, text: 'synthetic-code' } }, ...helper(4)]
    const toRegistration = found => [start('c', 'connect'), unauthorized(1), { refresh: { load: 1, record: null } }, ...answerJson(2, found)]
    const stored = tokenUrl => ({ refresh: { load: 1, record: storedRecord({ tokenUrl }) } })
    const refreshed = tokenUrl => [
        start('c', 'connect'), unauthorized(1), stored(tokenUrl), ...answerJson(2, { access_token: 'refreshed' }),
        ...answerJson(3, result(3, serverInfo)), accepted(4),
    ]
    const dataToken = `data:application/json,${JSON.stringify(token)}`
    return [
        { id: 'oauth-registration-endpoint-dot-segments', client: { url: URL_ }, steps: [start('c', 'connect'), unauthorized(1), ...toPrompt({ ...discovery, registration_endpoint: 'https://auth.synthetic.test/a/../register' })] },
        { id: 'oauth-registration-endpoint-host-space', client: { url: URL_ }, engine: ['c'], steps: toRegistration({ ...discovery, registration_endpoint: 'https://auth synthetic.test/register' }) },
        { id: 'oauth-registration-endpoint-relative', client: { url: URL_ }, engine: ['c'], steps: toRegistration({ ...discovery, registration_endpoint: '/register' }) },
        { id: 'oauth-authorize-ipv6', client: { url: URL_ }, steps: [start('c', 'connect'), unauthorized(1), ...toPrompt({ ...discovery, authorization_endpoint: 'https://[::1]:8443/authorize' })] },
        { id: 'oauth-authorize-javascript', client: { url: URL_ }, steps: [start('c', 'connect'), unauthorized(1), ...toPrompt({ ...discovery, authorization_endpoint: 'javascript:alert(1)' })] },
        { id: 'oauth-authorize-custom-scheme', client: { url: URL_ }, steps: [start('c', 'connect'), unauthorized(1), ...toPrompt({ ...discovery, authorization_endpoint: 'myapp://auth/authorize' })] },
        { id: 'oauth-authorize-credentials', client: { url: URL_ }, steps: [start('c', 'connect'), unauthorized(1), ...toPrompt({ ...discovery, authorization_endpoint: 'https://user:pw@auth.synthetic.test/authorize' })] },
        { id: 'oauth-authorize-invalid', client: { url: URL_ }, engine: ['c'], steps: [start('c', 'connect'), unauthorized(1), ...toPrompt({ ...discovery, authorization_endpoint: 'not a url' })] },
        { id: 'oauth-token-endpoint-dot-segment', client: { url: URL_ }, steps: fullFlow({ ...discovery, token_endpoint: 'https://auth.synthetic.test/./token' }) },
        { id: 'oauth-token-endpoint-data', client: { url: URL_ }, steps: fullFlow({ ...discovery, token_endpoint: dataToken }) },
        { id: 'oauth-token-endpoint-refused-scheme', client: { url: URL_ }, engine: ['c'], steps: toToken({ ...discovery, token_endpoint: 'myapp://auth/token' }) },
        { id: 'oauth-token-endpoint-punycode-invalid', client: { url: URL_ }, engine: ['c'], steps: toToken({ ...discovery, token_endpoint: 'https://xn--a.synthetic.test/token' }) },
        { id: 'oauth-refresh-url-missing-slashes', client: { url: URL_ }, steps: refreshed('https:auth.synthetic.test/token') },
        { id: 'oauth-refresh-url-backslashes', client: { url: URL_ }, steps: refreshed('https:\\\\auth.synthetic.test\\token') },
        { id: 'oauth-refresh-url-empty-user-info', client: { url: URL_ }, steps: refreshed('https://@auth.synthetic.test/token') },
        { id: 'oauth-refresh-url-ipv6', client: { url: URL_ }, steps: refreshed('https://[::1]:8443/token') },
        { id: 'oauth-refresh-url-non-ascii-host', client: { url: URL_ }, steps: refreshed('https://bücher.synthetic.test/token') },
        { id: 'oauth-refresh-url-numeric-host', client: { url: URL_ }, steps: refreshed('https://0x7f.1:8443/token') },
        { id: 'oauth-refresh-url-dot-segments', client: { url: URL_ }, steps: refreshed('https://auth.synthetic.test/a/../token') },
        { id: 'oauth-refresh-url-non-special', client: { url: URL_ }, engine: ['c'], steps: [start('c', 'connect'), unauthorized(1), stored('myapp://auth/token')] },
        {
            id: 'oauth-refresh-url-data', client: { url: URL_ },
            steps: [start('c', 'connect'), unauthorized(1), stored(dataToken), ...answerJson(2, token), ...answerJson(3, result(3, serverInfo)), accepted(4)],
        },
    ]
}

// ---------------------------------------------------------------------------------------------------------------------
// Stdio: the host spawns the approved command; the client pings until the server answers, first every second, then every
// ten, and runs the handshake over newline-delimited JSON. Draws: 1 the client, then one per ping.

const line = value => `${typeof value === 'string' ? value : JSON.stringify(value)}\n`
const pong = n => ({ stdout: line({ jsonrpc: '2.0', id: uuid(n), result: {} }) })
const stdioConnected = (op = 'c') => [
    start(op, 'connect'), pong(2), { stdout: line(result(3, serverInfo)) },
]

function stdio() {
    const call = (op, args = { text: 'hello' }, name = 'echo') => start(op, 'callTool', { name, args })
    return [
        { id: 'stdio-quiet-server-connects', client: { stdio: STDIO }, steps: stdioConnected() },
        // The start runs once per spawned server; a later connect finds the client and reads its server info.
        { id: 'stdio-connect-twice-handshakes-only', client: { stdio: STDIO }, steps: [...stdioConnected(), start('again', 'connect')] },
        {
            id: 'stdio-notification-during-list', client: { stdio: STDIO },
            steps: [...stdioConnected(), start('l', 'listTools'), { stdout: line(notification) }, { stdout: line(result(5, { tools: [echo] })) }],
        },
        {
            id: 'stdio-late-pong', client: { stdio: STDIO },
            steps: [start('c', 'connect'), { timer: 1 }, pong(2), { timer: 2 }, { stdout: line(result(4, serverInfo)) }, { stdout: line(notification) }],
        },
        {
            // Installing a server can take minutes, during which it answers nothing.
            id: 'stdio-slow-start-pings-less-often', client: { stdio: STDIO },
            steps: [start('c', 'connect'), ...Array.from({ length: 11 }, (_, index) => ({ timer: index + 1 })), pong(12), { stdout: line(result(14, serverInfo)) }],
        },
        {
            id: 'stdio-list-and-call', client: { stdio: STDIO },
            steps: [
                ...stdioConnected(), start('l', 'listTools'), call('t', { text: '안녕 "x"' }),
                { stdout: 'not json\n' }, { stdout: line('null') }, pong(2),
                { stdout: line(result(6, content('called'))) }, { stdout: line(result(5, { tools: [echo] })) },
            ],
        },
        {
            id: 'stdio-call-rpc-error', client: { stdio: STDIO },
            steps: [...stdioConnected(), call('t'), { stdout: line(rpcError(5, { code: -32601, message: 'Method not found' })) }],
        },
        {
            id: 'stdio-primitive-line-during-call', client: { stdio: STDIO },
            steps: [...stdioConnected(), call('t'), { stdout: line('5') }, { stdout: line(result(5, content('ok'))) }],
        },
        {
            id: 'stdio-server-ping-unanswered', client: { stdio: STDIO },
            steps: [...stdioConnected(), { stdout: line({ jsonrpc: '2.0', id: 'srv-1', method: 'ping' }) }, call('t'), { stdout: line(result(5, content('ok'))) }],
        },
        {
            id: 'stdio-close-kills', client: { stdio: STDIO },
            steps: [...stdioConnected(), call('t'), start('l', 'listTools'), start('x', 'close'), { stdout: line(result(5, content('too late'))) }],
        },
    ]
}

write('streamable', streamable())
write('legacy', legacy())
write('oauth', oauth())
write('stdio', stdio())
