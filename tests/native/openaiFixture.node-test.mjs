import { test } from 'node:test'
import assert from 'node:assert/strict'
import { startOpenAiFixture, CHAT_COMPLETIONS_PATH } from './openaiFixture.mjs'

const chat = (fixture, body, init = {}, path = CHAT_COMPLETIONS_PATH) => fetch(`${fixture.origin}${path}`, {
    method: 'POST', headers: { 'content-type': 'application/json', authorization: 'Bearer synthetic-key' }, body: JSON.stringify(body), ...init,
})
const settled = (promise, ms = 50) => Promise.race([promise.then(() => 'settled'), new Promise(resolve => setTimeout(resolve, ms, 'waiting'))])
const until = async (condition) => {
    const deadline = Date.now() + 2_000
    while (!condition() && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 5))
}

test('the OpenAI fixture answers a chat completion and records method, path, headers and body bytes', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        assert.match(fixture.origin, /^http:\/\/127\.0\.0\.1:\d+$/)
        assert.match(fixture.secondaryOrigin, /^http:\/\/127\.0\.0\.1:\d+$/)
        assert.notEqual(fixture.origin, fixture.secondaryOrigin)
        const body = '{"model":"m","messages":[{"role":"user","content":"한글"}]}'
        const response = await chat(fixture, undefined, { body, headers: { 'Content-Type': 'application/json', 'X-Custom': 'one' } })
        assert.equal(response.status, 200)
        assert.deepEqual(await response.json(), { id: 'chatcmpl-fixture', object: 'chat.completion', created: 0, model: 'fixture-model',
            choices: [{ index: 0, message: { role: 'assistant', content: 'Hello.' }, finish_reason: 'stop' }] })
        assert.equal(fixture.requestCount, 1)
        const [request] = fixture.requests
        assert.equal(request.origin, 'primary')
        assert.equal(request.method, 'POST')
        assert.equal(request.path, CHAT_COMPLETIONS_PATH)
        assert.deepEqual(request.body, Buffer.from(body))
        assert.equal(request.text, body)
        assert.deepEqual(request.json, JSON.parse(body))
        assert.equal(request.headers['x-custom'], 'one')
        assert.deepEqual(request.rawHeaders.find(([name]) => name.toLowerCase() === 'x-custom'), ['X-Custom', 'one'])

        // Any method and path takes the next reply; the record says which was used.
        const other = await fetch(`${fixture.origin}/other?x=1`)
        assert.equal(other.status, 200)
        assert.equal(fixture.requests[1].method, 'GET')
        assert.equal(fixture.requests[1].path, '/other?x=1')
        assert.equal(fixture.requests[1].text, '')
        assert.equal(fixture.abortedCount, 0)
    } finally { await fixture.close() }
})

test('the OpenAI fixture answers its script in order, then the default reply', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        assert.throws(() => fixture.script([{ kind: 'unknown' }]), /Unknown fixture reply kind/)
        fixture.script([
            { kind: 'completion', content: 'Thought out.', reasoning: 'Synthetic reasoning.' },
            { kind: 'error', status: 400, message: 'Synthetic bad request.' },
            { kind: 'text', status: 500, body: 'Internal failure' },
            { kind: 'empty' },
            { kind: 'json', status: 200, body: { choices: [] }, headers: { 'x-fixture': 'json' } },
        ])
        assert.equal(fixture.scriptLength, 5)
        const first = await chat(fixture, {})
        assert.deepEqual((await first.json()).choices[0].message, { role: 'assistant', content: 'Thought out.', reasoning_content: 'Synthetic reasoning.' })
        const second = await chat(fixture, {})
        assert.equal(second.status, 400)
        assert.deepEqual(await second.json(), { error: { message: 'Synthetic bad request.', type: 'invalid_request_error', param: null, code: null } })
        const third = await chat(fixture, {})
        assert.equal(third.status, 500)
        assert.equal(third.headers.get('content-type'), 'text/plain; charset=utf-8')
        assert.equal(await third.text(), 'Internal failure')
        const fourth = await chat(fixture, {})
        assert.equal(fourth.status, 200)
        assert.equal(fourth.headers.get('content-type'), 'application/json')
        assert.equal((await fourth.arrayBuffer()).byteLength, 0)
        const fifth = await chat(fixture, {})
        assert.equal(fifth.headers.get('x-fixture'), 'json')
        assert.deepEqual(await fifth.json(), { choices: [] })
        assert.equal(fixture.scriptLength, 0)
        assert.equal((await (await chat(fixture, {})).json()).choices[0].message.content, 'Hello.')
        fixture.setReply({ kind: 'error', status: 401, message: 'Synthetic default failure.' })
        assert.equal((await chat(fixture, {})).status, 401)
        assert.equal((await chat(fixture, {})).status, 401)
        assert.equal(fixture.requestCount, 8)
    } finally { await fixture.close() }
})

test('a redirect reply sends the client to the second origin, which records the follow-up request', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        fixture.script([{ kind: 'redirect', status: 307 }, { kind: 'completion', content: 'Redirected.' }])
        const response = await chat(fixture, { model: 'm' })
        assert.equal(response.status, 200)
        assert.equal((await response.json()).choices[0].message.content, 'Redirected.')
        assert.equal(fixture.requestCount, 2)
        assert.deepEqual(fixture.requests.map(request => [request.origin, request.method, request.path]),
            [['primary', 'POST', CHAT_COMPLETIONS_PATH], ['secondary', 'POST', CHAT_COMPLETIONS_PATH]])
        assert.deepEqual(fixture.requests[1].json, { model: 'm' })

        fixture.script([{ kind: 'redirect', status: 302, to: 'primary', path: '/elsewhere' }])
        const manual = await chat(fixture, {}, { redirect: 'manual' })
        assert.equal(manual.status, 302)
        assert.equal(manual.headers.get('location'), `${fixture.origin}/elsewhere`)
        assert.equal(fixture.requestCount, 3)
    } finally { await fixture.close() }
})

test('a held reply waits before its status line until a step or a release', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        fixture.hold()
        const pending = chat(fixture, {})
        await fixture.waitForRequests(1)
        assert.equal(fixture.heldCount, 1)
        assert.equal(await settled(pending), 'waiting')
        assert.equal(fixture.step(), 1)
        const response = await pending
        assert.equal(response.status, 200)
        const text = response.text()
        assert.equal(await settled(text), 'waiting', 'The body stays held after the status line')
        assert.equal(fixture.step(), 1)
        assert.equal(JSON.parse(await text).choices[0].message.content, 'Hello.')
        assert.equal(fixture.heldCount, 0)
        assert.equal(fixture.step(), 0)

        const later = chat(fixture, {})
        await fixture.waitForRequests(2)
        fixture.release()
        assert.equal((await later).status, 200)
        assert.equal((await chat(fixture, {})).status, 200, 'Release stops holding')
        assert.equal(fixture.heldCount, 0)
        assert.equal(fixture.abortedCount, 0)
    } finally { await fixture.close() }
})

test('a body hold sends a nonempty prefix, steps through segments and never repeats or changes the reply', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        assert.throws(() => fixture.holdBody(0), /nonempty prefix and remainder/)
        assert.throws(() => fixture.holdBody(1.5), /nonempty prefix and remainder/)
        fixture.script([{ kind: 'completion', content: 'Synthetic 한글 reply.' }])
        fixture.holdBody(12)
        const response = await chat(fixture, {})
        assert.equal(response.status, 200)
        const reader = response.body.getReader()
        const prefix = await reader.read()
        await fixture.waitForBodyStart()
        assert.equal(fixture.bodyStartedCount, 1)
        assert.equal(Buffer.from(prefix.value).length, 12)
        const rest = reader.read()
        assert.equal(await settled(rest), 'waiting')
        fixture.setReply({ kind: 'error', status: 500, message: 'Changed later reply' })
        assert.equal(fixture.step(), 1)
        const chunks = [Buffer.from(prefix.value)]
        let next = await rest
        while (!next.done) { chunks.push(Buffer.from(next.value)); next = await reader.read() }
        assert.equal(JSON.parse(Buffer.concat(chunks).toString('utf8')).choices[0].message.content, 'Synthetic 한글 reply.')
        assert.equal(fixture.heldCount, 0)

        // A segmented reply under a plain hold steps one segment at a time.
        fixture.release()
        fixture.setReply({ kind: 'text', status: 200, body: 'abcdef', segmentBytes: 2 })
        fixture.hold()
        const pending = chat(fixture, {})
        await fixture.waitForRequests(2)
        fixture.step()
        const segmented = (await pending).body.getReader()
        const parts = []
        for (let index = 0; index < 3; index++) {
            fixture.step()
            const part = await segmented.read()
            parts.push(Buffer.from(part.value).toString('utf8'))
        }
        assert.equal((await segmented.read()).done, true)
        assert.deepEqual(parts, ['ab', 'cd', 'ef'])
        assert.equal(fixture.bodyStartedCount, 2)
    } finally { await fixture.close() }
})

test('the OpenAI fixture answers each request after its own delay', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        fixture.script([{ content: 'late', delayMs: 200 }, { content: 'early' }])
        const answered = []
        const late = chat(fixture, {}).then(() => answered.push('late'))
        await fixture.waitForRequests(1)
        await chat(fixture, {}).then(() => answered.push('early'))
        await late
        assert.deepEqual(answered, ['early', 'late'])
    } finally { await fixture.close() }
})

test('the OpenAI fixture records a client that drops a held request', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    try {
        fixture.hold()
        const controller = new AbortController()
        const pending = chat(fixture, {}, { signal: controller.signal })
        await fixture.waitForRequests(1)
        controller.abort()
        await assert.rejects(pending)
        await until(() => fixture.abortedCount > 0)
        assert.equal(fixture.abortedCount, 1)
        assert.equal(fixture.heldCount, 0)
        fixture.release()
        assert.equal(fixture.requestCount, 1)
    } finally { await fixture.close() }
})

test('a page drives the OpenAI fixture over uncounted control requests', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture({ control: true })
    const control = async (action, body) => {
        const response = await fetch(`${fixture.origin}/__fixture/${action}`, action === 'state' ? {}
            : { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body ?? {}) })
        assert.equal(response.headers.get('access-control-allow-origin'), '*')
        return { status: response.status, body: await response.json() }
    }
    try {
        assert.equal((await fetch(`${fixture.origin}/__fixture/reply`, { method: 'OPTIONS' })).status, 204)
        assert.equal((await control('reply', { kind: 'nope' })).status, 400)
        await control('script', { replies: [{ kind: 'error', status: 400, message: 'Scripted.' }] })
        assert.equal((await chat(fixture, {})).status, 400)
        await control('reply', { kind: 'text', status: 500, body: 'Default failure' })
        assert.equal((await chat(fixture, {})).status, 500)

        await control('hold')
        const pending = chat(fixture, {})
        await fixture.waitForRequests(3)
        assert.deepEqual((await control('state')).body, { requestCount: 3, heldCount: 1, abortedCount: 0, bodyStartedCount: 0, scriptLength: 0 })
        assert.equal((await control('reset')).status, 409)
        await control('step')
        assert.equal((await pending).status, 500)
        await control('release')
        assert.deepEqual((await control('reset')).body, { requestCount: 0, heldCount: 0, abortedCount: 0, bodyStartedCount: 0, scriptLength: 0 })
        assert.equal((await (await chat(fixture, {})).json()).choices[0].message.content, 'Hello.')
        assert.equal((await control('hold-body', { prefixBytes: 0 })).status, 400)
        assert.equal(fixture.requestCount, 1)
    } finally { await fixture.close() }

    const plain = await startOpenAiFixture()
    try {
        assert.equal((await fetch(`${plain.origin}/__fixture/state`)).status, 200, 'Without control the path is an ordinary request')
        assert.equal(plain.requestCount, 1)
    } finally { await plain.close() }
})

test('optional CORS answers preflights from exactly the supplied origin on both origins and counts only real requests', { timeout: 5_000 }, async () => {
    const origin = 'http://localhost:3000'
    const fixture = await startOpenAiFixture({ corsOrigin: origin })
    const preflight = (target, headers = {}) => fetch(`${target}${CHAT_COMPLETIONS_PATH}`, { method: 'OPTIONS', headers: {
        origin, 'access-control-request-method': 'POST', 'access-control-request-headers': 'authorization,content-type,x-synthetic', ...headers,
    } })
    try {
        for (const target of fixture.origins) {
            const response = await preflight(target)
            assert.equal(response.status, 204)
            assert.equal(response.headers.get('access-control-allow-origin'), origin)
            assert.equal(response.headers.get('access-control-allow-methods'), 'POST')
            assert.equal(response.headers.get('access-control-allow-headers'), 'authorization, content-type, x-synthetic')
        }
        const denied = await preflight(fixture.origin, { origin: 'http://other.invalid' })
        assert.equal(denied.status, 403)
        assert.equal(denied.headers.get('access-control-allow-origin'), null)
        assert.equal((await chat(fixture, {}, { headers: { origin: 'http://other.invalid' } })).status, 403)
        assert.equal(fixture.requestCount, 0)
        assert.equal(fixture.refusedCount, 2)
        assert.deepEqual(fixture.preflights.map(entry => [entry.origin, entry.accepted]), [['primary', true], ['secondary', true], ['primary', false]])
        assert.deepEqual(fixture.preflights[0].requestedHeaders, ['authorization', 'content-type', 'x-synthetic'])

        const accepted = await chat(fixture, {}, { headers: { origin, 'content-type': 'application/json' } })
        assert.equal(accepted.status, 200)
        assert.equal(accepted.headers.get('access-control-allow-origin'), origin)
        assert.equal(fixture.requestCount, 1)
    } finally { await fixture.close() }
    await assert.rejects(() => startOpenAiFixture({ corsOrigin: '*' }))
    await assert.rejects(() => startOpenAiFixture({ corsOrigin: 'https://tauri.localhost/path' }))
})

test('close ends held replies and pending body waits', { timeout: 5_000 }, async () => {
    const fixture = await startOpenAiFixture()
    fixture.holdBody(4)
    const response = await chat(fixture, {})
    const reader = response.body.getReader()
    assert.ok((await reader.read()).value.length > 0)
    await fixture.waitForBodyStart()
    const bodyClosed = assert.rejects(reader.read())
    const waitClosed = assert.rejects(fixture.waitForBodyStart(2), /Fixture closed/)
    await fixture.close()
    await Promise.all([bodyClosed, waitClosed])
    assert.equal(fixture.heldCount, 0)
})
