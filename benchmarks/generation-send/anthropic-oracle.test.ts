import { expect, it } from 'vitest'
import { recordAnthropicBodyIntercepters, recordAnthropicSend } from './anthropicOracleSupport'

it('records Anthropic Messages requests and stored replies from real Send', async () => {
    expect(await recordAnthropicSend('send')).toMatch(/^(written|matched)$/)
}, 240_000)

it('records the retrieval caching keep-alive requests after a real Send', async () => {
    expect(await recordAnthropicSend('keepalive')).toMatch(/^(written|matched)$/)
}, 240_000)

it('records the body interceptor rounds of Anthropic Messages from real Send', async () => {
    expect(await recordAnthropicBodyIntercepters()).toMatch(/^(written|matched)$/)
}, 120_000)

it('records Anthropic batch requests, Stop and stored replies from real Send', async () => {
    expect(await recordAnthropicSend('batch-send')).toMatch(/^(written|matched)$/)
}, 240_000)

it('records signed Bedrock requests, failures and stored replies from real Send', async () => {
    expect(await recordAnthropicSend('bedrock-send')).toMatch(/^(written|matched)$/)
}, 240_000)

it('records Ollama Cloud Messages and chat requests and stored replies from real Send', async () => {
    expect(await recordAnthropicSend('cloud-send')).toMatch(/^(written|matched)$/)
}, 240_000)
