import { expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { activateRoots } from './anthropicOracleSupport'
import { LLMFlags, LLMFormat, LLMTokenizer } from '../../src/ts/model/types'
import { customV3ProviderMetaStore } from '../../src/ts/plugins/apiV3/v3.svelte'
import { sendChat } from '../../src/ts/process/index.svelte'
import { resetScriptCache } from '../../src/ts/process/scripts'
import { readOracleCases, settleOracle } from '../rust-core-oracles/oracleFile'
import {
    compactRoots, databaseFor, installCase, observeAlerts, ORIGIN, readBase, storedConversation, storedRecords, tsSources, type RecordValue,
} from './openaiOracleSupport'
import { loadSyntheticPlugin, unloadSyntheticPlugin } from './pluginOracleSupport'

type Target = 'plugin' | 'ollama' | 'mistral' | 'cohere' | 'claude' | 'chat' | 'responses' | 'openai' | 'gemini'
// `unlisted`: the reply calls a name that no selected client lists.
type Reply = 'answer' | 'call' | 'call-only' | 'unlisted' | 'function-call' | 'failure'
// `declared`: no module selects a client, and an additional parameter of this name declares the tool instead.
type Case = {
    id: string; targets: Target[]; stream?: boolean; batch?: boolean; retries?: number; declared?: 'tools' | 'functions'; replies: Reply[]
}

const origin = 'https://synthetic-tool-lists.invalid'
const openai = 'https://api.openai.com'
const google = 'https://generativelanguage.googleapis.com'
const key = 'synthetic-tool-lists-key'
const intro = 'Let me roll.'
const answer = 'The reply came.'
const failure = 'Synthetic failure.'
const roll = { id: 'call_1', name: 'rollDice', args: { notation: '1d1' } }
const lookup = { name: 'lookup', description: 'Look a fact up.', inputSchema: { type: 'object', properties: { query: { type: 'string' } } } }
const search = { id: 'call_1', name: lookup.name, args: { query: 'synthetic' } }
const plugin = 'synthetic'
const firstSystem = [LLMFlags.hasFirstSystemPrompt, LLMFlags.requiresAlternateRole, LLMFlags.mustStartWithUserInput]
const custom = {
    mistral: { format: LLMFormat.Mistral, path: '/mistral/chat/completions', flags: firstSystem },
    cohere: { format: LLMFormat.Cohere, path: '/cohere/chat', flags: firstSystem },
    claude: { format: LLMFormat.Anthropic, path: '/claude/messages', flags: [LLMFlags.hasStreaming, LLMFlags.hasFirstSystemPrompt, LLMFlags.requiresAlternateRole] },
    chat: { format: LLMFormat.OpenAICompatible, path: '/chat/completions', flags: [LLMFlags.hasStreaming, LLMFlags.hasFullSystemPrompt] },
    responses: { format: LLMFormat.OpenAIResponseAPI, path: '/responses', flags: [LLMFlags.hasStreaming, LLMFlags.hasFullSystemPrompt] },
}
const models: Record<Target, string> = {
    plugin: 'pluginmodel:::' + plugin, ollama: 'ollama-hosted',
    mistral: 'xcustom:::mistral', cohere: 'xcustom:::cohere', claude: 'xcustom:::claude', chat: 'xcustom:::chat',
    responses: 'xcustom:::responses', openai: 'gpt41-mini', gemini: 'gemini-flash-lite-latest',
}
const paths: Record<string, Target> = {
    '/api/chat': 'ollama', ...Object.fromEntries(Object.entries(custom).map(([target, { path }]) => [path, target as Target])),
}
const batchPath = custom.claude.path + '/batches'
const base = readBase(readOracleCases('native-generation/openai-compatible', 'send'))
const event = (data: unknown) => 'data: ' + JSON.stringify(data) + '\n\n'

/** The provider target and the path of a request, on whichever host the target uses. */
function destination(url: string): { target?: Target; path: string } {
    if (url === openai + '/v1/chat/completions') return { target: 'openai', path: url.slice(openai.length) }
    if (url.startsWith(google + '/v1beta/models/' + models.gemini + ':')) return { target: 'gemini', path: url.slice(google.length) }
    if (!url.startsWith(origin)) return { path: url }
    // The Ollama client writes the default port.
    const path = url.slice(origin.length).replace(/^:443/, '')
    return { target: path.startsWith(batchPath) ? 'claude' : paths[path], path }
}

/** The tool as a user would write it for the target's request. */
function declaration(target: Target, name: 'tools' | 'functions') {
    const { inputSchema, ...tool } = lookup
    if (target === 'claude') return [{ ...tool, input_schema: inputSchema }]
    if (target === 'gemini') return [{ functionDeclarations: [{ ...tool, parameters: inputSchema }] }]
    const parameters = { ...tool, parameters: inputSchema }
    return name === 'functions' ? [parameters]
        : [target === 'responses' ? { type: 'function', ...parameters } : { type: 'function', function: parameters }]
}

function providerReply(target: Target, name: Reply, stream: boolean, { args, ...call }: typeof roll | typeof search): { status: number; body: string } {
    const json = (body: unknown, status = 200) => ({ status, body: JSON.stringify(body) })
    if (name === 'failure') return json(target === 'cohere' ? { message: failure } : { error: { message: failure } }, 400)
    const text = name === 'answer' ? answer : name === 'call' ? intro : ''
    if (target === 'claude') {
        const content = [
            ...(text ? [{ type: 'text', text }] : []),
            ...(name === 'answer' ? [] : [{ type: 'tool_use', ...call, input: args }]),
        ]
        const stop_reason = name === 'answer' ? 'end_turn' : 'tool_use'
        if (!stream) return json({ type: 'message', role: 'assistant', content, stop_reason })
        return { status: 200, body: event({ type: 'message_start', message: { role: 'assistant', content: [] } })
            + content.map((block, index) => event({ type: 'content_block_start', index,
                content_block: block.type === 'text' ? { type: 'text', text: '' } : { ...block, input: {} } })
                + event({ type: 'content_block_delta', index, delta: block.type === 'text' ? { type: 'text_delta', text }
                    : { type: 'input_json_delta', partial_json: JSON.stringify(args) } })
                + event({ type: 'content_block_stop', index })).join('')
            + event({ type: 'message_delta', delta: { stop_reason } }) + event({ type: 'message_stop' }) }
    }
    if (target === 'cohere') return json({ text, finish_reason: 'COMPLETE' })
    if (target === 'gemini') {
        const candidate = (parts: unknown[]) => ({ candidates: [{ content: { role: 'model', parts } }] })
        const functionCall = { functionCall: { name: call.name, args } }
        if (!stream) return json(candidate(name === 'answer' ? [{ text }] : [{ text }, functionCall]))
        return { status: 200, body: event(candidate([{ text }])) + (name === 'answer' ? '' : event(candidate([functionCall]))) }
    }
    if (target === 'responses') {
        const item = { type: 'function_call', id: 'fc_1', call_id: call.id, name: call.name, arguments: JSON.stringify(args), status: 'completed' }
        const response = { id: 'resp_synthetic', status: 'completed', output: [
            { type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text, annotations: [] }] },
            ...(name === 'answer' ? [] : [item]),
        ] }
        if (!stream) return json(response)
        return { status: 200, body: event({ type: 'response.output_text.delta', delta: text })
            + (name === 'answer' ? '' : event({ type: 'response.output_item.done', item })) + event({ type: 'response.completed', response }) }
    }
    if (name === 'function-call') return json({ choices: [{ index: 0, finish_reason: 'function_call', message: {
        role: 'assistant', content: null, function_call: { name: call.name, arguments: JSON.stringify(args) },
    } }] })
    const message = { role: 'assistant', content: text, ...(name === 'answer' ? {} : {
        tool_calls: [{ id: call.id, type: 'function', function: { name: call.name, arguments: JSON.stringify(args) } }],
    }) }
    if (target === 'ollama') {
        if (!stream) return json({ model: 'synthetic-local', message, done: true })
        return { status: 200, body: JSON.stringify({ model: 'synthetic-local', message, done: false }) + '\n'
            + JSON.stringify({ model: 'synthetic-local', message: { role: 'assistant', content: '' }, done: true }) + '\n' }
    }
    if (!stream) return json({ choices: [{ index: 0, message, finish_reason: name === 'answer' ? 'stop' : 'tool_calls' }] })
    const { content, tool_calls } = message
    return { status: 200, body: event({ choices: [{ index: 0, delta: { content } }] })
        + (tool_calls ? event({ choices: [{ index: 0, delta: { tool_calls: tool_calls.map((entry, index) => ({ index, ...entry })) } }] }) : '')
        + 'data: [DONE]\n\n' }
}

async function capture(entry: Case) {
    const { id, targets, replies, stream = false, batch = false, declared } = entry
    const [first, ...rest] = targets
    // One client per kind: the page answers for a plugin and the native owner for the dice.
    const clients = declared ? [] : ['internal:dice', 'plugin:' + plugin]
    const parameter = declared ? 'json::' + JSON.stringify(declaration(first, declared)) : ''
    const runtime = await installCase(databaseFor(base, {
        root: {
            usePlainFetch: true, useStreaming: stream, claudeBatching: batch, requestRetrys: entry.retries ?? 0, rememberToolUsage: true,
            removeIncompleteResponse: false, streamingDisplayOptimizationMode: 'off', customTokenizer: 'o200k_base',
            ollamaURL: origin, ollamaModel: 'synthetic-local', openAIKey: key, google: { accessToken: key, projectId: '' }, googleClaudeTokenizing: false,
            additionalParams: declared && !(first in custom) ? [[declared, parameter]] : [], applyAdditionalParamsToAll: declared !== undefined,
            customModels: Object.entries(custom).map(([target, { format, path, flags }]) => ({
                id: 'xcustom:::' + target, name: 'Synthetic ' + target, internalId: 'synthetic-' + target, format, url: origin + path,
                tokenizer: LLMTokenizer.tiktokenCl100kBase, flags, key, params: declared ? declared + '=' + parameter : '',
            })),
            modules: clients.map(url => ({ name: url, description: '', id: url, lorebook: [], mcp: { url } })), enabledModules: clients,
        },
        preset: {
            aiModel: models[first], forceReplaceUrl: 'https://synthetic-proxy.invalid/unused',
            fallbackModels: { model: rest.length ? ['', ...rest.map(target => models[target])] : [], memory: [], translate: [], emotion: [], otherAx: [] },
        },
    }), 'tool-lists-' + id, activateRoots)
    const events: string[] = []
    const requests: { target: Target; path?: string; body: RecordValue | null; reply: unknown }[] = []
    const unexpected: string[] = []
    const answered = () => requests.filter(request => !request.path?.startsWith(batchPath + '/')).length
    const api = await loadSyntheticPlugin()
    await api.registerMCP({ identifier: 'plugin:' + plugin, name: 'Synthetic', version: '1', description: '' }, async () => {
        events.push('list')
        return [structuredClone(lookup)]
    }, async () => { throw new Error('Unexpected lookup call') })
    await api.addProvider(plugin, async input => {
        events.push('plugin')
        const name = replies[answered()]
        const body = JSON.parse(JSON.stringify(input))
        const reply = { success: name !== 'failure', content: name === 'failure' ? failure : answer }
        requests.push({ target: 'plugin', body, reply })
        return stream ? { ...reply, content: new ReadableStream<string>({
            start(controller) { controller.enqueue(answer.slice(0, 4)); controller.enqueue(answer.slice(4)); controller.close() },
        }) } : reply
    })
    const model = customV3ProviderMetaStore.find(model => model.id === models.plugin)
    const database = await storedRecords()
    const before = (await storedConversation()).message
    const fetch = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
        if (url.startsWith('/token/')) return new Response(new Uint8Array(readFileSync('public' + url)))
        const { target, path } = destination(url)
        const text = typeof init?.body === 'string' ? init.body : ArrayBuffer.isView(init?.body) ? new TextDecoder().decode(init.body) : null
        const poll = path.startsWith(batchPath + '/')
        const name = replies[poll ? answered() - 1 : answered()]
        if (!target || !name) {
            unexpected.push(url)
            throw new Error('Unexpected tool list fixture request')
        }
        if (!poll) events.push(target)
        let reply = providerReply(target, name, stream && !batch, declared ? search : name === 'unlisted' ? { ...roll, name: 'vanished' } : roll)
        if (path === batchPath && name !== 'failure') reply = { status: 200, body: JSON.stringify({ id: 'msgbatch_synthetic' }) }
        else if (path === batchPath + '/msgbatch_synthetic') reply = { status: 200, body: JSON.stringify({ processing_status: 'ended' }) }
        else if (path.endsWith('/results')) {
            reply = { status: 200, body: JSON.stringify({ custom_id: '{uuid}', result: { type: 'succeeded', message: JSON.parse(reply.body) } }) + '\n' }
        }
        const body = text === null ? null : JSON.parse(text)
        if (path === batchPath) body.requests[0].custom_id = '{uuid}'
        requests.push({ target, path, body, reply })
        return new Response(reply.body, { status: reply.status, headers: {
            'content-type': reply.body.startsWith('data: ') ? 'text/event-stream' : 'application/json',
        } })
    })
    const alerts = observeAlerts()
    let returned: boolean
    try {
        resetScriptCache()
        returned = await sendChat({ historyLimit: false })
        await runtime.flushPendingDataLocally('tool-lists-result-' + id)
        await alerts.drain()
    } finally {
        fetch.mockRestore()
        alerts.unsubscribe()
        await unloadSyntheticPlugin()
    }
    const saved = await storedConversation()
    const toolCalls = saved.toolCalls ?? {}
    expect(unexpected, id).toEqual([])
    expect(answered(), id).toBe(replies.length)
    expect(alerts.shown, id).toEqual([])
    expect(returned, id).toBe(true)
    expect(saved.message.slice(0, before.length), id).toEqual(before)
    expect(saved.message, id).toHaveLength(before.length + 1)
    const row = saved.message.at(-1)!
    if (declared) {
        expect(events, id).toEqual(replies.map(() => first))
        for (const { body } of requests) expect(body![declared], id).toEqual(declaration(first, declared))
        // Claude runs any call it receives, so only its failed lookup is remembered.
        expect(Object.keys(toolCalls), id).toEqual(first === 'claude' && !stream ? [search.id] : [])
        expect(row.data, id).toContain(replies.at(-1) === 'answer' ? answer : replies.at(-1) === 'call' ? intro : '')
        return { database, events, requests, returned, toolCalls, text: row.data, model: row.generationInfo?.model }
    }
    // Every send lists once before its first request, whether or not a target offers tools.
    expect(events[0], id).toBe('list')
    const offered = [roll.name, lookup.name]
    for (const { target, path, body } of requests) {
        const offer = path === batchPath ? (body!.requests as { params: RecordValue }[])[0].params.tools : body?.tools
        const names = target === 'chat' ? (offer as { function: { name: string } }[]).map(tool => tool.function.name)
            : (offer as { name: string }[] | undefined)?.map(tool => tool.name)
        expect(names, id + ' ' + target).toEqual(target === 'chat' || (target === 'claude' && body !== null) ? offered : undefined)
    }
    const rounds = targets.at(-1) === 'chat' ? replies.includes('call') : replies.includes('unlisted')
    expect(Object.keys(toolCalls), id).toEqual(rounds ? [roll.id] : [])
    if (!rounds) expect(events.filter(name => name === 'list'), id).toHaveLength(1)
    if (replies.at(-1) !== 'answer') expect(row.data.trim(), id).toBe(replies.at(-1) === 'call' ? intro : '')
    else expect(row.data, id).toContain(answer)
    return { database, events, requests, returned, toolCalls, text: row.data, model: row.generationInfo?.model,
        ...(targets.includes('plugin') ? { pluginModel: model } : {}) }
}

async function warmGemma() {
    const { Tokenizer } = await import('@mlc-ai/web-tokenizers')
    // Under Happy DOM the WASM loader needs the WebView branch.
    const node = Object.getOwnPropertyDescriptor(process.versions, 'node')!
    Object.defineProperty(process.versions, 'node', { ...node, value: undefined })
    try {
        const warm = await Tokenizer.fromJSON(new Uint8Array(readFileSync('public/token/gemma/gemma4.json')).buffer)
        warm.dispose()
    } finally {
        Object.defineProperty(process.versions, 'node', node)
    }
}

it('captures the tool lists of sends whose model ignores the tools or skips the calls', async () => {
    const set = readOracleCases<Case>('native-generation/tool-lists', 'send')
    for (const method of ['log', 'debug', 'warn', 'error'] as const) vi.spyOn(console, method).mockImplementation(() => {})
    await warmGemma()
    const results: Awaited<ReturnType<typeof capture>>[] = []
    for (const entry of set.cases) results.push(await capture(entry))
    const stored = JSON.parse(JSON.stringify(compactRoots(results)).replaceAll(origin, ORIGIN))
    expect(settleOracle(set, stored, { generator: import.meta.url, tsSources: [
        ...tsSources, 'src/ts/process/request/anthropic.ts', 'src/ts/process/request/google.ts', 'src/ts/process/request/openAI/responses.ts',
        'src/ts/process/mcp/mcp.ts', 'src/ts/process/mcp/pluginmcp.ts',
    ] })).toMatch(/^(written|matched)$/)
}, 120000)
