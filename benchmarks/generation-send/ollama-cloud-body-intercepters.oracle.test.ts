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
        tsSources: ['src/ts/process/request/request.ts', 'src/ts/globalApi.svelte.ts', 'src/ts/process/nativePluginHost.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)
