import { startOpenAiFixture } from './openaiFixture.mjs'

export const MESSAGES_PATH = '/v1/messages'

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
