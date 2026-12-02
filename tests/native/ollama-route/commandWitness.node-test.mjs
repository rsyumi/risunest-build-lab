import { test } from 'node:test'
import assert from 'node:assert/strict'
import { installCommandWitness, hasStatusAfterIssuedProof } from './commandWitness.mjs'

const boundary = handler => {
    const internals = {}
    Object.defineProperty(internals, 'invoke', { value: handler })
    return { internals, witness: installCommandWitness(internals) }
}

test('the witness preserves a readonly native invoke and keeps setup/readback out of product evidence', async () => {
    const result = { phase: 'running', ticket: { epoch: '1', sequence: '2' } }
    const history = { value: { startIndex: 45, messages: [{ data: 'synthetic stored row' }] } }
    const earlier = { value: { startIndex: 12, messages: [{ data: 'synthetic earlier row' }] } }
    const usage = { count: 6, bytes: 72 }
    const invoke = async (command, args) => {
        if (command === 'pds_hypa_embedding_usage') return usage
        if (command === 'pds_read_conversation_window' && args?.startIndex === 12) return earlier
        return command.startsWith('pds_read_conversation') ? history : result
    }
    const { internals, witness } = boundary(invoke)
    witness.begin()
    assert.equal(await witness.inspect('native_generation_status', { ticket: result.ticket }), result)
    assert.equal(await witness.inspect('pds_read_conversation', {}), history)
    assert.equal(await witness.inspect('pds_hypa_embedding_usage', {}), usage)
    assert.throws(() => witness.inspect('pds_read_hypa_embeddings', { keys: ['synthetic'] }), /inspection-command-refused/)
    assert.deepEqual(witness.snapshot().events, [])
    assert.deepEqual(witness.snapshot().conversationReads, { complete: 0, windowed: 0, maxWindowRows: 0, earliestWindowStart: null })
    assert.equal(await witness.invoke('pds_read_conversation', {}), history)
    assert.equal(await witness.invoke('pds_read_conversation_window', {}), history)
    assert.equal(await witness.invoke('pds_read_conversation_window', { startIndex: 12 }), earlier)
    assert.deepEqual(witness.snapshot().conversationReads, { complete: 1, windowed: 2, maxWindowRows: 1, earliestWindowStart: 12 })
    assert.equal(JSON.stringify(witness.snapshot()).includes('synthetic stored row'), false)
    assert.equal(JSON.stringify(witness.snapshot()).includes('synthetic earlier row'), false)
    assert.throws(() => witness.inspect('native_generation_execute', {}), /inspection-command-refused/)
    assert.equal(await witness.invoke('native_generation_execute', { ticket: result.ticket }), result)
    assert.equal(internals.invoke, invoke)
    assert.equal(witness.snapshot().events[0].command, 'native_generation_execute')
    assert.deepEqual(witness.snapshot().events[0].result, result)
    const copy = witness.snapshot()
    copy.events[0].result.phase = 'tampered'
    assert.equal(witness.end().events[0].result.phase, 'running')
})

test('reserve records the ordinary intent and history multiplier without retaining the request', async () => {
    const { witness } = boundary(async () => ({}))
    witness.begin()
    await witness.invoke('native_generation_reserve_ollama', { request: {
        intent: { kind: 'ordinary' }, historyWindow: { multiplier: 2 }, omitted: 'unobserved payload',
    } })
    await witness.invoke('native_generation_reserve_ollama', { request: { intent: { kind: 'ordinary' } } })
    const { events } = witness.end()
    assert.deepEqual(events.map(event => [event.intentKind, event.historyWindowMultiplier]), [['ordinary', 2], ['ordinary', null]])
    assert.equal(JSON.stringify(events).includes('unobserved payload'), false)
})

test('the product stream read exposes its real cursor and delta without an inspection path', async () => {
    const ticket = { epoch: '1', sequence: '2' }
    const update = { sequence: '4', keep: 5, append: ' second', closed: false }
    const { witness } = boundary(async () => update)
    witness.begin()
    assert.throws(() => witness.inspect('native_generation_stream', { ticket, have: '3' }), /inspection-command-refused/)
    assert.equal(await witness.invoke('native_generation_stream', { ticket, have: '3' }), update)
    const { events } = witness.end()
    assert.equal(events.length, 1)
    assert.deepEqual(events[0].streamRequest, { ticket, have: '3' })
    assert.deepEqual(events[0].result, update)
})

test('a cold Send witness blocks the UI tokenizer before startup and keeps native Send available', async () => {
    const calls = []
    const { witness } = boundary(async command => { calls.push(command); return command })
    witness.blockTokenizeBatch()
    await assert.rejects(witness.invoke('tokenize_batch', {}), /Command tokenize_batch not found/)
    witness.begin()
    await assert.rejects(witness.invoke('tokenize_batch', {}), /Command tokenize_batch not found/)
    assert.equal(await witness.invoke('native_generation_execute', {}), 'native_generation_execute')
    assert.deepEqual(calls, ['native_generation_execute'])
    assert.equal(witness.end().events[0].command, 'native_generation_execute')
})

test('plugin exchange reports only a bounded delivery summary and returns the original call to the product', async () => {
    const result = { state: 'call', id: '1', call: { kind: 'replacerBeforeRequest', mode: 'model', messages: ['synthetic prompt'] } }
    const { witness } = boundary(async () => result)
    witness.begin()
    assert.throws(() => witness.inspect('native_generation_host_exchange', {}), /inspection-command-refused/)
    for (let index = 0; index < 9; index++) {
        assert.equal(await witness.invoke('native_generation_host_exchange', { holding: null, answer: 'synthetic answer' }), result)
    }
    const { events, pluginCalls } = witness.end()
    assert.deepEqual(events, [])
    assert.equal(pluginCalls.count, 9)
    assert.deepEqual(pluginCalls.delivered, Array(8).fill({ id: '1', kind: 'replacerBeforeRequest', mode: 'model' }))
    witness.begin()
    assert.deepEqual(witness.end().pluginCalls, { count: 0, delivered: [] })
})

test('before-execute holds the real witness reply until the driver releases it', async () => {
    const nativeReply = { rows: [{ rowHash: 'synthetic-private-witness' }] }
    const { witness } = boundary(async () => nativeReply)
    witness.begin()
    witness.arm('before-execute')
    let returned = false
    const pending = witness.invoke('native_generation_capture_witness', {}).then(value => { returned = true; return value })
    await Promise.resolve()
    assert.equal(witness.snapshot().blocked, 'before-execute')
    assert.equal(returned, false)
    assert.equal(JSON.stringify(witness.snapshot()).includes('synthetic-private-witness'), false)
    assert.throws(() => witness.end(), /unresolved-barrier/)
    witness.resume()
    assert.equal(await pending, nativeReply)
    assert.equal(witness.snapshot().blocked, null)
    witness.end()
})

test('terminal-proof passes Issued evidence and holds only committed terminal output before caller adoption', async () => {
    const issued = { at: 'issued', receipts: { output: null } }
    const terminal = { at: 'completed', receipts: { output: { revision: 9 } } }
    let next = issued
    const { witness } = boundary(async () => next)
    witness.begin()
    witness.arm('terminal-proof')
    assert.equal(await witness.invoke('native_generation_proof', {}), issued)
    assert.equal(witness.snapshot().blocked, null)
    next = terminal
    let returned = false
    const pending = witness.invoke('native_generation_proof', {}).then(value => { returned = true; return value })
    await Promise.resolve()
    assert.equal(witness.snapshot().blocked, 'terminal-proof')
    assert.equal(returned, false)
    assert.deepEqual(witness.snapshot().events.at(-1).result, terminal)
    witness.resume()
    assert.equal(await pending, terminal)
    witness.end()
})

test('a native rejection reaches the product caller and cannot become a resolved witness', async () => {
    const failure = new Error('synthetic native failure')
    const { witness } = boundary(async () => { throw failure })
    witness.begin()
    await assert.rejects(witness.invoke('native_generation_execute', {}), error => error === failure)
    const event = witness.end().events[0]
    assert.equal(event.command, 'native_generation_execute')
    assert.equal(event.state, 'rejected')
    assert.equal(event.result, null)
    assert.ok(event.completionOrder > event.invocationOrder)
})


test('status readiness requires invocation after the Issued proof completes', async () => {
    const proof = Promise.withResolvers()
    const earlyStatus = Promise.withResolvers()
    const laterStatus = Promise.withResolvers()
    const replies = [earlyStatus, laterStatus]
    const { witness } = boundary(command => command === 'native_generation_proof' ? proof.promise : replies.shift().promise)
    witness.begin()
    const pendingProof = witness.invoke('native_generation_proof', {})
    const pendingEarlyStatus = witness.invoke('native_generation_status', {})
    assert.equal(hasStatusAfterIssuedProof(witness.snapshot()), false)
    proof.resolve({ at: 'issued', receipts: { output: null } })
    await pendingProof
    assert.equal(hasStatusAfterIssuedProof(witness.snapshot()), false,
        'A status invoked during the proof does not establish post-proof readiness')
    const pendingLaterStatus = witness.invoke('native_generation_status', {})
    assert.equal(hasStatusAfterIssuedProof(witness.snapshot()), true,
        'A later pending status establishes invocation order without waiting for its reply')
    earlyStatus.resolve({ phase: 'running', dispatch: 'issued' })
    laterStatus.resolve({ phase: 'running', dispatch: 'issued' })
    await Promise.all([pendingEarlyStatus, pendingLaterStatus])
    assert.equal(hasStatusAfterIssuedProof(witness.end()), true)
})

test('a rejected proof cannot establish status readiness', async () => {
    const proof = Promise.withResolvers()
    const { witness } = boundary(command => command === 'native_generation_proof'
        ? proof.promise : Promise.resolve({ phase: 'running', dispatch: 'issued' }))
    witness.begin()
    const pendingProof = witness.invoke('native_generation_proof', {})
    const rejected = assert.rejects(pendingProof, /synthetic proof failure/)
    proof.reject(new Error('synthetic proof failure'))
    await rejected
    await witness.invoke('native_generation_status', {})
    assert.equal(hasStatusAfterIssuedProof(witness.end()), false)
})
