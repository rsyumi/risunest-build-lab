import { expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { activateRoots } from './anthropicOracleSupport'
import * as send from '../../src/ts/process/index.svelte'
import { captureNativeHost } from '../../src/ts/process/nativeHostCapture'
import { createNativeMCPDispatch, MCPs } from '../../src/ts/process/mcp/mcp'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    changedFields, compactRoots, databaseFor, installCase, observeAlerts, readBase, storedRecords, tsSources, type Overrides,
} from './openaiOracleSupport'
import { loadSyntheticPlugin, recordSubrequestPlugin, unloadSyntheticPlugin, type SubrequestPlugin } from './pluginOracleSupport'

// `mcp`: the clients the enabled modules select. `reply`: what the model of a start trigger answers. `fails`: the body
// preview ends with an alert.
type Case = Overrides & { id: string; mcp?: string[]; plugin?: SubrequestPlugin; reply?: string; fails?: true }

const ollama = 'http://synthetic-ollama.invalid'
const target = { characterId: 'character', conversationId: 'conversation' }
const lookup = { name: 'lookup', description: 'Look a fact up.', inputSchema: { type: 'object', properties: { query: { type: 'string' } } } }
const servedByPage = (entry: string) => entry.startsWith('plugin:') || entry === 'internal:risuai' || entry === 'internal:aiaccess'
const base = readBase(readOracleCases('native-generation/previews', 'preview'))

async function capture(entry: Case) {
    const { id, mcp = [], reply, fails } = entry
    const input = databaseFor(base, entry)
    if (mcp.length) {
        Object.assign(input, {
            modules: mcp.map(url => ({ name: url, description: '', id: url, lorebook: [], mcp: { url } })), enabledModules: mcp,
        })
    }
    const runtime = await installCase(input, 'preview-calls-' + id, activateRoots)
    const tape = entry.plugin && await recordSubrequestPlugin(entry.plugin)
    if (mcp.includes('plugin:synthetic')) {
        const api = await loadSyntheticPlugin()
        await api.registerMCP({ identifier: 'plugin:synthetic', name: 'Synthetic', version: '1', description: '' },
            async () => [structuredClone(lookup)], async () => { throw new Error('A preview ran a tool') })
    }
    const database = await storedRecords()
    const requests: { url: string; body: unknown; reply: unknown }[] = []
    const unexpected: string[] = []
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (url.startsWith('/token/')) return new Response(new Uint8Array(readFileSync('public' + url)))
        if (reply === undefined || !url.startsWith(ollama)) {
            unexpected.push(url)
            throw new Error('Unexpected preview request')
        }
        const text = typeof init?.body === 'string' ? init.body : new TextDecoder().decode(init?.body as Uint8Array)
        const answer = { model: 'synthetic-model', message: { role: 'assistant', content: reply }, done: true }
        requests.push({ url: new URL(url).pathname, body: JSON.parse(text), reply: answer })
        return Response.json(answer)
    })
    const alerts = observeAlerts()
    const returned = { prompt: false, body: false }
    let prompt: unknown
    let body: unknown
    let lists: Record<string, unknown> | undefined
    // The synthetic plugin has no script frame that could settle.
    const plugins = { ...captureNativeHost(undefined, 'send', true).plugins, settled: true }
    try {
        resetScriptCache()
        returned.prompt = await send.sendChat({ preview: true, historyLimit: false })
        prompt = JSON.parse(JSON.stringify(send.previewFormated))
        // A preview of the prompt never reaches the reply's own request.
        const promptCalls = { requests: requests.length, tape: tape?.length ?? 0 }
        resetScriptCache()
        returned.body = await send.sendChat({ previewPrompt: true, historyLimit: false })
        body = fails ? null : JSON.parse(send.previewBody)
        expect(requests, id).toHaveLength(promptCalls.requests * 2)
        if (tape) expect(tape.slice(promptCalls.tape, promptCalls.tape * 2), id).toEqual(tape.slice(0, promptCalls.tape))
        await runtime.flushPendingDataLocally('preview-calls-result-' + id)
        await alerts.drain()
        const pageEntries = mcp.filter(servedByPage)
        if (pageEntries.length) {
            const dispatch = createNativeMCPDispatch(new AbortController().signal, target)
            lists = {}
            for (const entry of pageEntries) {
                await dispatch({ kind: 'mcp', entry, action: 'initialize' })
                lists[entry] = JSON.parse(JSON.stringify(await dispatch({ kind: 'mcp', entry, action: 'list' })))
            }
        }
    } finally {
        fetch.mockRestore()
        alerts.unsubscribe()
        await unloadSyntheticPlugin()
        // Clients outlive a send and keep the order in which they were opened. Each case is the first one of an app.
        for (const key of Object.keys(MCPs)) {
            MCPs[key].destroy()
            delete MCPs[key]
        }
    }
    const changed = changedFields(database, await storedRecords())
    expect(unexpected, id).toEqual([])
    expect(returned, id).toEqual({ prompt: true, body: !fails })
    if (!fails) expect(alerts.shown, id).toEqual([])
    return { database, plugins, prompt, body, returned, changed, alerts: alerts.shown, requests,
        ...(tape && { tape }), ...(lists && { lists }) }
}

async function warmTokenizer(path: string) {
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Under Happy DOM the WASM loader needs the WebView branch.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(readFileSync(path)).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
}

it('captures the previews of sends with tools, banned scripts, reply settings and start triggers that call a model', async () => {
    const set = readOracleCases<Case>('native-generation/previews', 'calls')
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    await warmTokenizer('public/token/gemma/gemma4.json')
    const results: Awaited<ReturnType<typeof capture>>[] = []
    for (const entry of set.cases) results.push(await capture(entry))
    const byId = Object.fromEntries(set.cases.map((entry, index) => [entry.id, results[index]]))
    const tools = (id: string) => (byId[id].body as { body?: { tools?: unknown } }).body?.tools
    expect(tools('tools-ollama')).toBeUndefined()
    for (const id of ['tools-chat', 'tools-responses', 'tools-gemini', 'tools-anthropic', 'tools-after-blank-echo']) expect(tools(id), id).toBeTruthy()
    expect(byId['tools-multigen'].alerts).toHaveLength(1)
    expect(settleOracle(set, compactRoots(results), { generator: import.meta.url, tsSources: [
        ...tsSources, 'src/ts/process/request/anthropic.ts', 'src/ts/process/request/google.ts', 'src/ts/process/request/openAI/responses.ts',
        'src/ts/process/mcp/mcp.ts', 'src/ts/process/mcp/pluginmcp.ts', 'src/ts/process/triggers.ts', 'src/ts/process/nativeHostCapture.ts',
        'src/ts/plugins/plugins.svelte.ts',
    ] })).toMatch(/^(written|matched)$/)
}, 120000)
