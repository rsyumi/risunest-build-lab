import { afterAll, expect, it, vi } from 'vitest'
import 'fake-indexeddb/auto'

const startup = vi.hoisted(() => ({ roots: [] as (() => void)[], ready: false, dispose: [] as (() => void)[] }))
vi.mock('svelte/internal/client', async original => {
    const actual = await original<typeof import('svelte/internal/client')>()
    return { ...actual, effect_root: (fn: () => void) => {
        if (startup.ready) return actual.effect_root(fn)
        let dispose: (() => void) | undefined
        startup.roots.push(() => { dispose = actual.effect_root(fn); startup.dispose.push(dispose) })
        return () => dispose?.()
    } }
})

vi.mock('../../src/ts/process/luaRuntime', async original => (await import('./happyDomLuaRuntime')).luaRuntimeWithNodeLoader(original))

import { recordBodyIntercepters } from './bodyIntercepterOracleSupport'

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('records the body interceptor rounds of the Ollama Cloud SDK request from real Send', async () => {
    const key = 'synthetic-body-intercepter-ollama-key-4e08'
    const message = (content: string, done: boolean) => JSON.stringify({ model: 'synthetic-cloud:latest', message: { role: 'assistant', content }, done })
    expect(await recordBodyIntercepters({
        set: 'ollama-cloud', key, requestLabels: ['ollama_sdk', 'ollama_sdk'], url: () => 'https://ollama.com/api/chat',
        overrides: streaming => ({
            root: {
                ollamaCloudModel: 'synthetic-cloud:latest', ollamaCloudModelName: 'Synthetic Cloud', ollamaApiKey: key, ollamaRequestFormat: 15,
                usePlainFetch: true, useStreaming: streaming, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
            },
            preset: { aiModel: 'ollama-cloud', forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions', mainPrompt: 'Synthetic intercepted main 한글 🦊.' },
        }),
        replies: {
            chat: { status: 200, contentType: 'application/json', body: message('Synthetic intercepted reply 한글 🦊.', true) },
            stream: { status: 200, contentType: 'application/x-ndjson',
                body: `${message('Synthetic intercepted ', false)}\n${message('stream 한글 🦊.', true)}\n` },
        },
        activateRoots: () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        },
        generator: 'benchmarks/generation-send/ollama-cloud-body-intercepters.oracle.test.ts',
        tsSources: ['src/ts/process/request/request.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)

// `ollamaRequestFormat` 2 sends through `requestClaude` and 0 through `requestOpenAI`, each with that family's labels.
const cloudFormats = (key: string, format: number, streaming: boolean) => ({
    root: {
        ollamaCloudModel: 'synthetic-cloud:latest', ollamaCloudModelName: 'Synthetic Cloud', ollamaApiKey: key, ollamaRequestFormat: format,
        usePlainFetch: true, useStreaming: streaming, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
    },
    preset: { aiModel: 'ollama-cloud', forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions', mainPrompt: 'Synthetic intercepted main 한글 🦊.' },
})
const activateRoots = () => {
    startup.ready = true
    for (const activate of startup.roots.splice(0)) activate()
}

it('records the body interceptor rounds of the Ollama Cloud Messages request from real Send', async () => {
    const key = 'synthetic-body-intercepter-ollama-messages-key-7a51'
    const text = 'Synthetic intercepted reply 한글 🦊.'
    const ev = (value: unknown) => `data: ${JSON.stringify(value)}\n\n`
    expect(await recordBodyIntercepters({
        set: 'ollama-cloud-messages', key, requestLabels: ['anthropic_http', 'anthropic_streaming'], url: () => 'https://ollama.com/v1/messages',
        overrides: streaming => cloudFormats(key, 2, streaming),
        replies: {
            message: { status: 200, contentType: 'application/json', body: JSON.stringify({ id: 'msg_synthetic', type: 'message', role: 'assistant',
                model: 'synthetic-cloud:latest', content: [{ type: 'text', text }], stop_reason: 'end_turn', usage: { input_tokens: 9, output_tokens: 4 } }) },
            stream: { status: 200, contentType: 'text/event-stream', body: ev({ type: 'message_start', message: { id: 'msg_synthetic', role: 'assistant',
                content: [], usage: { input_tokens: 9 } } }) + ev({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })
                + ev({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } }) + ev({ type: 'content_block_stop', index: 0 })
                + ev({ type: 'message_stop' }) },
        },
        activateRoots, generator: 'benchmarks/generation-send/ollama-cloud-body-intercepters.oracle.test.ts',
        tsSources: ['src/ts/process/request/request.ts', 'src/ts/process/request/anthropic.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)

it('records the body interceptor rounds of the Ollama Cloud chat request from real Send', async () => {
    const key = 'synthetic-body-intercepter-ollama-chat-key-2c96'
    const text = 'Synthetic intercepted reply 한글 🦊.'
    expect(await recordBodyIntercepters({
        set: 'ollama-cloud-chat', key, requestLabels: ['openai_basic', 'openai_streaming'], url: () => 'https://ollama.com/v1/chat/completions',
        overrides: streaming => cloudFormats(key, 0, streaming),
        replies: {
            completion: { status: 200, contentType: 'application/json', body: JSON.stringify({ model: 'synthetic-cloud:latest', choices: [{
                index: 0, message: { role: 'assistant', content: text }, finish_reason: 'stop' }] }) },
            stream: { status: 200, contentType: 'text/event-stream',
                body: `data: ${JSON.stringify({ model: 'synthetic-cloud:latest', choices: [{ index: 0, delta: { content: text } }] })}\n\ndata: [DONE]\n\n` },
        },
        activateRoots, generator: 'benchmarks/generation-send/ollama-cloud-body-intercepters.oracle.test.ts',
        tsSources: ['src/ts/process/request/request.ts', 'src/ts/process/request/openAI/requests.ts', 'src/ts/globalApi.svelte.ts',
            'src/ts/process/nativePluginHost.ts', 'src/ts/process/nativePluginHostCalls.ts', 'src/ts/process/nativePluginHostWire.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)
