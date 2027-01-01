import { test } from 'node:test'
import assert from 'node:assert/strict'
import { installCommandWitness, hasStatusAfterIssuedProof } from './commandWitness.mjs'

const boundary = handler => {
    const internals = {}
    Object.defineProperty(internals, 'invoke', { value: handler })
    return { internals, witness: installCommandWitness(internals) }
}

test('counts completed native script and render stages only for the same session', async () => {
    const { witness } = boundary(async (_command, { reply }) => ({
        step: { kind: reply.kind === 'runScripts' ? 'scriptStep' : 'done' },
    }))
    const resume = (session, kind) => witness.invoke('render_display_resume', { session, reply: { kind } })
    witness.begin()
    await resume(1, 'runScripts')
    await resume(2, 'scripts')
    assert.equal(witness.snapshot().nativeDisplayRows, 0)
    await resume(1, 'scripts')
    assert.equal(witness.end().nativeDisplayRows, 1)
    witness.begin()
    assert.equal(witness.end().nativeDisplayRows, 0)
})

test('stock notification capture is scoped to the synthetic run', async () => {
    const body = { body: 'Synthetic finished reply.' }
    const { witness } = boundary(async () => 'native result')
    assert.equal(await witness.invoke('desktop_notify', body), 'native result')
    witness.begin({ captureNotifications: true })
    assert.equal(await witness.invoke('desktop_notify', body), undefined)
    assert.deepEqual(witness.end().notifications, [body])
    witness.begin()
    assert.deepEqual(witness.snapshot().notifications, [])
    assert.equal(await witness.invoke('desktop_notify', body), 'native result')
    assert.deepEqual(witness.end().notifications, [body])
})

test('all-chats export records only the opted-in job and omits native paths', async () => {
    const request = { kind: 'export-all-chats', characterId: 'synthetic-owner', destination: 'owned.json' }
    const result = { revision: 3, sourceBytes: 44, sourceSha256: 'a'.repeat(64), characterCount: 1,
        presetCount: 0, handoffPath: 'private-handoff.json' }
    const terminal = { kind: 'export-all-chats', state: 'succeeded', result }
    const { witness } = boundary(async command => command === 'native_file_job_start' ? { jobId: 'own-job' } : terminal)
    witness.begin()
    await witness.invoke('native_file_job_start', { request })
    assert.deepEqual(witness.end().allChatsExports, [])
    witness.begin({ captureAllChatsExport: true })
    await witness.invoke('native_file_job_start', { request: { kind: 'export-dataset' } })
    await witness.invoke('native_file_job_start', { request })
    assert.equal(await witness.invoke('native_file_job_status', { jobId: 'unrelated-job' }), terminal)
    assert.equal(witness.snapshot().allChatsExports[0].terminal, null)
    assert.equal(await witness.invoke('native_file_job_status', { jobId: 'own-job' }), terminal)
    assert.deepEqual(witness.end().allChatsExports, [{
        characterId: 'synthetic-owner', requestKind: 'export-all-chats',
        keys: ['characterId', 'destination', 'kind'],
        jobId: 'own-job', terminal: { kind: 'export-all-chats', state: 'succeeded', revision: 3, sourceBytes: 44,
            sourceSha256: 'a'.repeat(64), characterCount: 1, presetCount: 0, hasHandoff: true },
    }])
    witness.begin({ captureAllChatsExport: true })
    await witness.invoke('native_file_job_start', { request: { ...request, kind: 'export-chat', conversationId: 'unselected-chat' } })
    await witness.invoke('native_file_job_status', { jobId: 'own-job' })
    const [single] = witness.end().allChatsExports
    assert.equal(single.requestKind, 'export-chat')
    assert.equal(single.conversationId, 'unselected-chat')
    assert.deepEqual(single.keys, ['characterId', 'conversationId', 'destination', 'kind'])
    assert.equal(Object.hasOwn(single, 'destination'), false)
    witness.begin({ captureAllChatsExport: true })
    await witness.invoke('native_file_job_start', { request: { ...request, kind: 'export-chat-txt',
        conversationId: 'unselected-chat', userName: 'Synthetic speaker' } })
    await witness.invoke('native_file_job_status', { jobId: 'own-job' })
    const [txt] = witness.end().allChatsExports
    assert.equal(txt.requestKind, 'export-chat-txt')
    assert.equal(txt.conversationId, 'unselected-chat')
    assert.equal(txt.userName, 'Synthetic speaker')
    assert.deepEqual(txt.keys, ['characterId', 'conversationId', 'destination', 'kind', 'userName'])
})

test('all-chats import distinguishes a native source descriptor and compatibility byte reads', async () => {
    const request = { kind: 'import-all-chats', characterId: 'synthetic-owner',
        expectedGeneration: 'own-generation', expectedRevision: 3, jobId: 'own-job',
        source: { type: 'desktopPath', path: 'private-owned.json' } }
    const terminal = { kind: 'import-all-chats', state: 'succeeded', result: { revision: 4, characterCount: 1,
        sourceBytes: 44, sourceSha256: 'a'.repeat(64), warningCodes: ['all-chats-compatibility'] } }
    const bytes = new ArrayBuffer(44)
    const { witness } = boundary(async command => {
        if (command === 'native_file_job_start') return { jobId: 'own-job' }
        if (command === 'native_file_job_all_chats_source' || command === 'plugin:fs|read_file') return bytes
        return terminal
    })
    witness.begin({ allChatsImportFilename: 'private-owned.json' })
    await witness.invoke('native_file_job_start', { request })
    await witness.invoke('native_file_job_status', { jobId: 'own-job' })
    assert.equal(witness.snapshot().allChatsSourceReads, 0)
    assert.equal(await witness.invoke('native_file_job_all_chats_source', { jobId: 'own-job' }), bytes)
    assert.equal(await witness.invoke('plugin:fs|read_file', { path: 'C:/unrelated.json' }), bytes)
    assert.equal(witness.snapshot().allChatsPluginReads, 0)
    assert.equal(await witness.invoke('plugin:fs|read_file', { path: 'C:/case/private-owned.json' }), bytes)
    const result = witness.end()
    assert.equal(result.allChatsSourceReads, 1)
    assert.equal(result.allChatsPluginReads, 1)
    assert.deepEqual(result.allChatsImports[0].sourceKeys, ['path', 'type'])
    assert.equal(result.allChatsImports[0].sourceType, 'desktopPath')
    assert.equal(result.allChatsImports[0].requestedJobId, result.allChatsImports[0].jobId)
    assert.deepEqual(result.allChatsImports[0].terminal.warningCodes, ['all-chats-compatibility'])
    assert.deepEqual(result.allChatsImports[0].finalizations, [])
    assert.equal(result.allChatsImports[0].terminal.afterGrant, false)
    assert.equal(JSON.stringify(result).includes('private-owned.json'), false)
})

test('canonical all-chats import observes the activation grant for its staged job', async () => {
    const request = { kind: 'import-all-chats', jobId: 'own-job', expectedRevision: 4 }
    const staged = { kind: 'import-all-chats', state: 'waitingForInput', phase: 'awaiting-activation' }
    const succeeded = { kind: 'import-all-chats', state: 'succeeded', result: { revision: 6 } }
    let status = staged
    const { witness } = boundary(async command => {
        if (command === 'native_file_job_start') return { jobId: 'own-job' }
        if (command === 'native_file_job_status') return status
        return 'requested'
    })
    witness.begin({ allChatsImportFilename: 'owned.json' })
    await witness.invoke('native_file_job_start', { request })
    await witness.invoke('native_file_job_status', { jobId: 'another-job' })
    assert.equal(witness.snapshot().allChatsImports[0].waitingForActivation, false)
    await witness.invoke('native_file_job_status', { jobId: 'own-job' })
    await witness.invoke('native_file_job_finalize', { jobId: 'another-job', expectedRevision: 5 })
    assert.equal(await witness.invoke('native_file_job_finalize', { jobId: 'own-job', expectedRevision: 5 }), 'requested')
    status = succeeded
    await witness.invoke('native_file_job_status', { jobId: 'own-job' })
    const [job] = witness.end().allChatsImports
    assert.deepEqual(job.finalizations, [{ expectedRevision: 5, afterStaging: true, outcome: 'requested' }])
    assert.equal(job.terminal.afterGrant, true)
    assert.equal(job.terminal.revision, 6)
})

test('duplicate witness distinguishes inactive source body reads from copy rendering', async () => {
    const args = { characterId: 'synthetic-character', conversationId: 'source', expectedRevision: 2,
        expectedLibraryIdentity: 'own-library', requestId: 'copy-id' }
    const receipt = { revision: 3, conversationId: args.requestId }
    const { witness } = boundary(async command =>
        command === 'pds_duplicate_chat' ? receipt : { value: { messages: [{ role: 'user' }], startIndex: 0 } })
    witness.begin({ duplicateChatSource: args.conversationId })
    await witness.invoke('pds_read_conversation_window', { query: { conversationId: args.requestId } })
    assert.equal(witness.snapshot().duplicateSourceBodyReads, 0)
    await witness.invoke('pds_read_conversation', { conversationId: args.conversationId })
    await witness.invoke('pds_read_conversation_window', { query: { conversationId: args.conversationId } })
    assert.equal(await witness.invoke('pds_duplicate_chat', args), receipt)
    await witness.invoke('pds_read_conversation_window', { query: { conversationId: args.requestId } })
    assert.deepEqual(witness.snapshot().duplicateDestinationReads, { complete: 0, windowed: 1, maxWindowRows: 1 })
    await witness.invoke('pds_read_conversation', { conversationId: args.requestId })
    const recorded = witness.end()
    assert.equal(recorded.duplicateSourceBodyReads, 2)
    assert.deepEqual(recorded.chatDuplicates, [{ ...args, result: receipt }])
    assert.deepEqual(recorded.duplicateDestinationReads, { complete: 1, windowed: 1, maxWindowRows: 1 })
})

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

test('only product reroll settlement is observed, without the document or unit keys', async () => {
    const ticket = { epoch: '9007199254740993', sequence: '42' }
    const request = { ticket, action: 'commit', document: 'synthetic-page' }
    const reply = { kind: 'projected', revision: 8, affectedUnitKeys: ['synthetic-key'] }
    const { witness } = boundary(async () => reply)
    witness.begin()
    assert.throws(() => witness.inspect('native_generation_finish_reroll', { request }), /inspection-command-refused/)
    assert.equal(await witness.invoke('native_generation_finish_reroll', { request }), reply)
    const { events } = witness.end()
    assert.deepEqual(events.map(event => [event.command, event.state, event.rerollRequest, event.result]), [
        ['native_generation_finish_reroll', 'resolved', { ticket, action: 'commit' }, { kind: 'projected', revision: 8 }],
    ])
})

test('the native input stage records its text, window and reply apart from the generation events', async () => {
    const reply = { kind: 'committed', revision: 4, affectedUnitKeys: ['synthetic-unit'], emotions: [] }
    const { witness } = boundary(async command => {
        if (command === 'native_script_input') return reply
        throw new Error('Synthetic lost reply')
    })
    await witness.invoke('native_script_input', { request: { text: 'before observation' } })
    witness.begin()
    assert.equal(await witness.invoke('native_script_input', { request: { text: 'Synthetic input.', historyWindow: null, omitted: 'unobserved' } }), reply)
    const { inputCalls, events } = witness.end()
    assert.deepEqual(inputCalls, [{ text: 'Synthetic input.', historyWindow: null, state: 'resolved', reply }])
    assert.deepEqual(events, [])
    assert.equal(JSON.stringify(inputCalls).includes('unobserved'), false)
})

test('a body preview is recorded by its reply shape without the key it holds', async () => {
    const body = JSON.stringify({ url: 'https://ollama.com/api/chat', headers: { Authorization: 'Bearer synthetic-preview-key' } })
    const { witness } = boundary(async () => ({ body }))
    witness.begin()
    assert.deepEqual(await witness.invoke('native_generation_preview', { request: { kind: 'body' } }), { body })
    const { events } = witness.end()
    assert.deepEqual(events.map(event => [event.command, event.state, event.previewReply]), [['native_generation_preview', 'resolved', 'body']])
    assert.equal(JSON.stringify(events).includes('synthetic-preview-key'), false)
})

test('reserve-only mode blocks execution and other IPC before and during observation', async () => {
    const forwarded = []
    const { witness } = boundary(async command => { forwarded.push(command) })
    witness.restrictToReservation()
    await assert.rejects(witness.invoke('native_generation_execute', {}), /reservation-only-command-refused/)
    witness.begin()
    await witness.invoke('native_generation_host_init', {})
    await witness.invoke('native_generation_reserve_ollama', {})
    await witness.invoke('native_generation_status', {})
    await witness.invoke('native_generation_cancel', {})
    await assert.rejects(witness.invoke('native_generation_execute', {}), /reservation-only-command-refused/)
    await assert.rejects(witness.invoke('native_request', { url: 'http://127.0.0.1:1', method: 'GET', header: '{}', body: '' }),
        /reservation-only-command-refused/)
    assert.throws(() => witness.inspect('native_generation_execute', {}), /inspection-command-refused/)
    assert.deepEqual(witness.end().events.map(event => event.command), forwarded)
    assert.deepEqual(forwarded, ['native_generation_host_init', 'native_generation_reserve_ollama',
        'native_generation_status', 'native_generation_cancel'])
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
    const input = { state: 'call', id: '1', call: { kind: 'script', mode: 'editinput', text: 'synthetic composer' } }
    const { witness: inputWitness } = boundary(async () => input)
    inputWitness.begin()
    assert.equal(await inputWitness.invoke('native_script_input_host_exchange', { operation: 'synthetic', answer: null }), input)
    assert.deepEqual(inputWitness.end().pluginCalls, { count: 1, delivered: [{ id: '1', kind: 'script', mode: 'editinput' }] })
})

test('before-execute holds the real reservation until the driver releases it, and passes a refused one', async () => {
    const reservation = { ticket: { epoch: '1', sequence: '2' } }
    let nativeReply = { unsupported: 'synthetic-refusal' }
    const { witness } = boundary(async () => nativeReply)
    witness.begin()
    witness.arm('before-execute')
    assert.equal(await witness.invoke('native_generation_reserve_ollama', {}), nativeReply)
    nativeReply = reservation
    let returned = false
    const pending = witness.invoke('native_generation_reserve_ollama', {}).then(value => { returned = true; return value })
    await Promise.resolve()
    assert.equal(witness.snapshot().blocked, 'before-execute')
    assert.equal(returned, false)
    assert.deepEqual(witness.snapshot().events.at(-1).result, reservation, 'the driver reads the ticket while Send waits')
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
