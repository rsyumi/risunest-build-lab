import { startOpenAiFixture } from './openaiFixture.mjs'

export const MESSAGES_PATH = '/v1/messages'
export const BATCH_PATH = MESSAGES_PATH + '/batches'
const statusPath = BATCH_PATH + '/msgbatch_fixture'

// The same ordered script drives the loopback fixture and the native Send replay.
export function batchReply(step, payload, status = 200) {
    const path = { create: BATCH_PATH, poll: statusPath, results: statusPath + '/results', cancel: statusPath + '/cancel' }[step]
    if (!path) throw new Error('Unknown batch fixture step')
    return {
        method: step === 'create' || step === 'cancel' ? 'POST' : 'GET', path,
        kind: 'text', status, contentType: status !== 200 ? 'text/plain' : step === 'results' ? 'application/x-ndjson' : 'application/json',
        body: typeof payload === 'string' ? payload : JSON.stringify(payload),
    }
}

/** Anthropic Messages replies on the shared, owned loopback fixture. */
export async function startAnthropicFixture(options) {
    const wire = await startOpenAiFixture(options)
    const message = { kind: 'json', body: {
        id: 'msg-fixture', type: 'message', role: 'assistant', model: 'fixture-claude',
        content: [{ type: 'text', text: 'Synthetic reply.' }], stop_reason: 'end_turn',
        usage: { input_tokens: 10, output_tokens: 4 },
    } }
    const resetWire = wire.reset
    const reset = () => {
        resetWire()
        wire.setReply(message)
    }
    reset()
    return Object.assign(wire, { reset })
}
