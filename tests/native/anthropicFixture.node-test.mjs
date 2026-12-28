import { test } from 'node:test'
import assert from 'node:assert/strict'
import { startAnthropicFixture, MESSAGES_PATH } from './anthropicFixture.mjs'

test('the Anthropic fixture serves scripted failures and its default Messages reply on loopback', { timeout: 5_000 }, async () => {
    const fixture = await startAnthropicFixture()
    try {
        assert.match(fixture.origin, /^http:\/\/127\.0\.0\.1:\d+$/)
        fixture.script([{ kind: 'json', status: 529, body: { error: { type: 'overloaded_error' } } }])
        const body = '{"model":"claude-fixture","messages":[{"role":"user","content":"Hello."}]}'
        const send = () => fetch(fixture.origin + MESSAGES_PATH, {
            method: 'POST', headers: { 'content-type': 'application/json', 'x-api-key': 'synthetic-fixture-key' }, body,
        })
        const overloaded = await send()
        assert.equal(overloaded.status, 529)
        assert.deepEqual(await overloaded.json(), { error: { type: 'overloaded_error' } })
        const reply = await send()
        assert.equal(reply.status, 200)
        assert.deepEqual((await reply.json()).content, [{ type: 'text', text: 'Synthetic reply.' }])
        assert.equal(fixture.requestCount, 2)
        assert.equal(fixture.requests[0].path, MESSAGES_PATH)
        assert.equal(fixture.requests[0].text, body)
        fixture.reset()
        assert.equal(fixture.requestCount, 0)
        assert.deepEqual((await (await send()).json()).content, [{ type: 'text', text: 'Synthetic reply.' }])
    } finally {
        await fixture.close()
    }
})
