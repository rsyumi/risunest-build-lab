import { createHash } from 'node:crypto'
import { createServer } from 'node:http'
import { setTimeout as delay } from 'node:timers/promises'
import { pixel } from './fixture.mjs'

/**
 * @typedef {object} Reply
 * @property {string[]} [parts] The text, one streamed event per part. A buffered request gets them joined.
 * @property {number} [delayMs] The pause before every part, or before a buffered reply.
 * @property {number} [holdAfter] Waits for `release()` once this many parts are out. A buffered reply waits at any value.
 * @property {number} [status] An error status, answered with `message` in the endpoint's error shape.
 * @property {string} [message]
 * @property {{ name: string, arguments: object }} [tool] A streamed chat completion that calls this tool instead of answering.
 * @property {boolean} [picture] A buffered Google reply that starts with a picture.
 * @property {number} [cutAfter] Destroys the connection once this many parts are out.
 * @property {string[]} [images] PNG files in base64 behind the text of a buffered Gemini reply.
 * @property {string} [finish] The reason that ends a chat completion. Default `stop`.
 */

const ENDPOINTS = {
    '/v1/chat/completions': {
        type: 'text/event-stream',
        event: text => `data: ${JSON.stringify({ id: 'chatcmpl-app-run', object: 'chat.completion.chunk', created: 0, model: 'app-run',
            choices: [{ index: 0, delta: { content: text }, finish_reason: null }] })}\n\n`,
        end: ({ finish = 'stop' }) => `data: ${JSON.stringify({ id: 'chatcmpl-app-run', object: 'chat.completion.chunk', created: 0, model: 'app-run',
            choices: [{ index: 0, delta: {}, finish_reason: finish }] })}\n\ndata: [DONE]\n\n`,
        whole: (text, { finish = 'stop' }) => ({ id: 'chatcmpl-app-run', object: 'chat.completion', created: 0, model: 'app-run',
            choices: [{ index: 0, message: { role: 'assistant', content: text }, finish_reason: finish }] }),
        error: message => ({ error: { message, type: 'invalid_request_error', param: null, code: null } }),
    },
    '/api/chat': {
        type: 'application/x-ndjson',
        event: text => JSON.stringify({ model: 'app-run', created_at: '2026-01-01T00:00:00Z', message: { role: 'assistant', content: text }, done: false }) + '\n',
        end: () => JSON.stringify({ model: 'app-run', created_at: '2026-01-01T00:00:00Z', message: { role: 'assistant', content: '' }, done: true, done_reason: 'stop' }) + '\n',
        whole: text => ({ model: 'app-run', created_at: '2026-01-01T00:00:00Z', message: { role: 'assistant', content: text }, done: true }),
        error: message => ({ error: message }),
    },
    '/gemini/models/gemini-app-run:generateContent': {
        whole: (text, { images = [] }) => ({ candidates: [{ content: { role: 'model', parts: [{ text },
            ...images.map(data => ({ inlineData: { mimeType: 'image/png', data } }))] }, finishReason: 'STOP' }] }),
        error: message => ({ error: { code: 400, message, status: 'INVALID_ARGUMENT' } }),
    },
}

/** The picture that every image request gets. */
export const picture = pixel(0, 200, 0)

/** A run writes every request down, so a file in one is kept as its hash. */
const hashed = (_, value) => typeof value !== 'string' || value.length < 1e6 ? value : (bytes => ({ sha256: createHash('sha256').update(bytes).digest('hex'), bytes: bytes.length }))(
    Buffer.from(value.slice(value.indexOf(',') + 1), 'base64'))

/** A synthetic provider on the loopback interface. `answer` returns the reply to one parsed chat request. */
export async function startProvider(answer) {
    const requests = []
    let gates = []
    const cors = request => ({
        'access-control-allow-origin': request.headers.origin ?? '*',
        'access-control-allow-headers': request.headers['access-control-request-headers'] ?? '*',
        'access-control-allow-methods': 'GET, POST, OPTIONS',
    })
    const server = createServer(async (request, response) => {
        response.on('error', () => {})
        const begun = Date.now(), chunks = []
        for await (const chunk of request) chunks.push(chunk)
        if (request.method === 'OPTIONS') { response.writeHead(204, cors(request)); response.end(); return }
        const size = chunks.reduce((sum, chunk) => sum + chunk.length, 0)
        let text = Buffer.concat(chunks).toString('utf8')
        let body = null
        try {
            body = JSON.parse(text, size > 4e6 ? hashed : undefined)
            if (size > 4e6) text = JSON.stringify(body)
        } catch { /* recorded as text */ }
        const path = new URL(request.url, 'http://app-run').pathname
        const record = { at: Date.now(), begun, path, streamed: body?.stream === true, body, text, size, headers: request.headers, closed: false, finished: false }
        response.on('close', () => { record.closed = true; record.finished = response.writableFinished })
        requests.push(record)
        const json = (status, value) => {
            response.writeHead(status, { 'content-type': 'application/json', ...cors(request) })
            response.end(JSON.stringify(value))
        }
        if (path === '/v1/embeddings') {
            record.kind = 'embedding'
            const input = Array.isArray(body?.input) ? body.input : [body?.input ?? '']
            json(200, { object: 'list', model: body?.model, data: input.map((value, index) => ({
                object: 'embedding', index, embedding: embed(String(value)),
            })) })
            return
        }
        if (path === '/v1/images/generations') {
            record.kind = 'image'
            json(200, { created: 0, data: [{ b64_json: picture }] })
            return
        }
        if (path === '/mcp') {
            record.kind = 'mcp'
            const results = {
                initialize: { protocolVersion: '2025-03-26', capabilities: { tools: {} }, serverInfo: { name: 'app-run', version: '1.0.0' } },
                ping: {},
                'tools/list': { tools: [{ name: 'depth', description: 'The depth of a synthetic harbour.',
                    inputSchema: { type: 'object', properties: { harbour: { type: 'string' } }, required: ['harbour'] } }] },
                'tools/call': { content: [{ type: 'text', text: `SOUNDED ${body?.params?.arguments?.harbour}` }] },
            }
            if (request.method !== 'POST') json(405, {})
            else if (body?.id === undefined) { response.writeHead(202, cors(request)); response.end() }
            else if (body.method === 'tools/call' && provider.holdTools) { record.held = true; gates.push(() => response.destroy()) }
            else json(200, { jsonrpc: '2.0', id: body.id, ...(results[body.method] ? { result: results[body.method] } : { error: { code: -32601, message: 'Unknown method' } }) })
            return
        }
        if (path.startsWith('/v1beta/models/') && path.endsWith(':generateContent')) {
            const reply = answer(record) ?? {}
            await delay(reply.delayMs ?? 0)
            json(200, { candidates: [{ content: { role: 'model', parts: [...(reply.picture ? [{ inlineData: { mimeType: 'image/png', data: picture } }] : []),
                { text: (reply.parts ?? ['Hello.']).join('') }] }, finishReason: 'STOP', index: 0 }] })
            return
        }
        const endpoint = ENDPOINTS[path]
        if (!endpoint) { json(404, { error: 'not found' }); return }
        /** @type {Reply} */
        const reply = answer(record) ?? {}
        const parts = reply.parts ?? ['Hello.']
        const held = async () => {
            if (reply.holdAfter === undefined) return
            record.held = true
            await new Promise(resolve => gates.push(resolve))
            record.held = false
        }
        if (reply.status) { await delay(reply.delayMs ?? 0); json(reply.status, endpoint.error(reply.message ?? 'Synthetic failure.')); return }
        if (!record.streamed) {
            await delay(reply.delayMs ?? 0)
            await held()
            if (reply.cutAfter !== undefined) { response.destroy(); return }
            if (!response.destroyed) json(200, endpoint.whole(parts.join(''), reply))
            return
        }
        response.writeHead(200, { 'content-type': endpoint.type, 'cache-control': 'no-store', ...cors(request) })
        response.flushHeaders()
        if (reply.tool) {
            const choice = (delta, finish) => `data: ${JSON.stringify({ id: 'chatcmpl-app-run', object: 'chat.completion.chunk', created: 0, model: 'app-run',
                choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`
            response.write(choice({ role: 'assistant', tool_calls: [{ index: 0, id: 'call-app-run', type: 'function',
                function: { name: reply.tool.name, arguments: JSON.stringify(reply.tool.arguments) } }] }, null))
            response.end(`${choice({}, 'tool_calls')}data: [DONE]\n\n`)
            return
        }
        record.sentAt = []
        for (let index = 0; index <= parts.length; index++) {
            if (index === reply.holdAfter) await held()
            if (index === reply.cutAfter) { await delay(200); response.destroy(); return }
            if (response.destroyed) return
            if (index === parts.length) break
            await delay(reply.delayMs ?? 0)
            response.write(endpoint.event(parts[index]))
            record.sent = index + 1
            record.sentAt.push(Date.now())
        }
        response.end(endpoint.end(reply))
    })
    await new Promise((resolve, reject) => {
        server.once('error', reject)
        server.listen(0, '127.0.0.1', resolve)
    })
    const provider = {
        origin: `http://127.0.0.1:${server.address().port}`,
        requests,
        /** Whether the server of the tools leaves every call without an answer. */
        holdTools: false,
        /** Lets the held replies go on, or only the first `count` of them. */
        release(count = gates.length) { for (const open of gates.splice(0, count)) open() },
        async close() {
            for (const open of gates.splice(0)) open()
            server.closeAllConnections()
            await new Promise(resolve => server.close(resolve))
        },
    }
    return provider
}

// Texts that share words get similar vectors.
function embed(text) {
    const vector = new Array(16).fill(0.01)
    for (const word of text.toLowerCase().split(/\W+/)) {
        let hash = 0
        for (const char of word) hash = (hash * 31 + char.charCodeAt(0)) >>> 0
        if (word) vector[hash % vector.length] += 1
    }
    const length = Math.hypot(...vector)
    return vector.map(value => value / length)
}
