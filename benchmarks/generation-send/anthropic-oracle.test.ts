import { expect, it } from 'vitest'
import { recordAnthropicSend } from './anthropicOracleSupport'

it('records Anthropic Messages requests and stored replies from real Send', async () => {
    expect(await recordAnthropicSend('send')).toMatch(/^(written|matched)$/)
}, 240_000)

it('records the retrieval caching keep-alive requests after a real Send', async () => {
    expect(await recordAnthropicSend('keepalive')).toMatch(/^(written|matched)$/)
}, 240_000)

it('records Ollama Cloud Messages and chat requests and stored replies from real Send', async () => {
    expect(await recordAnthropicSend('cloud-send')).toMatch(/^(written|matched)$/)
}, 240_000)
