import { expect, it } from 'vitest'
import { recordAnthropicSend } from './anthropicOracleSupport'

it('records Anthropic errors, retries, and Stop from real Send', async () => {
    expect(await recordAnthropicSend('owner-response')).toMatch(/^(written|matched)$/)
}, 240_000)
