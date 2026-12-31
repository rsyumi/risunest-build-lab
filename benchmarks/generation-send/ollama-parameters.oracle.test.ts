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

import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import { compactRoots, databaseFor, installCase, observeAlerts, readBase, storedConversation, storedRecords } from './openaiOracleSupport'

type Case = { id: string; format: number; path: string; local?: boolean; streaming?: boolean; disabled?: boolean }
const text = 'Synthetic parameter reply.'
const host = 'http://synthetic-ollama.invalid'
const cloudModel = 'synthetic-cloud:latest'

function responseFor({ format, streaming }: Case, text: string) {
    const message = { role: 'assistant', content: text }
    const body = format === 0 ? { choices: [{ index: 0, finish_reason: 'stop', message }] }
        : format === 18 ? { id: 'resp_synthetic', status: 'completed', output: [
            { type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text, annotations: [] }] },
        ] }
        : format === 2 ? { id: 'msg_synthetic', type: 'message', role: 'assistant', model: cloudModel,
            content: [{ type: 'text', text }], stop_reason: 'end_turn', usage: { input_tokens: 9, output_tokens: 4 } }
        : { model: streaming ? cloudModel : 'synthetic-model', message, done: true }
    return { contentType: streaming ? 'application/x-ndjson' : 'application/json', body: JSON.stringify(body) + (streaming ? '\n' : '') }
}

afterAll(() => {
    for (const dispose of startup.dispose.splice(0)) dispose()
    vi.restoreAllMocks()
})

it('records global Ollama parameters on the actual Send request after reload', async () => {
    for (const level of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})
    const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
    const set = readOracleCases<Case>('native-generation/ollama-parameters', 'send')
    const results = []
    for (const entry of set.cases) {
        const { id, local, format, path, streaming = false, disabled = false } = entry
        const additionalParams = [
            ['header::X-Synthetic', 'synthetic-directive'], ['header::X-Removed', 'temporary'], ['header::X-Removed', '{{none}}'],
            ['temporary', 'true'], ['temporary', '{{none}}'],
        ]
        if (format === 15) additionalParams.push(['options.seed', '27'], ['options.stop', 'json::["END"]'], ['stream', String(!streaming)])
        else additionalParams.push(['temperature', '0.37'])
        if (local && !disabled) additionalParams.push(['messages.0.content', 'synthetic replacement'], ['options.stop.0', 'end'])
        const input = databaseFor(base, {
            root: {
                ollamaURL: host, ollamaModel: 'synthetic-model', ollamaApiKey: 'synthetic-ollama-key',
                ollamaCloudModel: cloudModel, ollamaRequestFormat: format, usePlainFetch: true,
                useStreaming: streaming, requestRetrys: 0, removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off',
                applyAdditionalParamsToAll: !disabled, additionalParams,
            },
            preset: { aiModel: local ? 'ollama-hosted' : 'ollama-cloud', forceReplaceUrl: 'https://synthetic-proxy.invalid/v1/chat/completions' },
        })
        const runtime = await installCase(input, 'ollama-parameters-' + id, () => {
            startup.ready = true
            for (const activate of startup.roots.splice(0)) activate()
        })
        const database = await storedRecords()
        const requests: { url: string; method: string; path: string; headers: Record<string, string>; body: string; reply: ReturnType<typeof responseFor> }[] = []
        const alerts = observeAlerts()
        const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (request, init) => {
            const url = new URL(typeof request === 'string' ? request : request instanceof URL ? request.href : request.url)
            if (url.href !== (local ? host : 'https://ollama.com') + path) throw new Error('Unexpected Ollama fixture request')
            const body = init?.body
            if (typeof body !== 'string' && !ArrayBuffer.isView(body)) throw new Error('Expected serialized request')
            const headers = new Headers(init?.headers)
            headers.delete('user-agent') // The SDK includes the host platform.
            const reflected = local ? headers.get('x-synthetic') : null
            const reply = responseFor(entry, reflected ? text + ' ' + reflected : text)
            requests.push({ url: url.href, path: url.pathname, method: init?.method ?? '', headers: Object.fromEntries([...headers].map(([name, value]) => [name.toLowerCase(), value])),
                body: typeof body === 'string' ? body : new TextDecoder().decode(body), reply })
            return new Response(reply.body, { headers: { 'content-type': reply.contentType } })
        })
        try {
            resetScriptCache()
            await sendChat({ historyLimit: false })
            await runtime.flushPendingDataLocally('ollama-parameters-result-' + id)
            await alerts.drain()
        } finally {
            fetch.mockRestore()
            alerts.unsubscribe()
        }
        expect(requests, id).toHaveLength(1)
        // The Responses adapter only applies directives for a reverse proxy or custom model.
        expect(requests[0].headers['x-synthetic'], id + ' directive').toBe(disabled || format === 18 ? undefined : 'synthetic-directive')
        const output = (await storedConversation()).message.at(-1)!.data
        expect(output, id).toBe(local && !disabled ? text + ' synthetic-directive' : text)
        results.push({ database, requests, output })
    }
    expect(settleOracle(set, compactRoots(results), {
        generator: 'benchmarks/generation-send/ollama-parameters.oracle.test.ts',
        tsSources: ['src/ts/process/index.svelte.ts', 'src/ts/process/request/request.ts', 'src/ts/process/request/shared.ts',
            'src/ts/process/request/openAI/requests.ts', 'src/ts/process/request/openAI/responses.ts',
            'src/ts/process/request/anthropic.ts', 'src/ts/globalApi.svelte.ts'],
    })).toMatch(/^(written|matched)$/)
}, 120000)
