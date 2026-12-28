import { createServer } from 'node:http'

const CONTROL_PREFIX = '/__fixture/'
export const CHAT_COMPLETIONS_PATH = '/v1/chat/completions'
const DEFAULT_REPLY = Object.freeze({ kind: 'completion', content: 'Hello.' })
const CONTROL_HEADERS = {
    'content-type': 'application/json',
    'access-control-allow-origin': '*',
    'access-control-allow-methods': 'GET, POST',
    'access-control-allow-headers': 'content-type',
}

/**
 * A reply entry as the response it produces: a status, headers and the body as an ordered list of segments. A
 * buffered reply has one segment; a held body writes its segments one `step` at a time.
 */
function prepare(entry, secondaryOrigin, primaryOrigin) {
    const kind = entry.kind ?? 'completion'
    const json = (status, value) => ({ status, headers: { 'content-type': 'application/json' }, segments: [Buffer.from(JSON.stringify(value))] })
    let prepared
    if (kind === 'completion') {
        const message = { role: 'assistant', content: entry.content ?? DEFAULT_REPLY.content }
        if (entry.reasoning !== undefined) message.reasoning_content = entry.reasoning
        prepared = json(entry.status ?? 200, {
            id: 'chatcmpl-fixture', object: 'chat.completion', created: 0, model: 'fixture-model',
            choices: [{ index: 0, message, finish_reason: entry.finishReason ?? 'stop' }],
        })
    } else if (kind === 'error') {
        prepared = json(entry.status ?? 400, { error: { message: entry.message ?? 'Synthetic failure.', type: entry.type ?? 'invalid_request_error', param: null, code: null } })
    } else if (kind === 'json') {
        prepared = json(entry.status ?? 200, entry.body)
    } else if (kind === 'text') {
        prepared = { status: entry.status ?? 500, headers: { 'content-type': entry.contentType ?? 'text/plain; charset=utf-8' }, segments: [Buffer.from(entry.body ?? '')] }
    } else if (kind === 'empty') {
        prepared = { status: entry.status ?? 200, headers: { 'content-type': 'application/json' }, segments: [] }
    } else if (kind === 'redirect') {
        const target = entry.to === 'primary' ? primaryOrigin : secondaryOrigin
        prepared = { status: entry.status ?? 307, headers: { location: `${target}${entry.path ?? CHAT_COMPLETIONS_PATH}` }, segments: [] }
    } else {
        throw new Error(`Unknown fixture reply kind: ${kind}`)
    }
    prepared.headers = { ...prepared.headers, ...entry.headers }
    if (entry.segmentBytes !== undefined) {
        const size = entry.segmentBytes
        if (!Number.isSafeInteger(size) || size <= 0) throw new Error('Segment size must be a positive integer')
        const payload = Buffer.concat(prepared.segments)
        prepared.segments = []
        for (let offset = 0; offset < payload.length; offset += size) prepared.segments.push(payload.subarray(offset, offset + size))
    }
    return prepared
}

function validate(entry) {
    if (entry === null || typeof entry !== 'object' || Array.isArray(entry)) throw new Error('A fixture reply is an object')
    prepare(entry, 'http://127.0.0.1:1', 'http://127.0.0.1:1')
    return { ...entry }
}

/**
 * A synthetic OpenAI-compatible chat completions endpoint on the loopback interface, with a second origin it also
 * owns as a redirect target. Every request except a CORS preflight and a control request takes the next reply of the
 * script, or the default reply once the script is empty, whatever its method or path; the caller checks both from
 * the record. It never contacts another host. A reply with `delayMs` leaves that much later than its request arrived.
 *
 * Holding: `hold` keeps later replies back before their status line, `holdBody` sends the status line and a nonempty
 * prefix and keeps the rest, `step` advances each held reply by one part (the status line, then one body segment),
 * and `release` finishes them all.
 *
 * With `control`, a page that cannot reach the test process drives the primary origin over `/__fixture/` (`state`,
 * `hold`, `hold-body`, `step`, `release`, `reply`, `script`, `reset`), which is not counted.
 *
 * @param {{ control?: boolean, corsOrigin?: string }} [options]
 */
export async function startOpenAiFixture({ control = false, corsOrigin } = {}) {
    const host = '127.0.0.1'
    if (corsOrigin !== undefined) {
        const parsed = new URL(corsOrigin)
        if (!['http:', 'https:'].includes(parsed.protocol) || parsed.origin !== corsOrigin) {
            throw new Error('Fixture CORS requires one exact HTTP origin')
        }
    }
    const requests = []
    const preflights = []
    const waiters = []
    const bodyWaiters = []
    // Each held reply: its response, what it sends, whether its status line went out and the next segment.
    const held = []
    const script = []
    let reply = { ...DEFAULT_REPLY }
    let holding = false
    let bodyHold = null
    let aborted = 0
    let refused = 0
    let bodyStarted = 0
    let primaryOrigin = ''
    let secondaryOrigin = ''

    const notify = () => {
        for (const waiter of [...waiters]) {
            if (requests.length >= waiter.count) {
                waiters.splice(waiters.indexOf(waiter), 1)
                waiter.resolve()
            }
        }
    }
    const bodyStart = () => {
        bodyStarted += 1
        for (const waiter of [...bodyWaiters]) {
            if (bodyStarted >= waiter.count) {
                bodyWaiters.splice(bodyWaiters.indexOf(waiter), 1)
                waiter.resolve()
            }
        }
    }
    const clearBodyWaiters = reason => {
        for (const waiter of bodyWaiters.splice(0)) waiter.reject(new Error(reason))
    }

    // A status line sent on its own is flushed at once; otherwise Node holds it until the first body write.
    const writeHead = (entry, flush = false) => {
        if (entry.headSent || entry.response.destroyed) return
        entry.headSent = true
        entry.response.writeHead(entry.prepared.status, entry.prepared.headers)
        if (flush) entry.response.flushHeaders()
    }
    const writeSegment = entry => {
        if (entry.response.destroyed) return
        const segment = entry.prepared.segments[entry.next]
        entry.next += 1
        const first = entry.next === 1
        entry.response.write(segment, error => {
            if (!error && first && !entry.response.destroyed) bodyStart()
        })
    }
    const finish = entry => {
        const index = held.indexOf(entry)
        if (index >= 0) held.splice(index, 1)
        if (entry.response.destroyed || entry.response.writableEnded) return
        writeHead(entry)
        const rest = entry.prepared.segments.slice(entry.next)
        entry.next = entry.prepared.segments.length
        entry.response.end(rest.length ? Buffer.concat(rest) : undefined)
    }
    const respond = response => {
        const next = script.length ? script.shift() : reply
        const entry = { response, prepared: prepare(next, secondaryOrigin, primaryOrigin), headSent: false, next: 0 }
        if (holding) { held.push(entry); return }
        if (bodyHold) {
            const payload = Buffer.concat(entry.prepared.segments)
            if (bodyHold.prefixBytes >= payload.length) throw new Error('Body hold requires a nonempty prefix and remainder')
            entry.prepared.segments = [payload.subarray(0, bodyHold.prefixBytes), payload.subarray(bodyHold.prefixBytes)]
            held.push(entry)
            writeHead(entry)
            writeSegment(entry)
            return
        }
        if (next.delayMs) {
            const timer = setTimeout(() => finish(entry), next.delayMs)
            response.on('close', () => clearTimeout(timer))
            return
        }
        finish(entry)
    }

    const state = () => ({ requestCount: requests.length, heldCount: held.length, abortedCount: aborted,
        bodyStartedCount: bodyStarted, scriptLength: script.length })
    const hold = () => { holding = true; bodyHold = null }
    const holdBody = (prefixBytes = 1) => {
        if (!Number.isSafeInteger(prefixBytes) || prefixBytes <= 0) throw new Error('Body hold requires a nonempty prefix and remainder')
        holding = false
        bodyHold = { prefixBytes }
    }
    const step = () => {
        let advanced = 0
        for (const entry of [...held]) {
            if (entry.response.destroyed || entry.response.writableEnded) continue
            advanced += 1
            if (!entry.headSent) writeHead(entry, true)
            else if (entry.next < entry.prepared.segments.length - 1) writeSegment(entry)
            else finish(entry)
        }
        return advanced
    }
    const release = () => {
        holding = false
        bodyHold = null
        for (const entry of [...held]) finish(entry)
    }
    const setScript = entries => {
        if (!Array.isArray(entries)) throw new Error('A fixture script is an array of replies')
        script.push(...entries.map(validate))
    }

    const controlled = (request, response, json) => {
        const action = request.url.slice(CONTROL_PREFIX.length)
        const answer = (status, body) => {
            response.writeHead(status, CONTROL_HEADERS)
            response.end(body === undefined ? undefined : JSON.stringify(body))
        }
        if (request.method === 'OPTIONS') return answer(204)
        if (request.method === 'GET' && action === 'state') return answer(200, state())
        if (request.method !== 'POST') return answer(404, { error: 'not found' })
        try {
            if (action === 'hold') hold()
            else if (action === 'hold-body') holdBody(json?.prefixBytes)
            else if (action === 'step') step()
            else if (action === 'release') release()
            else if (action === 'reply' && json && typeof json === 'object') reply = validate(json)
            else if (action === 'script' && json && typeof json === 'object') setScript(json.replies)
            else if (action === 'reset') {
                // A held reply would count as dropped after the reset, so the page releases it first.
                if (held.length) return answer(409, { error: 'replies are held' })
                reset()
            } else return answer(404, { error: 'not found' })
        } catch (error) {
            return answer(400, { error: error.message })
        }
        answer(200, state())
    }
    const reset = () => {
        requests.length = 0
        preflights.length = 0
        script.length = 0
        aborted = 0
        refused = 0
        bodyStarted = 0
        holding = false
        bodyHold = null
        clearBodyWaiters('Fixture reset')
        reply = { ...DEFAULT_REPLY }
    }

    const handler = label => (request, response) => {
        response.on('error', () => {})
        const origin = request.headers.origin
        const corsAllowed = corsOrigin !== undefined && origin === corsOrigin
        const isControl = control && label === 'primary' && request.url.startsWith(CONTROL_PREFIX)
        if (!isControl && corsOrigin !== undefined) {
            if (request.method === 'OPTIONS') {
                const requestedHeaders = String(request.headers['access-control-request-headers'] ?? '')
                    .toLowerCase().split(',').map(value => value.trim()).filter(Boolean)
                const requestedMethod = request.headers['access-control-request-method']
                preflights.push({ origin: label, path: request.url, requestedMethod, requestedHeaders, accepted: corsAllowed })
                request.resume()
                if (!corsAllowed) {
                    refused += 1
                    response.writeHead(403, { 'content-type': 'application/json' })
                    response.end(JSON.stringify({ error: 'fixture origin refused' }))
                    return
                }
                response.writeHead(204, {
                    'access-control-allow-origin': corsOrigin,
                    'access-control-allow-methods': requestedMethod ?? 'POST',
                    'access-control-allow-headers': requestedHeaders.join(', '),
                    vary: 'Origin',
                })
                response.end()
                return
            }
            if (origin !== undefined && !corsAllowed) {
                refused += 1
                request.resume()
                response.writeHead(403, { 'content-type': 'application/json' })
                response.end(JSON.stringify({ error: 'fixture origin refused' }))
                return
            }
            if (corsAllowed) {
                response.setHeader('access-control-allow-origin', corsOrigin)
                response.setHeader('vary', 'Origin')
            }
        }
        const chunks = []
        request.on('data', chunk => chunks.push(chunk))
        request.on('end', () => {
            const body = Buffer.concat(chunks)
            const text = body.toString('utf8')
            let json = null
            try { json = JSON.parse(text) } catch { /* the bytes and text stay available */ }
            if (isControl) return controlled(request, response, json)
            const rawHeaders = []
            for (let index = 0; index < request.rawHeaders.length; index += 2) rawHeaders.push([request.rawHeaders[index], request.rawHeaders[index + 1]])
            requests.push({ origin: label, method: request.method, path: request.url, headers: { ...request.headers }, rawHeaders, body, text, json })
            notify()
            try { respond(response) }
            catch (error) {
                response.writeHead(500, { 'content-type': 'application/json' })
                response.end(JSON.stringify({ error: `fixture reply failed: ${error.message}` }))
            }
        })
        response.on('close', () => {
            const index = held.findIndex(entry => entry.response === response)
            if (index >= 0) held.splice(index, 1)
            if (!response.writableEnded) aborted += 1
        })
    }

    const listen = async label => {
        const server = createServer(handler(label))
        await new Promise((resolve, reject) => {
            server.once('error', reject)
            server.listen(0, host, () => { server.removeListener('error', reject); resolve() })
        })
        return server
    }
    const primary = await listen('primary')
    let secondary
    try { secondary = await listen('secondary') }
    catch (error) { await new Promise(resolve => primary.close(resolve)); throw error }
    const url = (server) => `http://${host}:${server.address().port}`
    primaryOrigin = url(primary)
    secondaryOrigin = url(secondary)

    return {
        origin: primaryOrigin,
        port: primary.address().port,
        /** The second origin, which a `redirect` reply points at by default. */
        secondaryOrigin,
        origins: [primaryOrigin, secondaryOrigin],
        /** Every counted request on either origin, in arrival order. */
        requests,
        /** CORS preflights answered when `corsOrigin` is set; they are not counted as requests. */
        preflights,
        get requestCount() { return requests.length },
        /** Replies held back right now, before their status line or within their body. */
        get heldCount() { return held.length },
        /** Requests the client dropped before the reply finished. */
        get abortedCount() { return aborted },
        /** Requests refused for their origin. */
        get refusedCount() { return refused },
        /** Held replies whose first body segment was written while they were still held. */
        get bodyStartedCount() { return bodyStarted },
        /** Replies still waiting in the script. */
        get scriptLength() { return script.length },
        /** Sets the reply used once the script is empty. */
        setReply(next) { reply = validate(next) },
        /** Appends replies that later requests take in order. */
        script: setScript,
        hold,
        holdBody,
        step,
        release,
        /** Resolves once at least `count` requests have arrived. */
        async waitForRequests(count = 1, timeoutMs = 10_000) {
            if (requests.length >= count) return
            await new Promise((resolve, reject) => {
                const timer = setTimeout(() => {
                    waiters.splice(waiters.indexOf(waiter), 1)
                    reject(new Error(`Expected ${count} fixture requests, saw ${requests.length}`))
                }, timeoutMs)
                const waiter = { count, resolve: () => { clearTimeout(timer); resolve() } }
                waiters.push(waiter)
            })
        },
        async waitForBodyStart(count = 1, timeoutMs = 10_000) {
            if (bodyStarted >= count) return
            await new Promise((resolve, reject) => {
                const settle = callback => value => { clearTimeout(timer); callback(value) }
                const waiter = { count, resolve: settle(resolve), reject: settle(reject) }
                const timer = setTimeout(() => {
                    bodyWaiters.splice(bodyWaiters.indexOf(waiter), 1)
                    waiter.reject(new Error(`Expected ${count} started fixture bodies, saw ${bodyStarted}`))
                }, timeoutMs)
                bodyWaiters.push(waiter)
            })
        },
        reset() {
            if (held.length) throw new Error('Replies are held')
            reset()
        },
        async close() {
            holding = false
            bodyHold = null
            clearBodyWaiters('Fixture closed')
            for (const entry of held.splice(0)) entry.response.destroy()
            for (const server of [primary, secondary]) server.closeAllConnections()
            await Promise.all([primary, secondary].map(server => new Promise(resolve => server.close(resolve))))
        },
    }
}
